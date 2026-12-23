//! 黑盒验收测试：Admin 写入口硬门禁（G1 / G2 / G3 / G4）。
//!
//! 唯一真值源：`.dev-team/contracts/admin-write-hardgate.md`（frozen）。
//! 全部断言只走 HTTP + 磁盘副作用（配置文件 / 审计 jsonl），不触碰 `src/` 内部实现。
//!
//! 覆盖契约「## 验收（黑盒，全部走 HTTP）」12 条（v3）：
//!  1. G1 limit 已达 → 400 `provider_limit_exceeded`（`g1_second_create_rejected_when_limit_reached`）
//!     未达 → 201（`g1_create_allowed_below_limit`）
//!  2. G1 被拒后 `config_version` 与 provider 数不变（`g1_rejection_keeps_provider_count_and_config_version`）
//!  3. G2 `httpbin.org` / `x.rbndr.us` / `1.2.3.4.nip.io` → 400 `egress_blocked`
//!     （`g2_ssrf_target_provider_create_rejected`）
//!  4. G2 靶点在 `PONYLLM_PROBE_ALLOWLIST` 里仍 400（`g2_ssrf_target_still_rejected_when_probe_allowlisted`）
//!  5. G2 `api.deepseek.com` → 201（`g2_legitimate_upstream_provider_create_accepted`）
//!  6. G2 model 级 `base_url` 靶点 → 400（`g2_model_base_url_target_rejected`）
//!  7. G3 关闭通配符 + `If-Match: *` → 412（`g3_wildcard_if_match_rejected_when_disabled`）
//!  8. G3 关闭通配符 + 正确数字版本 → 成功；缺省配置下 `*` 仍成功
//!     （`g3_numeric_version_accepted_when_wildcard_disabled` / `g3_wildcard_accepted_by_default_for_backward_compat`）
//!  9. G4 一次成功 create → 审计 1 行且字段齐备（`g4_successful_provider_create_writes_single_audit_record`
//!     / `g4_missing_actor_and_ip_record_fallbacks`）
//! 10. G4 被 G1/G2 拒绝的请求不产生成功审计行（`g4_rejected_writes_do_not_emit_success_audit_records`）
//! 11. G4 aggregate-models 整表 PUT 成功 → 审计 1 行、`action=aggregate.update`、
//!     `target=aggregate-models`、`detail` 记录条数变化（`g4_aggregate_put_writes_audit_record`）
//! 12. G4 aggregate PUT 被 `If-Match` 前置条件拒绝（412）→ 不产生审计行
//!     （`g4_aggregate_put_rejected_by_precondition_writes_no_audit`）
//!
//! L2-AT 对抗破坏注入（攻击者视角，7 条，`g2_*` / `g1_*` / `g3_*` 前缀含 `adversarial` 语义）：
//!  - 大小写 / 尾点 / 带端口 / 子域 / 带凭据的靶点变形（3 条）
//!  - 全黑名单根域 × 子域矩阵（1 条）
//!  - limit 下的并发 create 竞态（1 条）+ limit=0 边界（1 条）
//!  - 带引号带空白的 `If-Match` 伪通配符（1 条）
//!  - G2/G3 门禁组合不短路（1 条）
//!
//! 配置旋钮（`gateway.admin_max_providers` / `gateway.admin_allow_wildcard_if_match`）只通过
//! 磁盘 `ponyllm.toml` 表达：admin handler 每次写前都 `load_store_config()`，磁盘配置即该路径的
//! 真值源。测试不假设运行时 `GatewayConfig` 也携带这两个字段。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ponyllm_config::{ConfigFile, KeySection, ModelConfig, ProviderSection};
use ponyllm_core::pool::{ApiKeyEntry, BillingMode, KeyPool, ModelTier, RoutingStrategy};
use ponyllm_server::admin_store::FileConfigStore;
use ponyllm_server::routes::admin::resolve_audit_dir;
use ponyllm_server::{create_app, AppState, GatewayConfig, ModelSpec, ProviderConfig};
use reqwest::StatusCode;
use tempfile::TempDir;

// -----------------------------------------------------------------------------
// 全局串行闸
//
// `PONYLLM_PROBE_ALLOWLIST` 是进程级环境变量，而 cargo test 默认多线程跑同一个二进制。
// 为了不让 allowlist 用例污染其它用例，所有 harness 都持同一把锁，用例因此在文件内串行。
// -----------------------------------------------------------------------------
static SERIAL: OnceLock<Mutex<()>> = OnceLock::new();

fn serial_lock() -> MutexGuard<'static, ()> {
    SERIAL
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 环境变量写入守卫：drop 时恢复原值，保证用例之间零残留。
struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

// -----------------------------------------------------------------------------
// Harness（照抄 admin_write_tests.rs 的 WriteTestHarness 范式）
// -----------------------------------------------------------------------------

struct HarnessOptions {
    /// `gateway.admin_max_providers`（G1）。None = 不限制。
    max_providers: Option<usize>,
    /// `gateway.admin_allow_wildcard_if_match`（G3）。契约缺省 true。
    allow_wildcard_if_match: bool,
    /// `PONYLLM_PROBE_ALLOWLIST`（G2 放行名单）。
    probe_allowlist: Option<String>,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            max_providers: None,
            allow_wildcard_if_match: true,
            probe_allowlist: None,
        }
    }
}

#[allow(dead_code)]
struct HardgateHarness {
    addr: SocketAddr,
    state: Arc<AppState>,
    temp_dir: TempDir,
    config_path: String,
    api_key: String,
    // drop 顺序即声明顺序：先恢复环境变量，再放开串行闸。
    _env_guard: Option<EnvGuard>,
    _serial: MutexGuard<'static, ()>,
}

impl HardgateHarness {
    async fn new(opts: HarnessOptions) -> Self {
        let serial = serial_lock();

        // 与 admin_write_tests 一致：允许 loopback 探针，避免无关用例被 egress 策略干扰。
        std::env::set_var("PONYLLM_ALLOW_LOOPBACK_PROBE", "1");
        let env_guard = opts
            .probe_allowlist
            .as_deref()
            .map(|list| EnvGuard::set("PONYLLM_PROBE_ALLOWLIST", list));

        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("ponyllm.toml");
        let api_key = "admin-secret-token".to_string();

        let raw_keys = vec![KeySection::new(
            "key-1",
            "sk-proj-live-token-abcdef1234567890",
            1,
            10,
        )];

        let provider_sec = ProviderSection {
            egress_pool: vec![],
            egress_strategy: "round_robin".to_string(),
            rate_limits: None,
            base_url: "https://api.openai.com/v1".to_string(),
            default_model: "gpt-4o".to_string(),
            strategy: "round_robin".to_string(),
            billing_mode: BillingMode::Metered,
            input_price: 2.5,
            cached_price: 1.25,
            output_price: 10.0,
            models: vec!["gpt-4o".to_string()],
            model_configs: vec![ModelConfig {
                rate_limits: None,
                priority: None,
                name: "gpt-4o".to_string(),
                tier: ModelTier::Standard,
                billing_mode: Some(BillingMode::Metered),
                context_window: "128K".to_string(),
                max_output: "16K".to_string(),
                input_types: vec!["text".to_string()],
                output_types: vec!["text".to_string()],
                input_price: Some(2.5),
                cached_price: Some(1.25),
                output_price: Some(10.0),
                pricing_mode: None,
                pricing_periods: Vec::new(),
                display_name: None,
                temperature: None,
                top_p: None,
                protocol: None,
                base_url: None,
                thinking_default: None,
                thinking_max: None,
                thinking_efforts: std::collections::BTreeMap::new(),
                proxy: None,
                timeout_secs: None,
                fallbacks: Vec::new(),
                expires_at: None,
                lifecycle_note: None,
            }],
            keys: raw_keys.clone(),
            default_protocol: None,
            chat_url: None,
            responses_url: None,
            messages_url: None,
            proxy: None,
            timeout_secs: None,
            ttfb_timeout_secs: None,
            retry_policy: Default::default(),
            spend_caps: Vec::new(),
            fallback_base_urls: Vec::new(),
            off_until: None,
            ..Default::default()
        };

        let mut providers = std::collections::HashMap::new();
        providers.insert("openai".to_string(), provider_sec);

        let mut config_file = ConfigFile::default();
        config_file.gateway.bind = "127.0.0.1:8080".to_string();
        config_file.gateway.api_key = api_key.clone();
        config_file.gateway.web_enabled = true;
        config_file.gateway.admin_write_enabled = true;
        // 门禁旋钮（契约 G1 / G3）：只落盘，handler 每次写前都会重新 load。
        config_file.gateway.admin_max_providers = opts.max_providers;
        config_file.gateway.admin_allow_wildcard_if_match = opts.allow_wildcard_if_match;
        config_file.providers = providers;
        config_file.config_version = 0;

        config_file
            .save_to_path(config_path.to_str().unwrap())
            .unwrap();

        let mut gw_config = GatewayConfig::default();
        gw_config.bind_addr = "127.0.0.1:8080".to_string();
        gw_config.api_key = api_key.clone();
        gw_config.web_enabled = true;
        gw_config.admin_write_enabled = true;

        let model_spec = ModelSpec {
            rate_limits: None,
            priority: None,
            name: "gpt-4o".to_string(),
            tier: ModelTier::Standard,
            context_window: "128K".to_string(),
            max_output: "16K".to_string(),
            input_types: vec!["text".to_string()],
            output_types: vec!["text".to_string()],
            billing_mode: Some(BillingMode::Metered),
            input_price: Some(2.5),
            cached_price: Some(1.25),
            output_price: Some(10.0),
            pricing_mode: None,
            pricing_periods: Vec::new(),
            display_name: None,
            temperature: None,
            top_p: None,
            protocol: None,
            base_url: None,
            thinking_default: None,
            thinking_max: None,
            thinking_efforts: std::collections::BTreeMap::new(),
            proxy: None,
            timeout_secs: None,
            fallbacks: Vec::new(),
            expires_at: None,
            lifecycle_note: None,
        };

        gw_config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                egress_pool: vec![],
                egress_strategy: "round_robin".to_string(),
                rate_limits: None,
                base_url: "https://api.openai.com/v1".to_string(),
                default_model: "gpt-4o".to_string(),
                strategy: "round_robin".to_string(),
                billing_mode: BillingMode::Metered,
                input_price: 2.5,
                cached_price: 1.25,
                output_price: 10.0,
                models: vec!["gpt-4o".to_string()],
                model_specs: vec![model_spec],
                default_protocol: None,
                chat_url: None,
                responses_url: None,
                messages_url: None,
                proxy: None,
                timeout_secs: None,
                ttfb_timeout_secs: None,
                ..Default::default()
            },
        );

        let store = Arc::new(FileConfigStore::new(config_path.to_str().unwrap()));
        let state = Arc::new(AppState::new(gw_config).with_config_store(store));

        let pool = Arc::new(KeyPool::new("openai", RoutingStrategy::RoundRobin));
        for k in &raw_keys {
            pool.add_key(ApiKeyEntry::new(&k.id, &k.api_key, k.priority, k.weight));
        }
        state.register_pool("openai", pool);

        let app = create_app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        Self {
            addr,
            state,
            temp_dir,
            config_path: config_path.to_str().unwrap().to_string(),
            api_key,
            _env_guard: env_guard,
            _serial: serial,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.api_key)
    }

    fn config_dir(&self) -> PathBuf {
        Path::new(&self.config_path).parent().unwrap().to_path_buf()
    }

    /// POST /api/admin/providers，可选 `If-Match` 与额外请求头。
    async fn post_provider(
        &self,
        client: &reqwest::Client,
        payload: serde_json::Value,
        if_match: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> reqwest::Response {
        let mut req = client
            .post(self.url("/api/admin/providers"))
            .header("Authorization", self.auth())
            .json(&payload);
        if let Some(v) = if_match {
            req = req.header("If-Match", v);
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        req.send().await.unwrap()
    }

    /// POST /api/admin/models（model 级 egress 门禁，验收第 6 条）。
    async fn post_model(
        &self,
        client: &reqwest::Client,
        payload: serde_json::Value,
        if_match: &str,
    ) -> reqwest::Response {
        client
            .post(self.url("/api/admin/models"))
            .header("Authorization", self.auth())
            .header("If-Match", if_match)
            .json(&payload)
            .send()
            .await
            .unwrap()
    }

    /// GET /api/admin/aggregate-models：聚合模型整表 + 当前 `config_version`。
    async fn get_aggregate_models(&self, client: &reqwest::Client) -> serde_json::Value {
        let resp = client
            .get(self.url("/api/admin/aggregate-models"))
            .header("Authorization", self.auth())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "aggregate-models 必须可读");
        resp.json().await.unwrap()
    }

    /// PUT /api/admin/aggregate-models：整表替换（契约 v3 认定的第三条独立写路径）。
    async fn put_aggregate_models(
        &self,
        client: &reqwest::Client,
        models: serde_json::Value,
        if_match: &str,
    ) -> reqwest::Response {
        client
            .put(self.url("/api/admin/aggregate-models"))
            .header("Authorization", self.auth())
            .header("If-Match", if_match)
            .json(&serde_json::json!({ "aggregate_models": models }))
            .send()
            .await
            .unwrap()
    }

    /// GET /api/admin/overview：provider 数与 config_version 的只读真值源。
    async fn overview(&self, client: &reqwest::Client) -> serde_json::Value {
        let resp = client
            .get(self.url("/api/admin/overview"))
            .header("Authorization", self.auth())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "overview 必须可读");
        resp.json().await.unwrap()
    }

    async fn provider_count(&self, client: &reqwest::Client) -> u64 {
        self.overview(client).await["providers"]
            .as_u64()
            .expect("overview.providers 必须是整数")
    }

    async fn config_version(&self, client: &reqwest::Client) -> u64 {
        self.overview(client).await["config_version"]
            .as_u64()
            .expect("overview.config_version 必须是整数")
    }

    /// 磁盘 `ponyllm.toml` 的 provider 键集合（副作用证据，不依赖内存态）。
    fn disk_provider_names(&self) -> Vec<String> {
        let content = std::fs::read_to_string(&self.config_path).unwrap();
        let file: ConfigFile = toml::from_str(&content).unwrap();
        let mut names: Vec<String> = file.providers.keys().cloned().collect();
        names.sort();
        names
    }

    fn disk_config_version(&self) -> u64 {
        let content = std::fs::read_to_string(&self.config_path).unwrap();
        let file: ConfigFile = toml::from_str(&content).unwrap();
        file.config_version
    }

    /// 审计落盘：`<config 目录>/admin-audit-YYYYMMDD.jsonl`（契约 G4）。
    fn audit_files(&self) -> Vec<PathBuf> {
        let dir = self.config_dir();
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                name.starts_with("admin-audit-") && name.ends_with(".jsonl")
            })
            .collect();
        files.sort();
        files
    }

    fn audit_records(&self) -> Vec<serde_json::Value> {
        let mut records = Vec::new();
        for path in self.audit_files() {
            let content = std::fs::read_to_string(&path).unwrap();
            for line in content.lines().filter(|l| !l.trim().is_empty()) {
                records.push(
                    serde_json::from_str(line)
                        .unwrap_or_else(|e| panic!("审计行必须是合法 JSON（{e}）：{line}")),
                );
            }
        }
        records
    }
}

/// 统一错误体抽取：`{ "error": { "message": ..., "code": ... } }`。
async fn error_parts(resp: reqwest::Response) -> (StatusCode, String, String) {
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    let code = body["error"]["code"].as_str().unwrap_or("<missing>").to_string();
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or("<missing>")
        .to_string();
    (status, code, message)
}

fn provider_payload(name: &str, base_url: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "base_url": base_url,
        "default_model": "probe-model",
        "strategy": "priority",
        "billing_mode": "free",
    })
}

fn model_payload(provider: &str, name: &str, base_url: Option<&str>) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "provider": provider,
        "name": name,
        "tier": "standard",
    });
    if let Some(url) = base_url {
        payload["base_url"] = serde_json::Value::String(url.to_string());
    }
    payload
}

fn assert_egress_blocked(status: StatusCode, code: &str, message: &str, case: &str, target_root: &str) {
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "[{case}] 靶点域名必须 400（实得 {status}，message={message}）"
    );
    assert_eq!(
        code, "egress_blocked",
        "[{case}] 契约要求 code=egress_blocked（实得 {code}）"
    );
    assert!(
        message.contains(target_root),
        "[{case}] message 必须说明命中靶点域名 {target_root}（实得 {message}）"
    );
}

// =============================================================================
// L2-T 功能契约（契约验收 1–10）
// =============================================================================

/// 验收 1（拒绝侧）：`admin_max_providers=1` 且已有 1 个 provider 时，建第 2 个必须 400。
#[tokio::test]
async fn g1_second_create_rejected_when_limit_reached() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(1),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let before_count = harness.provider_count(&client).await;
    assert_eq!(before_count, 1, "初始应只有 openai 一个 provider");

    // Act
    let resp = harness
        .post_provider(
            &client,
            provider_payload("second-provider", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, message) = error_parts(resp).await;

    // Assert
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "G1 命中上限必须 400（实得 {status}，message={message}）"
    );
    assert_eq!(
        code, "provider_limit_exceeded",
        "G1 契约 code 必须为 provider_limit_exceeded（实得 {code}）"
    );
    assert!(
        message.contains("provider limit reached") && message.contains("limit=1"),
        "G1 message 必须为 'provider limit reached (limit=1)'（实得 {message}）"
    );
}

/// 验收 1（放行侧）：`admin_max_providers=2` 且已有 1 个 provider 时，建第 2 个必须 201。
#[tokio::test]
async fn g1_create_allowed_below_limit() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(2),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    // Act
    let resp = harness
        .post_provider(
            &client,
            provider_payload("second-provider", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let status = resp.status();

    // Assert
    assert_eq!(
        status,
        StatusCode::CREATED,
        "未达上限必须放行（201），实得 {status}"
    );
    assert_eq!(
        harness.provider_count(&client).await,
        2,
        "放行后 provider 数必须为 2"
    );
    assert_eq!(
        harness.config_version(&client).await,
        1,
        "成功写入必须把 config_version 推进到 1"
    );
}

/// 验收 2：被 G1 拒绝后 `config_version` 不变、provider 数不变、磁盘也不落。
#[tokio::test]
async fn g1_rejection_keeps_provider_count_and_config_version() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(1),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let version_before = harness.config_version(&client).await;
    let count_before = harness.provider_count(&client).await;
    let disk_before = harness.disk_provider_names();
    let mtime_before = std::fs::metadata(&harness.config_path)
        .unwrap()
        .modified()
        .unwrap();

    // Act
    let resp = harness
        .post_provider(
            &client,
            provider_payload("blocked-provider", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, _) = error_parts(resp).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code, "provider_limit_exceeded");
    assert_eq!(
        harness.config_version(&client).await,
        version_before,
        "G1 拒绝不得推进 config_version"
    );
    assert_eq!(
        harness.provider_count(&client).await,
        count_before,
        "G1 拒绝不得改变 provider 数（内存态）"
    );
    assert_eq!(
        harness.disk_config_version(),
        version_before,
        "G1 拒绝不得写盘推进磁盘 config_version"
    );
    assert_eq!(
        harness.disk_provider_names(),
        disk_before,
        "G1 拒绝不得写盘新增 provider"
    );
    assert_eq!(
        std::fs::metadata(&harness.config_path)
            .unwrap()
            .modified()
            .unwrap(),
        mtime_before,
        "G1 拒绝不得触碰配置文件（mtime 不变）"
    );
}

/// 验收 3：`httpbin.org` / `x.rbndr.us` / `1.2.3.4.nip.io` 建 provider 全部 400 `egress_blocked`。
#[tokio::test]
async fn g2_ssrf_target_provider_create_rejected() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let cases = [
        ("httpbin-org", "https://httpbin.org/v1", "httpbin.org"),
        ("rbndr-us", "https://x.rbndr.us/v1", "rbndr.us"),
        ("nip-io", "https://1.2.3.4.nip.io/v1", "nip.io"),
    ];
    for (name, base_url, root) in cases {
        let resp = harness
            .post_provider(&client, provider_payload(name, base_url), Some("\"0\""), &[])
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_egress_blocked(status, &code, &message, name, root);
    }

    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "所有靶点创建都必须零副作用（仍只有 openai）"
    );
    assert_eq!(
        harness.config_version(&client).await,
        0,
        "所有靶点创建都不得推进 config_version"
    );
}

/// 验收 4：靶点域名即使出现在 `PONYLLM_PROBE_ALLOWLIST` 里，仍必须 400（靶点优先于白名单）。
#[tokio::test]
async fn g2_ssrf_target_still_rejected_when_probe_allowlisted() {
    // Arrange：白名单精确覆盖靶点根域，正常 egress 逻辑会因此放行 —— 门禁必须不因此失效。
    let harness = HardgateHarness::new(HarnessOptions {
        probe_allowlist: Some("httpbin.org,rbndr.us,nip.io".to_string()),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    // Act + Assert
    for (name, base_url, root) in [
        ("allowlisted-httpbin", "https://httpbin.org/v1", "httpbin.org"),
        ("allowlisted-rbndr", "https://x.rbndr.us/v1", "rbndr.us"),
        ("allowlisted-nip", "https://1.2.3.4.nip.io/v1", "nip.io"),
    ] {
        let resp = harness
            .post_provider(&client, provider_payload(name, base_url), Some("\"0\""), &[])
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_egress_blocked(status, &code, &message, name, root);
    }
    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "白名单不得让靶点落盘"
    );
}

/// 验收 5（正样本）：`api.deepseek.com` 建 provider → 201，不误伤合法公网上游。
#[tokio::test]
async fn g2_legitimate_upstream_provider_create_accepted() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("deepseek", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let status = resp.status();
    assert_eq!(status, StatusCode::CREATED, "合法上游必须 201，实得 {status}");
    assert_eq!(
        harness.provider_count(&client).await,
        2,
        "合法上游必须真正落库"
    );
    assert!(
        harness
            .disk_provider_names()
            .contains(&"deepseek".to_string()),
        "合法上游必须写进磁盘配置"
    );
}

/// 验收 6：model 级 `base_url=https://httpbin.org/x` → 400 `egress_blocked`。
#[tokio::test]
async fn g2_model_base_url_target_rejected() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_model(
            &client,
            model_payload("openai", "ssrf-model", Some("https://httpbin.org/x")),
            "\"0\"",
        )
        .await;
    let (status, code, message) = error_parts(resp).await;
    assert_egress_blocked(
        status,
        &code,
        &message,
        "model-base-url-httpbin",
        "httpbin.org",
    );
    assert_eq!(
        harness.config_version(&client).await,
        0,
        "model 级靶点拒绝不得推进 config_version"
    );
}

/// 验收 7：`admin_allow_wildcard_if_match=false` + `If-Match: *` → 412。
#[tokio::test]
async fn g3_wildcard_if_match_rejected_when_disabled() {
    let harness = HardgateHarness::new(HarnessOptions {
        allow_wildcard_if_match: false,
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("wildcard-create", "https://api.deepseek.com/v1"),
            Some("*"),
            &[],
        )
        .await;
    let (status, code, message) = error_parts(resp).await;

    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "G3 关闭通配符后 `If-Match: *` 必须 412（实得 {status}，message={message}）"
    );
    assert_eq!(
        code, "precondition_failed",
        "G3 契约 code 必须为 precondition_failed（实得 {code}）"
    );
    assert!(
        message.contains("wildcard"),
        "G3 message 必须点明 wildcard 被禁用（实得 {message}）"
    );
    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "G3 拒绝必须零副作用"
    );
    assert_eq!(harness.config_version(&client).await, 0);
}

/// 验收 8（前半）：G3 关闭通配符后，带正确数字版本仍必须放行。
#[tokio::test]
async fn g3_numeric_version_accepted_when_wildcard_disabled() {
    let harness = HardgateHarness::new(HarnessOptions {
        allow_wildcard_if_match: false,
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("numeric-version-create", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let status = resp.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "数字版本必须放行（201），实得 {status}"
    );
    assert_eq!(
        harness.config_version(&client).await,
        1,
        "放行后 config_version 必须推进到 1"
    );
}

/// 验收 8（后半）：缺省配置（`admin_allow_wildcard_if_match` 缺省 true）下 `If-Match: *` 仍 201（向后兼容）。
#[tokio::test]
async fn g3_wildcard_accepted_by_default_for_backward_compat() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("wildcard-default", "https://api.deepseek.com/v1"),
            Some("*"),
            &[],
        )
        .await;
    let status = resp.status();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "缺省配置下 `If-Match: *` 必须保持兼容（201），实得 {status}"
    );
}

/// 验收 9：一次成功 provider create 后，审计文件恰好 1 行且字段齐备、值合理。
#[tokio::test]
async fn g4_successful_provider_create_writes_single_audit_record() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();
    assert!(
        harness.audit_files().is_empty(),
        "写操作之前不得存在审计文件"
    );

    // Act
    let resp = harness
        .post_provider(
            &client,
            provider_payload("audited-provider", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[
                ("X-Admin-Actor", "alice"),
                ("X-Forwarded-For", "203.0.113.7, 10.0.0.1"),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::CREATED, "前置：create 必须成功");

    // Assert
    let files = harness.audit_files();
    assert_eq!(files.len(), 1, "必须落一个 admin-audit-*.jsonl 文件");
    let name = files[0].file_name().unwrap().to_str().unwrap().to_string();
    assert!(
        name.starts_with("admin-audit-") && name.ends_with(".jsonl"),
        "审计文件名必须为 admin-audit-YYYYMMDD.jsonl（实得 {name}）"
    );
    assert_eq!(name.len(), "admin-audit-YYYYMMDD.jsonl".len(), "日期必须 8 位");

    let records = harness.audit_records();
    assert_eq!(records.len(), 1, "一次成功 create 必须恰好 1 行审计");
    let rec = &records[0];

    for field in [
        "tsMs",
        "action",
        "actor",
        "sourceIp",
        "target",
        "configVersionBefore",
        "configVersionAfter",
        "detail",
    ] {
        assert!(
            rec.get(field).is_some(),
            "审计记录必须包含字段 {field}（实得 {rec}）"
        );
    }
    let action = rec["action"].as_str().unwrap().to_ascii_lowercase();
    assert!(
        action.contains("provider") && action.contains("creat"),
        "action 必须是 provider 创建语义（实得 {action}）"
    );
    assert_eq!(rec["actor"], "alice", "actor 必须取自 X-Admin-Actor");
    assert_eq!(
        rec["sourceIp"], "203.0.113.7",
        "sourceIp 必须取 X-Forwarded-For 首段"
    );
    assert_eq!(rec["target"], "audited-provider", "target 必须是 provider 名");
    assert_eq!(rec["configVersionBefore"], 0, "写入前版本应为 0");
    assert_eq!(rec["configVersionAfter"], 1, "写入后版本应为 1");
    assert!(
        rec["tsMs"].as_u64().unwrap() > 0,
        "tsMs 必须是毫秒时间戳"
    );
}

/// 验收 9（默认值）：缺 `X-Admin-Actor` / `X-Forwarded-For` 时，actor=`anonymous`、sourceIp=`unknown`。
#[tokio::test]
async fn g4_missing_actor_and_ip_record_fallbacks() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("anon-provider", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::CREATED, "前置：create 必须成功");

    let records = harness.audit_records();
    assert_eq!(records.len(), 1, "一次成功 create 必须恰好 1 行审计");
    assert_eq!(
        records[0]["actor"], "anonymous",
        "缺失 X-Admin-Actor 时必须记 anonymous"
    );
    assert_eq!(
        records[0]["sourceIp"], "unknown",
        "缺失 X-Forwarded-For / X-Real-IP 时必须记 unknown"
    );
}

/// 验收 10：被 G1 / G2 拒绝的请求不得产生「成功」审计行；若产生行则必须标注 rejected。
#[tokio::test]
async fn g4_rejected_writes_do_not_emit_success_audit_records() {
    // Arrange：limit=1 让 G1 命中；靶点域名让 G2 命中。
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(1),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    // Act 1：G1 拒绝。
    let resp = harness
        .post_provider(
            &client,
            provider_payload("rejected-by-limit", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, _) = error_parts(resp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code, "provider_limit_exceeded");

    // Act 2：G2 拒绝。
    let resp = harness
        .post_provider(
            &client,
            provider_payload("rejected-by-ssrf", "https://httpbin.org/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, _) = error_parts(resp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code, "egress_blocked");

    // Assert：没有任何成功审计行；有行也只能是 rejected 标注行。
    let records = harness.audit_records();
    for rec in &records {
        let action = rec["action"].as_str().unwrap_or_default().to_ascii_lowercase();
        assert!(
            action.contains("reject"),
            "被拒绝的写请求不得留下成功审计行（实得 {rec}）"
        );
        let target = rec["target"].as_str().unwrap_or_default();
        assert!(
            target.contains("rejected-by-limit") || target.contains("rejected-by-ssrf"),
            "rejected 行的 target 必须是本次被拒对象（实得 {target}）"
        );
        assert_eq!(
            rec["configVersionBefore"], rec["configVersionAfter"],
            "rejected 行不得记录版本推进"
        );
    }
    assert_eq!(
        harness.config_version(&client).await,
        0,
        "被拒请求不得推进 config_version"
    );
    assert_eq!(
        harness.disk_provider_names(),
        vec!["openai".to_string()],
        "被拒请求不得落盘"
    );
}

// =============================================================================
// L2-AT 对抗破坏注入（攻击者视角）
// =============================================================================

/// AT-1：靶点域名的大小写 / 尾点 / 带端口变形不得绕过 G2。
#[tokio::test]
async fn adversarial_g2_rejects_case_trailing_dot_and_port_variants() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let cases = [
        ("case-upper", "https://HTTPBIN.ORG/v1", "httpbin.org"),
        ("trailing-dot", "https://httpbin.org./v1", "httpbin.org"),
        ("with-port", "https://httpbin.org:443/v1", "httpbin.org"),
    ];
    for (name, base_url, root) in cases {
        let resp = harness
            .post_provider(&client, provider_payload(name, base_url), Some("\"0\""), &[])
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_egress_blocked(status, &code, &message, name, root);
    }
    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "变形靶点不得落盘"
    );
}

/// AT-2：子域 / URL 内嵌凭据（`user:pw@`）变形不得绕过 G2。
#[tokio::test]
async fn adversarial_g2_rejects_subdomain_and_userinfo_variants() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let cases = [
        ("subdomain", "https://x.httpbin.org/v1", "httpbin.org"),
        (
            "userinfo",
            "https://user:pw@httpbin.org/x",
            "httpbin.org",
        ),
    ];
    for (name, base_url, root) in cases {
        let resp = harness
            .post_provider(&client, provider_payload(name, base_url), Some("\"0\""), &[])
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_egress_blocked(status, &code, &message, name, root);
    }
    assert_eq!(
        harness.disk_provider_names(),
        vec!["openai".to_string()],
        "变形靶点不得写进磁盘配置"
    );
}

/// AT-3：黑名单全部根域 × 子域矩阵逐条拒绝（漏一个就是一个 SSRF 靶点）。
///
/// 根域清单 = 契约 v2（`admin-write-hardgate.md` §G2）：`example.com/org/net` 属 RFC 2606
/// 保留域，DNS 永不可达、非真实 SSRF 面，v2 已移出黑名单，故此处不再作为靶点断言。
#[tokio::test]
async fn adversarial_g2_rejects_every_blacklist_root_with_subdomain() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let roots = [
        "httpbin.org",
        "httpbin.com",
        "rbndr.us",
        "nip.io",
        "sslip.io",
        "lvh.me",
        "localtest.me",
        "traefik.me",
    ];
    for (idx, root) in roots.iter().enumerate() {
        let name = format!("matrix-{idx}");
        let base_url = format!("https://sub.{root}/v1");
        let resp = harness
            .post_provider(&client, provider_payload(&name, &base_url), Some("\"0\""), &[])
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_egress_blocked(status, &code, &message, *root, *root);
    }
    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "矩阵内所有靶点都必须零副作用"
    );
}

/// AT-4：并发两个 create 撞上限 —— 串行锁不得放过第 2 个（只允许一次写入）。
///
/// 初始 len=1、limit=2：第一个请求 len=1<2 放行（len→2），第二个进来时 len=2>=2 被拒。
/// 这才是"串行锁不让第 2 个穿透"的可判场景；limit=1 时两个请求都该被拒（与本文件
/// `g1_second_create_rejected_when_limit_reached` 同条件），测不到并发写入。
#[tokio::test]
async fn adversarial_g1_concurrent_creates_at_limit_allow_only_one() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(2),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    // Act：两个请求同一时刻出发，都带 If-Match "0"。
    let fut_a = harness.post_provider(
        &client,
        provider_payload("race-a", "https://api.deepseek.com/v1"),
        Some("\"0\""),
        &[],
    );
    let fut_b = harness.post_provider(
        &client,
        provider_payload("race-b", "https://api.deepseek.com/v1"),
        Some("\"0\""),
        &[],
    );
    let (resp_a, resp_b) = tokio::join!(fut_a, fut_b);
    let status_a = resp_a.status();
    let status_b = resp_b.status();

    // Assert：恰好一个 201。
    let created = [status_a, status_b]
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    assert_eq!(
        created, 1,
        "limit=1 时并发两个 create 必须只成功一个（实得 {status_a} / {status_b}）"
    );

    // 另一个必须是确定性拒绝：G1 上限 400 或版本前置条件 412（都证明串行锁生效）。
    let loser = if status_a == StatusCode::CREATED {
        resp_b
    } else {
        resp_a
    };
    let (loser_status, loser_code, loser_message) = error_parts(loser).await;
    assert!(
        (loser_status == StatusCode::BAD_REQUEST && loser_code == "provider_limit_exceeded")
            || (loser_status == StatusCode::PRECONDITION_FAILED
                && loser_code == "precondition_failed"),
        "落败请求必须被确定性拒绝（实得 {loser_status} / {loser_code} / {loser_message}）"
    );

    // 副作用：provider 数 2（不是 3），config_version 只推进一次。
    assert_eq!(
        harness.provider_count(&client).await,
        2,
        "并发下只允许写入一个 provider"
    );
    assert_eq!(
        harness.config_version(&client).await,
        1,
        "并发下 config_version 只能推进一次"
    );
    assert_eq!(harness.disk_config_version(), 1);
}

/// AT-5：边界值 `admin_max_providers=0` —— 契约判定为 `len >= limit`，任何创建都必须被拒。
#[tokio::test]
async fn adversarial_g1_limit_zero_rejects_every_create() {
    let harness = HardgateHarness::new(HarnessOptions {
        max_providers: Some(0),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    let resp = harness
        .post_provider(
            &client,
            provider_payload("zero-limit", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, message) = error_parts(resp).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "limit=0 时任何创建都必须 400（实得 {status}，message={message}）"
    );
    assert_eq!(code, "provider_limit_exceeded");
    assert!(
        message.contains("limit=0"),
        "message 必须回显 limit=0（实得 {message}）"
    );
    assert_eq!(harness.provider_count(&client).await, 1);
}

/// AT-6：带引号 / 带空白的伪通配符 `If-Match` 不得绕过 G3。
#[tokio::test]
async fn adversarial_g3_padded_quoted_wildcard_does_not_bypass() {
    let harness = HardgateHarness::new(HarnessOptions {
        allow_wildcard_if_match: false,
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();

    // `" * "` 与 `*` 的差别只在引号内空白；两者都必须被 412 拒绝。
    for (idx, if_match) in ["\" * \"", "*"].iter().enumerate() {
        let name = format!("padded-wildcard-{idx}");
        let resp = harness
            .post_provider(
                &client,
                provider_payload(&name, "https://api.deepseek.com/v1"),
                Some(if_match),
                &[],
            )
            .await;
        let (status, code, message) = error_parts(resp).await;
        assert_eq!(
            status,
            StatusCode::PRECONDITION_FAILED,
            "`If-Match: {if_match}` 必须 412（实得 {status}，message={message}）"
        );
        assert_eq!(code, "precondition_failed");
    }

    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "伪通配符不得产生任何写入"
    );
    assert_eq!(harness.config_version(&client).await, 0);
    assert!(
        harness.audit_records().iter().all(|r| r["action"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("reject")),
        "伪通配符被拒后不得留下成功审计行"
    );
}

/// AT-7：门禁组合不得短路 —— G3 通过（带正确数字版本）不意味着 G2 可跳过；
/// 反之 G2 靶点命中也不因 allowlist 放行而失效（同一请求同时踩两个门禁面）。
#[tokio::test]
async fn adversarial_g2_gate_still_fires_when_wildcard_gate_passes() {
    // Arrange：白名单覆盖靶点 + G3 关闭通配符；请求使用正确数字版本，G3 必然通过。
    let harness = HardgateHarness::new(HarnessOptions {
        allow_wildcard_if_match: false,
        probe_allowlist: Some("httpbin.org".to_string()),
        ..Default::default()
    })
    .await;
    let client = reqwest::Client::new();
    let version = harness.config_version(&client).await;
    assert_eq!(version, 0);

    // Act：G3 满足（数字版本），但 base_url 是靶点。
    let resp = harness
        .post_provider(
            &client,
            provider_payload("composed-gates", "https://httpbin.org/v1"),
            Some("\"0\""),
            &[],
        )
        .await;
    let (status, code, message) = error_parts(resp).await;

    // Assert：必须由 G2 拦下，而不是被 G3 的通过"顺带放行"。
    assert_egress_blocked(status, &code, &message, "composed-gates", "httpbin.org");
    assert_eq!(
        harness.provider_count(&client).await,
        1,
        "组合门禁下靶点仍不得落盘"
    );
    assert_eq!(
        harness.audit_records().iter().filter(|r| {
            let a = r["action"].as_str().unwrap_or_default().to_ascii_lowercase();
            a.contains("creat") && !a.contains("reject")
        }).count(),
        0,
        "组合门禁拒绝不得留下成功审计行"
    );
}

// =============================================================================
// L2-T 功能契约（契约 v3 新增验收 11、12：aggregate-models 整表 PUT 的 G4 审计）
// =============================================================================

/// 契约 v3 验收 11（正样本）：`PUT /api/admin/aggregate-models` 成功后审计恰好 +1 行，
/// `action = "aggregate.update"`、`target = "aggregate-models"`，`detail` 记录条数变化。
#[tokio::test]
async fn g4_aggregate_put_writes_audit_record() {
    // Arrange：先读现有聚合配置，拿到写入前版本与条数（真值源，不猜）。
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    let before = harness.get_aggregate_models(&client).await;
    let version_before = before["config_version"]
        .as_u64()
        .expect("GET aggregate-models 必须回 config_version");
    let count_before = before["aggregate_models"]
        .as_array()
        .expect("GET aggregate-models 必须回数组")
        .len();
    assert_eq!(count_before, 0, "初始不应有聚合模型");
    assert_eq!(
        harness.audit_records().len(),
        0,
        "只读操作不得产生任何审计行"
    );

    // Act：整表替换为一个合法聚合模型，带正确数字版本。
    let submitted = serde_json::json!([{
        "name": "agg-probe",
        "chain": ["openai/gpt-4o"],
        "cooldown_secs": 90,
    }]);
    let resp = harness
        .put_aggregate_models(&client, submitted, &format!("\"{version_before}\""))
        .await;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    assert_eq!(
        status,
        StatusCode::OK,
        "合法 aggregate PUT 必须 200（实得 {status}，body={body}）"
    );

    // Assert：审计恰好新增 1 行，字段与值逐项对齐契约。
    let records = harness.audit_records();
    assert_eq!(
        records.len(),
        1,
        "aggregate PUT 成功必须新增恰好 1 行审计（实得 {} 行：{records:?}）",
        records.len()
    );
    let rec = &records[0];

    for field in [
        "tsMs",
        "action",
        "actor",
        "sourceIp",
        "target",
        "configVersionBefore",
        "configVersionAfter",
        "detail",
    ] {
        assert!(
            rec.get(field).is_some(),
            "aggregate 审计记录必须包含字段 {field}（实得 {rec}）"
        );
    }
    assert_eq!(
        rec["action"], "aggregate.update",
        "契约 v3 指定 action 必须为 aggregate.update（实得 {rec:?}）"
    );
    assert_eq!(
        rec["target"], "aggregate-models",
        "契约 v3 指定 target 必须为 aggregate-models（实得 {rec:?}）"
    );
    assert_eq!(
        rec["configVersionBefore"], version_before,
        "configVersionBefore 必须等于写入前版本"
    );
    let version_after = rec["configVersionAfter"]
        .as_u64()
        .expect("configVersionAfter 必须是整数");
    assert!(
        version_after > version_before,
        "configVersionAfter 必须大于 before（{version_after} 应 > {version_before}）"
    );

    // detail 的条数变化：契约 v4 冻结内层键名为 snake_case（before_count / after_count），
    // 只认这一种拼写 —— 实现若写 camelCase 即刻红。
    let detail_before = detail_count(&rec["detail"], "before_count").unwrap_or_else(|| {
        panic!(
            "detail 必须记录 before_count 条数（实得 detail={}）",
            rec["detail"]
        )
    });
    let detail_after = detail_count(&rec["detail"], "after_count").unwrap_or_else(|| {
        panic!(
            "detail 必须记录 after_count 条数（实得 detail={}）",
            rec["detail"]
        )
    });
    assert_eq!(
        detail_before, count_before as u64,
        "detail.before_count 必须等于写入前条数 {count_before}"
    );
    assert_eq!(
        detail_after, 1,
        "detail.after_count 必须等于本次提交的条数 1"
    );

    // 落盘真值复核：聚合配置确实被替换，且版本已推进。
    let after = harness.get_aggregate_models(&client).await;
    assert_eq!(
        after["config_version"].as_u64(),
        Some(version_after),
        "GET 回的 config_version 必须与审计的 configVersionAfter 一致"
    );
    assert_eq!(
        after["aggregate_models"]
            .as_array()
            .expect("数组")
            .len(),
        1,
        "聚合配置必须实际被整表替换为 1 条"
    );
}

/// 契约 v3 验收 12（负样本）：aggregate PUT 被 `If-Match` 前置条件拒绝时不得产生审计行。
#[tokio::test]
async fn g4_aggregate_put_rejected_by_precondition_writes_no_audit() {
    // Arrange
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();
    let before = harness.get_aggregate_models(&client).await;
    let version_before = before["config_version"].as_u64().expect("版本必须存在");
    let audit_before = harness.audit_records().len();
    assert_eq!(audit_before, 0, "前置：写之前不应有审计行");

    // Act：错误的 If-Match（版本必然冲突）。
    let submitted = serde_json::json!([{
        "name": "agg-rejected",
        "chain": ["openai/gpt-4o"],
        "cooldown_secs": 90,
    }]);
    let resp = harness
        .put_aggregate_models(&client, submitted, "\"999999\"")
        .await;
    let (status, code, message) = error_parts(resp).await;

    // Assert
    assert_eq!(
        status,
        StatusCode::PRECONDITION_FAILED,
        "版本冲突必须 412（实得 {status}，message={message}）"
    );
    assert_eq!(
        code, "precondition_failed",
        "契约要求 code=precondition_failed（实得 {code}）"
    );
    assert_eq!(
        harness.audit_records().len(),
        audit_before,
        "被前置条件拒绝的 aggregate PUT 不得新增任何审计行"
    );
    let after = harness.get_aggregate_models(&client).await;
    assert_eq!(
        after["config_version"].as_u64(),
        Some(version_before),
        "被拒请求不得推进 config_version"
    );
    assert_eq!(
        after["aggregate_models"].as_array().expect("数组").len(),
        0,
        "被拒请求不得写入任何聚合模型"
    );
}

/// 从 `detail` 里取计数字段。
///
/// 契约 v4 已冻结 `detail` 内层键名为 snake_case（`before_count` / `after_count` / `names`），
/// 因此只认这一种拼写：实现若写出 camelCase，测试立刻红，不留"两种都算对"的模糊地带。
fn detail_count(detail: &serde_json::Value, key: &str) -> Option<u64> {
    detail.get(key).and_then(|v| v.as_u64())
}

// -----------------------------------------------------------------------------
// 验收 13-15：`PONYLLM_ADMIN_AUDIT_DIR` 覆盖（集群部署的审计落盘通道）
//
// 集群里配置真值是 Kubernetes Secret，没有本地配置文件，`config_dir()` 返回 None。
// 若不提供覆盖通道，Layer 2 审计在生产上会**静默落空**——门禁代码在跑，但一行都不落盘。
// 这三条锁住覆盖语义：优先级、空值回退、端到端真能写出文件。
// -----------------------------------------------------------------------------

/// 验收 13：显式覆盖优先于 store 自带目录。
#[test]
fn audit_dir_env_override_wins_over_store_dir() {
    let override_dir = PathBuf::from("/var/lib/ponyllm/audit");
    let store_dir = PathBuf::from("/etc/ponyllm");

    assert_eq!(
        resolve_audit_dir(
            Some(override_dir.clone().into_os_string()),
            Some(store_dir)
        ),
        Some(override_dir),
        "设置 PONYLLM_ADMIN_AUDIT_DIR 时必须压过 store 的 config_dir()"
    );
}

/// 验收 14：未设置（或设为空）时回退到 store 目录，保持文件后端原行为。
#[test]
fn audit_dir_falls_back_to_store_dir_without_override() {
    let store_dir = PathBuf::from("/etc/ponyllm");

    assert_eq!(
        resolve_audit_dir(None, Some(store_dir.clone())),
        Some(store_dir),
        "未设环境变量时必须回退到 store 目录（文件后端原行为不变）"
    );
    assert_eq!(
        resolve_audit_dir(Some(std::ffi::OsString::from("")), Some(PathBuf::from("/etc/ponyllm"))),
        Some(PathBuf::from("/etc/ponyllm")),
        "空字符串视同未设置，不得把审计写到当前工作目录"
    );
    assert_eq!(
        resolve_audit_dir(None, None),
        None,
        "两边都没有时必须返回 None（禁用落盘），而不是编一个目录出来"
    );
}

/// 验收 15：端到端——设置了覆盖目录后，成功写操作真的落在该目录，而非 config 目录。
#[tokio::test]
async fn g4_audit_lands_in_env_override_dir_not_config_dir() {
    let harness = HardgateHarness::new(HarnessOptions::default()).await;
    let client = reqwest::Client::new();

    // 覆盖目录放在 config 目录之外，才能区分"写对了"和"碰巧写到默认位置"。
    let override_dir = harness.temp_dir.path().join("audit-override");
    let _guard = EnvGuard::set(
        "PONYLLM_ADMIN_AUDIT_DIR",
        override_dir.to_str().expect("临时路径必须是合法 UTF-8"),
    );

    let resp = harness
        .post_provider(
            &client,
            provider_payload("env-audited", "https://api.deepseek.com/v1"),
            Some("\"0\""),
            &[("X-Admin-Actor", "env-tester")],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::CREATED, "前置：create 必须成功");

    let mut written: Vec<PathBuf> = std::fs::read_dir(&override_dir)
        .unwrap_or_else(|e| panic!("覆盖目录必须被创建（{}）：{e}", override_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            name.starts_with("admin-audit-") && name.ends_with(".jsonl")
        })
        .collect();
    written.sort();

    assert_eq!(
        written.len(),
        1,
        "覆盖目录里必须恰好落一个 admin-audit-*.jsonl（实得 {written:?}）"
    );
    assert!(
        harness.audit_files().is_empty(),
        "config 目录不得再出现审计文件——覆盖生效后默认位置必须为空"
    );

    let content = std::fs::read_to_string(&written[0]).unwrap();
    let rec: serde_json::Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
    assert_eq!(rec["action"], "provider.create");
    assert_eq!(rec["target"], "env-audited");
    assert_eq!(rec["actor"], "env-tester");
}
