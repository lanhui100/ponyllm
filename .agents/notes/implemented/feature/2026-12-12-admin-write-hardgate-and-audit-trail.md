# Agent Note: admin 写入口硬门禁与持久审计

Status: implemented

## Problem

2026-12-11 在对生产网关 `tokens.ponyjob.top` 做配置盘点时发现：live 配置里累积了
**549 个 provider / 1087 个模型**，其中 542 个 provider 是历次安全验收（尤其是
`.dev-team/report/SECURITY-AUDIT-2026-10-06.md` 之后的 SSRF/egress 复验）留下的残留——
56 个是指向 `httpbin.org`/`rbndr.us`/`nip.io` 的靶点，486 个是自动生成的镜像变体。
这批残留从 2026-09 一直挂到 2026-12，导致 `/v1/models` 越过客户端 1000 条截断线，
整族模型轮转失效（客户端侧修复见 `.agents/notes/implemented/` 下家族轮转相关记录）。

根因不是"有人乱写"，而是**写入口只有开关、没有边界**。取证结论（四条同时成立才放行）：

1. `check_admin_write_enabled`（`crates/ponyllm-server/src/routes/admin.rs:1433`）是唯一的
   粗粒度灰度开关，打开后不限制任何数量——没有 provider/模型数量上限。
2. `egress::check_probe_url_fast`（`crates/ponyllm-server/src/egress.rs:408`）对**域名**是直接
   放行，只拦私网 IP 与 metadata 地址。`httpbin.org`/`rbndr.us` 都是合法公网域名，从 SSRF
   策略看"完全合规"——靶点识别与 SSRF 防护是两件事，前者一直没有实现。
3. `check_if_match`（`admin.rs:1450`）把 `If-Match: *` 当作免检通行证直接 `Ok(())`，任何
   自动化脚本都能无版本冲突地批量写入，542 次写入正是这么发生的。
4. 成功的写入只留一行 `tracing::info!("admin created provider")`，无持久审计、无操作者、
   无前后差异——出事之后查不出"谁在什么时候写了 500 个"。

## Decision

在 admin 写入口落地两层门禁，代码分布在 `crates/ponyllm-server/src/{egress.rs,admin_audit.rs,routes/admin.rs}`
与 `crates/ponyllm-config/src/config.rs`，契约冻结在 `.dev-team/contracts/admin-write-hardgate.md`（v3）。

**Layer 1 — 写时硬门（拒绝在写入之前发生，零副作用）**

- **G1 provider 数量上限**：新增配置 `gateway.admin_max_providers: Option<usize>`（缺省 `None`
  即不限制，向后兼容）。`handle_admin_create_provider` 在 `providers.len() >= limit` 时返回
  `400 provider_limit_exceeded`，且在任何写盘/改内存态之前返回，保证 `config_version` 不变。
- **G2 SSRF 靶点黑名单**：`egress::probe_target_blacklisted` 对 8 个根域名做后缀匹配
  （`httpbin.org`/`httpbin.com`/`rbndr.us`/`nip.io`/`sslip.io`/`lvh.me`/`localtest.me`/`traefik.me`），
  provider 的 `base_url`/`chat_url`/`responses_url`/`messages_url` 与 model 的 `base_url` 全部覆盖，
  命中返回 `400 egress_blocked`。判定**在 `probe_allowlisted` 之前**，因此
  `PONYLLM_PROBE_ALLOWLIST` 不能豁免靶点。
- **G3 通配符 If-Match 开关**：新增配置 `gateway.admin_allow_wildcard_if_match: bool`
  （缺省 `true`，不破坏既有 84 处调用方）。置 `false` 时 `If-Match: *`（含 `"*"`、`" * "` 变体）
  返回 `412 precondition_failed`，倒逼调用方带真实 `config_version`。

**Layer 2 — 持久审计（写入成功后落盘，失败不影响业务）**

新模块 `crates/ponyllm-server/src/admin_audit.rs`：每次成功的 admin 写操作向
`<config 目录>/admin-audit-YYYYMMDD.jsonl` 追加一行 camelCase JSON，字段为
`tsMs`/`action`/`actor`/`sourceIp`/`target`/`configVersionBefore`/`configVersionAfter`/`detail`。
覆盖 provider/model 六条 CUD 路径与 `PUT /api/admin/aggregate-models` 整表替换。
`actor` 取 `X-Admin-Actor`（缺失记 `anonymous`，因为"不知道是谁"本身值得留痕），
`sourceIp` 取 `X-Forwarded-For` 首段（后续段可被调用方伪造）→ `X-Real-IP` → `unknown`。
审计写失败只 `tracing::warn!`：业务写入已经成功，回滚它比缺一行审计更糟。
被 G1/G2/G3 拒绝的请求不产生成功审计行，审计文件因此是"实际改变了 live 配置的操作"的完整记录。

**为落盘而放开的只读路径**：`ConfigStore` trait 原本不暴露配置路径。新增带默认实现的
`config_dir() -> Option<PathBuf>`（`crates/ponyllm-server/src/admin_store.rs:122`），
`FileConfigStore` 返回配置文件的 parent，Kubernetes/内存后端走默认 `None`（Secret 没有
本地兄弟目录，在 pod 文件系统上造一个会在重调度时丢失）。语义变化仅限"能问出目录"，不影响任何既有行为。

**集群部署的落盘通道（生产上线时补齐）**：`config_dir()` 在 Kubernetes 后端返回 `None` 意味着
审计在生产上会**静默落空**——门禁代码在跑，但一行都不落盘。上线前补了
`PONYLLM_ADMIN_AUDIT_DIR` 环境变量覆盖，解析顺序为
`环境变量 > store.config_dir() > None`（`routes/admin.rs::resolve_audit_dir`，空字符串视同未设置）。
`deploy/ponyllm-deployment.yaml` 为 4 个 Deployment 统一注入 `/var/lib/ponyllm/audit`：
admin 面路由钉死 dev 单副本（`deploy/ponyllm-ingress-routes.yaml:206`，2026-10-01 单写者 ADR），
而 dev 的 `/var/lib/ponyllm` 挂的是持久 PVC `ponyllm-data`，审计因此跨发版不丢；
其余三个副本该目录是 emptyDir，写上只是为了路由若变更仍有落点，不是持久保证。

## Alternatives considered

- **只做运维侧告警（Layer 3），不改代码**：provider 数量突变确实能被监控抓到，但告警是事后补救——
  542 个残留挂了三个月没人发现，说明"事后可见"不等于"事中被拦"。而且告警依赖有人看，写时拒绝
  不依赖任何人。否决作为唯一手段，保留为后续独立事项。

- **把 `example.com`/`example.org`/`example.net` 也列入 G2 黑名单**（契约 v1 的原方案）：三者是
  RFC 2606 保留域名，DNS 永不解析到真实主机，既做不了 SSRF 外泄落点也穿不了内网；而它们是本仓
  既有测试的通用占位符（`egress_pool_admin_tests` 10 处、`admin_write_tests` 3 处），纳入只会
  制造无意义回归。v2 已移除，黑名单只保留**真正有风险的两类**：DNS 重绑定服务（能把公网域名
  解析到内网）与公网回显服务（可作外泄落点）。

- **G3 直接禁掉 `If-Match: *`（缺省 false）**：会一次性打断 84 处既有调用方与全部既有测试，
  属于把安全改进做成破坏性变更。改为配置开关、缺省保持旧行为，由运维在生产显式置 `false`——
  能力先到位，切换是独立的一次显式决定。

- **审计写失败时回滚业务写入**：看似"要么全成要么全不成"更干净，实际上把审计文件变成了配置
  写入的单点故障——磁盘满就会让整个 admin API 不可用。选择 warn 并继续，宁可缺审计也不阻断
  运维通道。

- **复用 `tracing` 结构化日志做审计**：日志随 pod 重启丢失、无保留策略、无法按 `action` 检索，
  且与业务日志混流。append-only JSONL 是同一目录下最低成本的持久化形态，且与既有
  `segments.rs` 的分段落盘范式一致。

- **把 `admin_max_providers` 做成硬编码常量**：不同部署（单人 dev vs 多租户生产）合理上限差异
  很大，硬编码要么太松要么太紧。做成 `Option<usize>` 配置项，缺省不限制，让部署方按自己的
  拓扑定值。

- **让 KubernetesConfigStore 自己算出一个审计目录（如 `/var/lib/ponyllm` 常量）**：把路径决策
  焊进 store 实现，部署方就失去了换位置的能力，而"审计写在哪"本就是部署拓扑问题（哪块卷持久、
  哪个副本写）。改为环境变量覆盖，store 只负责"文件后端能说出自己目录"，两者职责不混。

- **审计走日志采集（fluentd 已在采集 /var/log）而不是写文件**：能让审计进日志系统、无需挂卷，
  但审计需要能被精确检索（按 `action`/`actor`/`configVersion`）与长期留存，混进容器日志流后
  检索成本高、按天切分也失效。JSONL 分日文件 + 显式目录更可控。否决。

## Consequences

- 新增 25 条验收测试（`crates/ponyllm-server/tests/acceptance_admin_hardgate_tests.rs`）：
  功能契约 13 条 + 对抗破坏注入 7 条 + aggregate 审计 2 条 + 审计目录解析 3 条
  （覆盖优先级 / 空值回退 / 端到端落到覆盖目录），全部走黑盒 HTTP 或纯函数，
  三重断言（状态码 + `error.code` + 副作用如 provider 数/`config_version`/审计行数）。
- 反证已做：把 `probe_target_blacklisted` 临时改回 `None`，8 条用例立即变红（12 passed / 8 failed），
  证明断言不是空转。
- 零回归：`admin_write_tests` 17/17、`acceptance_sec_ssrf_tests` 4/4、`aggregate_model_tests`、
  全仓 `cargo test --workspace` 全绿，`cargo check --workspace` exit 0。
- 默认行为不变：`admin_max_providers` 缺省 `None`、`admin_allow_wildcard_if_match` 缺省 `true`，
  现有部署升级后无需改任何配置即可运行。
- **生产尚未切换**：本波只做能力。要让本次事故的防线真正生效，运维需在 live 配置加
  `[gateway] admin_max_providers = <合理上限>` 与 `admin_allow_wildcard_if_match = false`。
  这是独立的一次配置变更，不在本决策范围内。
- Layer 3（provider 数量突变告警）未做，见 Alternatives。
- 审计文件的轮转与保留策略未做：当前按自然日分文件，永久增长。数据量极小（每次写操作一行），
  但在高写入频率部署上需要补保留策略。
- 集群部署的审计依赖 `PONYLLM_ADMIN_AUDIT_DIR` 指向持久卷才有跨发版保证。当前只有 dev
  （admin 面唯一写入副本）挂的是 PVC；preprod/proserver/tencent 的同名目录是 emptyDir，
  写入会在重调度时丢失。真要让所有副本都持久，需要各节点建 PVC，属独立事项。
