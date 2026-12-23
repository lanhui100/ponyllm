# Agent Note: 模型生命周期治理：有效期自动清理、全模型定时探活与 Skill 代理增强

Status: implemented

## Problem

当前 `ponyllm` 已具备通过 Admin API 动态接入免费模型（`skills/ponyllm-add-model`、`skills/ponyllm-zen-free`）、单模型按需拨测（`POST /api/admin/models/{name}/test`）以及模型级出站代理（`ModelConfig.proxy` + `GET /api/admin/proxy/status`）等基础能力，但在面向“Agent 全网自动发现并接入免费/限时模型资源”以及长期全量模型运维场景下，存在三个结构性缺口：

1. **模型缺少生命周期与过期清理机制**：`ModelConfig`（`crates/ponyllm-config/src/config.rs`）没有有效期字段。大量免费、preview 或限时活动模型过期后仍残留在配置文件、`/v1/models` 列表与路由候选中，只能依赖人工按双证据手动下架，导致请求被路由到已失效上游并污染控制台。
2. **缺少全模型周期性探活与控制台失活告警**：现有 `handle_admin_test_model`（`crates/ponyllm-server/src/routes/admin/models.rs`）仅支持用户在 Web 控制台点击“测试”按钮时按需单次触发，无法自动覆盖全量模型。对于没有明确截止日期的免费模型或突然凭据失效/下架的常驻模型，运维人员无法在模型管理列表第一时间感知失活状态。
3. **Skill 规则滞后于网关能力**：网关已在 `crates/ponyllm-server/src/routes/admin/models.rs` 和 `crates/ponyllm-server/src/egress.rs` 支持模型级 HTTP(S) 代理及 `GET /api/admin/proxy/status` 查询，但 `skills/ponyllm-add-model/SKILL.md` 与 `skills/ponyllm-zen-free`（含 `scripts/zen_free.py`）仍沿用旧契约 I3（禁止填写模型级 `proxy`），且未提供有效期参数（`--expires-at` / `--ttl`）。

相关历史决策与基线：
- `.agents/notes/implemented/feature/2026-10-07-ponyllm-add-model-skill.md`
- `.agents/notes/implemented/feature/2026-10-09-ponyllm-zen-free-skill.md`
- `.agents/notes/implemented/feature/2026-10-18-web-model-test-icon-button.md`
- `.agents/notes/implemented/bug-fix/2026-10-18-fix-model-probe-protocols-and-proxy.md`
- `.agents/notes/implemented/feature/2026-12-12-admin-write-hardgate-and-audit-trail.md`

## Decision

拟引入一套统一的 **模型生命周期治理机制**，将“已知有效期自动清理（TTL/Expiry）”、“全模型低频定时探活（Liveness Probing）”与“Skill 代理/有效期接入规范”整合为四个解耦但协同的层面。

### 1. 数据模型与配置契约

1. **`ModelConfig` 扩展（`crates/ponyllm-config/src/config.rs`）**：
   - 新增可选字段 `expires_at: Option<String>`（`#[serde(default, skip_serializing_if = "Option::is_none")]`），使用严格 RFC 3339 UTC 时间戳（如 `2026-12-31T23:59:59Z`）。未填写表示永不过期，完全向后兼容既有 TOML/JSON 配置。
   - 新增可选元数据 `lifecycle_note: Option<String>`（可选，用于记录免费资源来源或活动说明，便于审计排查）。
2. **Admin API 契约（`crates/ponyllm-server/src/routes/admin/types.rs` 与 `models.rs`）**：
   - `CreateModelPayload` 与 `UpdateModelPayload` 新增 `expires_at: Option<String>`；服务端在写入时校验 RFC 3339 合法性（非法格式返回 `400 invalid_expires_at`；新建时若传入过去时间返回 `400 expires_at_in_past`）。
   - `AdminModelView` 新增 `expires_at: Option<String>`、`is_expired: bool` 及只读运行态摘要 `liveness: Option<ModelLivenessView>`。
3. **全局治理配置段（`ConfigFile`）**：
   - 新增 `[model_lifecycle]`（默认值零配置可用）：
     - `expiry_grace_hours: u64`（默认 `24`，过期后先软拦截、宽限期满再物理删除）。
     - `expiry_reap_interval_mins: u64`（默认 `15`，后台清理扫描周期）。
     - `cascade_delete_empty_provider: bool`（默认 `false`，或仅对明确标记为临时/自动清理清空的 provider 启用，防止误删常驻空 provider）。
     - `probe_enabled: bool`（默认 `true`）。
     - `probe_interval_hours: u64`（默认 `6`，即每日 4 次；合法范围建议 `2..=24`）。
     - `probe_skip_if_active_within_hours: u64`（默认 `4`，近期有真实业务 200 成功则免探）。
     - `probe_max_concurrency: usize`（默认 `2`，单轮错峰低并发）。
     - `probe_inactive_threshold: u32`（默认 `2`，非硬错误连续失败阈值）。

### 2. 有效期拦截与后台自动清理（Expiry & Reaper）

采用 **“读路径实时软下线 + 后台宽限期物理清理”** 两阶段模型：
- **实时软下线（零延迟生效）**：
  - 数据面路由候选解析与 `/v1/models` 列表在每次查询时判断 `expires_at <= now`，已过期模型立即不再对外暴露、不再参与路由和 `auto` 策略选路。
  - 管理面 `/api/admin/models` 仍可见处于宽限期内的已过期模型（标记 `is_expired: true`），允许运维或 Agent 在宽限期内通过 `PUT` 延长 `expires_at` 续期，免去重配字段。
- **后台物理清理（Reaper）**：
  - 仅在 `ConfigStore` 可用且启用清理时运行定时任务；每轮扫描发现 `now >= expires_at + expiry_grace_hours` 的模型。
  - 复用 `admin_store.rs` 的 CAS（`ConfigVersion`）机制写回配置，遇到 `ConfigStoreError::Conflict` 时拉取最新版本退避重试；多副本部署时复用 `refresh_lock.rs` 的 PostgreSQL advisory lock 避免并发写冲突。
  - 清理前同步从同配置中其他模型的 `fallbacks` 列表移除悬空引用（或记录告警），并在 `admin_audit.rs` 写入审计日志（actor 为 `system:model-expiry-reaper`），必要时经 `alerts.rs` 发出通知。

### 3. 全模型定时探活（Liveness Probing）

- **复用统一拨测核心**：将 `crates/ponyllm-server/src/routes/admin/models.rs` 中 `handle_admin_test_model` 的底层执行逻辑抽离为可复用的内部服务函数 `probe_single_model(state, config, provider, model)`，统一覆盖 Chat / Responses / Anthropic / Antigravity / OpenCode Zen Free 协议与模型级/Provider 级代理、egress 防护与日志脱敏。
- **每日 3–4 次错峰调度 + 真实流量免探**：
  - 后台调度器按 `probe_interval_hours`（默认 6 小时，每日 4 次）运行一轮全量巡检，对模型顺序做随机抖动（jitter）并限制最大并发为 `probe_max_concurrency`（默认 2）。
  - 探活前检查运行态指标（`MetricsCollector` / 最近成功时间戳）：若该 `(provider, model)` 在过去 `probe_skip_if_active_within_hours` 内已有真实业务 HTTP 200 成功返回，则直接刷新 `status = healthy`、`source = live_traffic` 并跳过主动拨测，避免浪费付费 token 与免费额度。
  - 手动触发 `POST /api/admin/models/{name}/test` 后同样实时回写探活状态缓存，保证手动复测结果立即反映在列表上。
- **状态机与错误分类**：
  - `unknown`：刚启动尚未探活且无近期流量。
  - `healthy`：探活 200 或近期真实流量成功（`consecutive_failures` 清零）。
  - `degraded`：单次瞬时失败（5xx / timeout / transport）或 `429` 限流/免费额度暂满。
  - `inactive`（失活）：连续失败次数达到 `probe_inactive_threshold`（默认 2 次），或单次明确命中硬错误（`404 model_not_found`、`401/403` 鉴权失效、`402` 余额归零、`geo_blocked` 地域封锁）。
  - **边界纪律**：探活失活**仅在管理台打标识与发提醒，绝不自动删除模型**；只有明确设置了 `expires_at` 且过期的模型才由 Reaper 自动清理。
- **运行态存储（不污染 `config_version`）**：
  - 探活状态属于高频运行态数据，不写入 TOML 或 Kubernetes Secret。
  - 单节点保存在 `AppState` 内的 `RwLock<HashMap<(String, String), ModelLivenessRecord>>`；多节点 HA 环境下持久化到既有 PostgreSQL（新增轻表 `model_liveness_status`），并借 PostgreSQL advisory lock 保证每轮仅单副本执行巡检、所有副本共享最新状态。

### 4. Web 模型管理页可视化（`web/`）

- 在 `web/src/components/governance/ModelSubSection.vue`（及 `ModelSection.vue`）模型列表中：
  - 新增**存活状态徽章**：`healthy`（绿）、`degraded`（黄：限流/波动）、`inactive`（红：**失活**，醒目标识）、`unknown`（灰：待检测）。Tooltip 展示最近探活时间、来源（定时探活/真实流量/手动测试）、延迟及具体 `error_code` / `message`。
  - 新增**有效期展示与编辑**：模型编辑/新建表单增加可选“有效期（UTC/本地时间选择器或快捷 TTL：7天/14天/30天/永久）”输入项；列表行内展示到期日期/倒计时，已过期（宽限期内）标红提示并支持快速续期。
  - 列表顶部增加快捷筛选（如“全部 / 仅看失活 / 即将到期”），点击行内既有“测试”图标按钮后实时刷新该行徽章状态。

### 5. Skill 增强（`skills/ponyllm-add-model` 与 `skills/ponyllm-zen-free`）

- **放开模型级代理（解决地域封锁）**：
  - 修订两个 skill 的 I3 规则：继续禁止模型级 `base_url`，但明确允许在单模型地域封锁（403 `region not available` / `not available in your country`）时填写模型级 HTTP(S) `proxy`。
  - 写入前调用 `GET <GW>/api/admin/proxy/status` 动态获取 `proxy_url`（避免硬编码地址），并明确禁止 `socks5`/`socks5h`。
  - `skills/ponyllm-zen-free/scripts/zen_free.py` 的 `plan` / `apply` 新增 `--proxy [auto|direct|<url>]`：当 `probe --via auto` 经代理才成功（如直连 `geo_blocked` 后切代理 200）且 `--proxy auto` 时，自动查询 `/api/admin/proxy/status` 并写入 payload 的 `proxy` 字段。
- **增加有效期填写**：
  - `ponyllm-add-model` 的字段映射表与 `payload.json` 示例说明可选 `expires_at`（RFC 3339 UTC），明确全网搜索到的限时免费模型应填写截止日期，无明确截止日期的免费资源建议填写默认租期（如 14 天）。
  - `zen_free.py` 的 `plan` / `apply` 新增互斥参数 `--expires-at <RFC3339>` 与 `--ttl <duration>`（如 `7d`、`48h`，自动换算为 UTC RFC 3339 写入 payload）。

### 6. 分步骤实施计划（Phased Rollout）

建议按 5 个独立可验收的阶段推进，每阶段完成后独立跑通单测与门禁：

- **Phase 1：Skill 代理规范更新与契约对齐（最小先行，无后端阻塞）**
  - 更新 `skills/ponyllm-add-model/SKILL.md` 与 `skills/ponyllm-zen-free/SKILL.md` + `scripts/zen_free.py`，支持地域封锁时通过 `GET /api/admin/proxy/status` 填充模型级 `proxy`（放宽 I3 仅禁 `base_url`）。
  - 同步更新 `tests/acceptance/add_model_skill_test.py` 与 `tests/acceptance/zen_free_skill_test.py`。
  - 验收：现有网关无需改动即可用新 skill 接入地域封锁的免费模型并跑通验收测试。

- **Phase 2：配置层与 Admin API 支持 `expires_at` + 实时到期拦截**
  - 在 `crates/ponyllm-config/src/config.rs` 为 `ModelConfig` 增加 `expires_at` 及 `[model_lifecycle]` 配置段。
  - 在 `crates/ponyllm-server/src/routes/admin/types.rs` 与 `models.rs` 支持 `expires_at` 的校验、读写与 `AdminModelView` 返回。
  - 在数据面路由解析与 `crates/ponyllm-server/src/routes/models.rs`（`/v1/models`）加入 `expires_at <= now` 实时过滤。
  - 同步在 `ponyllm-add-model` 与 `zen_free.py` 中接入 `--expires-at` / `--ttl` 参数。
  - 验收：`cargo test -p ponyllm-config -p ponyllm-server` 全绿，验证过期模型立即停止路由与暴露。

- **Phase 3：后台过期自动清理协程（Reaper）**
  - 在 `crates/ponyllm-server/src/serve.rs` 挂载后台 Reaper 任务，按 `expiry_reap_interval_mins` 扫描超过宽限期（`expiry_grace_hours`）的模型。
  - 通过 `ConfigStore` CAS 重试执行物理删除、清理悬空 `fallbacks` 引用、写入 `admin_audit.rs` 审计日志；多副本下复用 PG advisory lock。
  - 验收：新增集成测试覆盖宽限期内保留、宽限期满删除、CAS 412 冲突重试、只读模式安全跳过。

- **Phase 4：全模型定时探活引擎与状态存储**
  - 从 `handle_admin_test_model` 抽离公共 `probe_single_model` 服务，记录真实业务 200 的最近活跃时间。
  - 实现后台错峰低并发巡检调度器（默认 6h 一轮，近期活跃免探）与状态机（`healthy` / `degraded` / `inactive` / `unknown`）。
  - 实现内存存储 + 可选 PostgreSQL 持久化（新增迁移 `migrations/0002_model_liveness_status.sql`），并在 `GET /api/admin/models` 与 `/api/admin/providers/{name}/models` 透出 `liveness` 字段；手动点击 `POST /api/admin/models/{name}/test` 同步更新状态缓存。
  - 验收：后端单测覆盖状态机跃迁（含 429 降级不判死、404 直接失活、真实流量免探）与手动测试回写。

- **Phase 5：Web 模型管理台 UI 升级与端到端联调**
  - 更新 `web/src/lib/adminApi.ts` 类型定义及 `ModelSubSection.vue` / `ModelSection.vue`：渲染失活/波动/正常徽章、错误 Tooltip、有效期展示与表单编辑、失活/到期筛选器。
  - 补齐 `ModelSubSection.test.ts` 前端单测，完成本地全链路 E2E 联调，并将本 ADR 迁移至 `implemented/`。

## Alternatives considered

1. **到期立刻物理删除（不设宽限期、不做读路径实时拦截）**
   - 落选理由：一旦后台清理任务延迟或重启，过期模型会在窗口期内继续接流量；同时若免费活动临时延期，硬删后所有模型映射参数（上下文、推理档位、协议）全部丢失，恢复成本高。采用“实时软拦截 + 宽限期后物理删除”兼顾了零延迟下线与可逆续期。
2. **仅由外部 Cron / Agent 脚本定期调用 Admin API 做探活与清理，不进网关内核**
   - 落选理由：外部脚本无法感知网关内存里的“近期真实流量成功”信号（会造成不必要的 token/额度消耗），也难以与 K8s 多副本锁、内存路由过滤和控制台状态展示紧耦合；把探活与清理内建在网关侧并复用现有 `handle_admin_test_model` 与 `ConfigStore` 更轻且无额外运维组件。
3. **探活失活后自动删除模型（将失活与到期合并为同一清理动作）**
   - 落选理由：上游服务存在区域网络抖动、临时维护、429 额度耗尽或短期封禁等可恢复故障；自动删除付费或常驻模型会引发严重生产事故。因此坚持“探活失活仅标识告警，过期 `expires_at` 才自动清理”的职责分离。
4. **将探活状态直接写回 TOML 配置文件或 Kubernetes Secret**
   - 落选理由：每日数次全量探活会高频改写配置、触发不必要的 `config_version` 递增、配置热重载及 GitOps 漂移告警。探活状态属于运行态而非声明式配置，应与配置存储隔离（内存 / PostgreSQL）。
5. **地域封锁时继续强制只配 Provider 级代理，不开放模型级代理**
   - 落选理由：同一 provider（如 `opencode-zen`）下往往只有个别模型存在地域封锁，强制全 provider 走代理会拖慢其余可直连模型的延迟并消耗代理带宽，且网关后端已支持模型级 `proxy` 与 egress 校验，更新 Skill 即可对齐最优实践。

## Verification

1. **Skill 代理与有效期**：`ponyllm-add-model` 与 `ponyllm-zen-free` 在遇到地域封锁时可从 `/api/admin/proxy/status` 获取并写入模型级 `proxy`，且支持 `--expires-at` / `--ttl`；`pytest tests/acceptance/add_model_skill_test.py tests/acceptance/zen_free_skill_test.py` 全绿。
2. **有效期拦截与自动清理**：配置 `expires_at` 到期后，`/v1/models` 与数据面路由在 1 秒内不再返回或调度该模型；宽限期内管理面仍可查看并续期；宽限期满后 Reaper 通过 CAS 物理删除并产生审计日志；未设 `expires_at` 的既有模型行为零变化。
3. **全模型定时探活**：调度器按可配置频率（默认 6 小时/次）错峰低并发执行全量巡检；4 小时内有真实 200 流量的模型跳过主动拨测；连续失败 ≥ 2 次或命中 404/401/402/geo_blocked 时状态转为 `inactive`，429 仅标记 `degraded` 且不触发删除。
4. **控制台展示**：Web 模型管理列表清晰展示各模型的存活状态徽章（失活醒目标识 + 错误原因 Tooltip）及有效期信息；手动点击测试按钮后状态即时更新；`cd web && npx vitest run`、`npm run typecheck`、`npm run lint` 与 `cargo test` 全绿。

## Consequences

- **已落地模块与文件**：
  - Phase 1（Skill 代理对齐）：`skills/ponyllm-add-model/SKILL.md`、`skills/ponyllm-zen-free/SKILL.md`、`skills/ponyllm-zen-free/scripts/zen_free.py` 及验收测试 `tests/acceptance/add_model_skill_test.py`、`tests/acceptance/zen_free_skill_test.py`。
  - Phase 2（配置与实时过期过滤）：`crates/ponyllm-config/src/config.rs`（`ModelConfig.{expires_at, lifecycle_note}`、`ModelLifecycleConfig`）、`crates/ponyllm-server/src/routes/admin/{types.rs, models.rs}`、`crates/ponyllm-server/src/routes/{models.rs, chat.rs, messages.rs, responses.rs}` 与 `crates/ponyllm-server/tests/model_expiry_tests.rs`。
  - Phase 3（后台过期清理 Reaper）：`crates/ponyllm-server/src/model_lifecycle.rs`、`crates/ponyllm-cli/src/main.rs` 与 `crates/ponyllm-server/tests/model_expiry_reaper_tests.rs`。
  - Phase 4（全模型定时探活与 PG 持久化）：`crates/ponyllm-server/src/model_liveness.rs`、`crates/ponyllm-server/src/pg_conn.rs`（TLS 配置缓存）、`crates/ponyllm-server/src/state.rs`、`migrations/0002_model_liveness_status.sql` 与 `crates/ponyllm-server/tests/model_liveness_tests.rs`。
  - Phase 5（Web 控制台可视化）：`web/src/types/admin.ts`、`web/src/components/governance/ModelSubSection.vue`、`web/src/components/governance/ModelSubSection.test.ts` 与同步后的 `web/openapi.json`。
- **边界保持**：探活失活（`inactive`）仅做告警标识、绝不自动删模型；仅显式设置 `expires_at` 且满宽限期的模型由 Reaper 自动清理并留存审计日志。

## Risks

- **上游免费额度被探活消耗**：若免费模型日额度极低（如每日 10 次），每 6 小时探活 1 次仍可能占用额度。缓解：启用“近期真实流量免探” + 支持按模型或全局调大 `probe_interval_hours`，且 Antigravity 类模型继续走零 token 消耗的配额探针。
- **野生免费代理的隐私与稳定性风险**：Agent 全网自动接入的免费节点可能记录 prompt 或篡改输出。缓解：Skill 规范默认将自动发现的野生免费模型归入低优先级 `tier: "L"`、不自动加入高敏核心模型 `fallbacks`，并记录来源备注供审计。
- **多副本并发清理/探活冲突**：K8s 多副本同时写 Secret 会触发 412 冲突，同时探活会放大上游请求量。缓解：复用既有 `ConfigStore` CAS 重试与 PostgreSQL advisory lock（`refresh_lock.rs` 模式），无 PG 时通过随机启动抖动降低并发碰撞。
- **时钟偏差导致误判过期**：Agent 机器与网关服务器时钟不一致时，短 TTL 可能提前过期。缓解：统一使用 UTC RFC 3339 时间戳，且保留默认 24 小时物理删除宽限期，降低短时偏差的破坏性。
