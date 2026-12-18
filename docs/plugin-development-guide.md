# PonyLLM 插件开发指引（Plugin Development Guide）

本指引面向希望为 `ponyllm` 实现模型提供商适配、订阅认证包装、配额探测、动态代理出口或自定义数据面转发的插件开发者，覆盖**进程内 Rust 内置插件**与**进程外 HTTP Sidecar 插件**的完整契约、安全护栏、注册与验证流程。

---

## 1. 架构概览与形态选型

`ponyllm` 采用**正交能力（Orthogonal Capabilities）+ 热点分级表单（Hotspot-Tiered Manifest）**插件架构，所有插件契约定义在 `crates/ponyllm-plugin-sdk`（当前宿主 API 版本：`PLUGIN_API_VERSION = "1.0"`）。

| 维度 | Built-in 内置插件（`builtin`） | External Sidecar 插件（`external_sidecar`） |
|---|---|---|
| **实现语言** | Rust（编译进 `crates/ponyllm-plugins`） | 任意语言（Node.js / Python / Go / Rust 等） |
| **通信方式** | 进程内 Trait 调用，零序列化开销 | 默认回环 HTTP（`127.0.0.1` / `::1` / `localhost`） |
| **典型场景** | 核心官方协议、低延迟高频热路径、内置错误分类 | 包装第三方闭源 SDK、社区订阅鉴权、动态代理池、独立演进 |
| **参考实现** | `crates/ponyllm-plugins/src/{standard_http,antigravity,zen_free}.rs` | `examples/plugins/node-sidecar-example/server.mjs` |

### 控制面 vs 数据面分离原则

- **控制面插件（推荐，`supports_data_plane: false`）**：仅负责鉴权头解析（`auth`）、配额窗口探测（`quota_probe`）、出口代理路由（`egress_proxy`）、模型发现（`model_catalog`）或错误分类（`error_classifier`），推理热路径仍由 `ponyllm` Rust 内核直连上游，性能零损耗。
- **数据面插件（`supports_data_plane: true` 且声明 `data_plane_invoke`）**：仅当上游为非标准协议或 CLI 桥接时启用，由插件接管 `/v1/invoke` 请求与 SSE 流式转发。

---

## 2. Manifest 与热点分级配置契约

每个插件必须提供自描述的 `PluginManifest`（对应 `crates/ponyllm-plugin-sdk/src/manifest.rs`）：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 | 全局唯一 slug，正则 `[a-z0-9][a-z0-9_-]{0,63}` |
| `display_name` | `string` | 是 | 控制台展示名称 |
| `version` | `string` | 是 | 插件语义化版本（如 `"0.1.0"`） |
| `api_version` | `string` | 是 | 目标宿主契约版本，当前为 `"1.0"`（主版本须一致且次版本 `<=` 宿主版本） |
| `kind` | `string` | 是 | `"builtin"` 或 `"external_sidecar"` |
| `description` | `string` | 否 | 插件用途简述 |
| `capabilities` | `string[]` | 否 | 能力枚举：`auth`、`quota_probe`、`egress_proxy`、`data_plane_invoke`、`model_catalog`、`error_classifier` |
| `default_protocol` | `string \| null` | 否 | 默认上游协议（如 `"chat"`、`"anthropic"`、`"antigravity"`） |
| `supports_data_plane` | `boolean` | 否 | 默认 `false`；接管数据面推理时置 `true` |
| `config_fields` | `PluginConfigField[]` | 否 | 有序配置字段定义，供 Web 控制台自动生成表单 |

### `config_fields` 热点分级规范（`tier`）

`PluginManifest::to_json_schema()` 会自动将 `config_fields` 转换为带 `x-order`、`x-tier`、`x-secret` 注解的标准 JSON Schema，前端无需硬编码即可按层级渐进披露：

- `hot`（L1）：必填或日常高频字段（如 API Key / 订阅 Token），直接展示在主卡片与创建向导中；
- `warm`（L2，默认）：常用调优项（如 Region、超时），收纳在侧滑详情抽屉；
- `cold`（L3）：专家级低频项（如自定义代理池地址），默认折叠在抽屉底部。

支持的 `field_type`：`string`、`integer`、`number`、`boolean`、`string_list`。所有凭据类字段必须标记 `"secret": true`。

---

## 3. 方案 A：实现 External Sidecar 插件（HTTP v1 线协议）

任何能监听 HTTP 的服务都可作为外部 Sidecar 插件接入。完整零依赖 Node.js 22 参考实现见 `examples/plugins/node-sidecar-example/server.mjs`。

### 3.1 鉴权头约定

若注册时配置了 `shared_secret`，宿主会在**每一次**调用时携带请求头：

```http
X-Ponyllm-Plugin-Secret: <shared_secret>
```

Sidecar 必须使用恒定时间比较（如 Node.js `crypto.timingSafeEqual`）校验该请求头，不匹配时返回 `401`。

### 3.2 端点契约

| 方法与路径 | 必填/可选 | 超时与体大小限制 | 说明 |
|---|---|---|---|
| `GET /v1/manifest` | **必填** | 超时 5s / 体 ≤ 256 KiB | 返回 `PluginManifest` JSON |
| `GET /v1/health` | **必填** | 超时 3s / 体 ≤ 256 KiB | 返回 `{ "status": "healthy" \| "degraded" \| "unhealthy", "checked_at": "<RFC3339>" }` |
| `POST /v1/auth/resolve` | 声明 `auth` 时实现 | 超时 10s / 体 ≤ 256 KiB | 请求含 `provider_id`、`account_id`、`force_refresh`、`secret_material`、`config`；返回 `{ "headers": [["Authorization", "Bearer ..."]], "account_hint": "..." }` |
| `POST /v1/models` | 声明 `model_catalog` 时实现 | 超时 10s / 体 ≤ 256 KiB | 请求 `{ "config": {...} }`；返回 `PluginModelEntry[]`（`id`、`display_name`、`protocol`、`context_window`） |
| `POST /v1/quota` | 声明 `quota_probe` 时实现 | 超时 10s / 体 ≤ 256 KiB | 返回 `QuotaSnapshot`（`account_id`、`eligible`、`probed_at`、`windows[]`，支持 `5h` / `daily` / `weekly` 滚动窗口与 `remaining_fraction`） |
| `POST /v1/egress/resolve` | 声明 `egress_proxy` 时实现 | 超时 10s / 体 ≤ 256 KiB | 返回 `{ "proxy_url": "http://..." \| null, "upstream_url_override": null, "extra_headers": [] }` |
| `POST /v1/invoke` | 声明 `data_plane_invoke` 且 `supports_data_plane: true` | 非流式总超时 120s（体 ≤ 16 MiB）；流式仅首字节 TTFB 超时 30s | 接收 `InvokeRequest` JSON，返回上游 HTTP 状态码、响应头及正文/SSE 流 |

### 3.3 本地快速试跑与注册

```bash
# 1. 启动示例 Sidecar（仅监听 127.0.0.1）
PORT=9101 PONYLLM_PLUGIN_SECRET="dev-plugin-secret" \
  node examples/plugins/node-sidecar-example/server.mjs

# 2. 通过 Admin API 注册插件（需 admin/super_admin JWT 或 Admin Scope Key）
curl -X POST http://127.0.0.1:8080/api/admin/plugins \
  -H "Authorization: Bearer <ADMIN_TOKEN>" \
  -H "Content-Type: application/json" \
  -d '{"endpoint":"http://127.0.0.1:9101","shared_secret":"dev-plugin-secret"}'

# 3. 列出插件 / 实时健康探活 / 启停 / 注销
curl -H "Authorization: Bearer <ADMIN_TOKEN>" http://127.0.0.1:8080/api/admin/plugins
curl -X POST -H "Authorization: Bearer <ADMIN_TOKEN>" http://127.0.0.1:8080/api/admin/plugins/example-subscription-sdk/health
curl -X PATCH -H "Authorization: Bearer <ADMIN_TOKEN>" -H "Content-Type: application/json" \
  -d '{"enabled":false}' http://127.0.0.1:8080/api/admin/plugins/example-subscription-sdk
curl -X DELETE -H "Authorization: Bearer <ADMIN_TOKEN>" http://127.0.0.1:8080/api/admin/plugins/example-subscription-sdk
```

---

## 4. 方案 B：实现 Built-in Rust 内置插件

当插件需要零开销进入网关内核时，在 `crates/ponyllm-plugins/src/` 新增模块并实现 `ponyllm-plugin-sdk` 提供的 4 个正交 Trait（按需实现，未实现的能力直接返回 `None`）：

1. **`ProviderPlugin`（必选入口）**：返回 `&PluginManifest`，并通过 `auth()`、`quota()`、`transport()` 暴露子能力；可选重写 `list_models()`、`health()`。
2. **`AuthProvider`**：实现 `resolve_credential(&self, req: &AuthResolveRequest) -> PluginResult<AuthCredential>`。
3. **`QuotaProbe`**：实现 `probe_quota(&self, account_id, credential, config) -> PluginResult<QuotaSnapshot>`，接入内核智能配额路由评分。
4. **`UpstreamTransport`**：按需重写 `resolve_egress()`、`classify_error()`（映射为标准 `PluginErrorClassification`，如 `RateLimit`、`QuotaExhausted`、`AuthInvalid`、`AccountValidationRequired`、`AccountEligibility`、`PolicyViolation`、`ForcePass`）或 `invoke()`。

### 注册步骤

1. 在 `crates/ponyllm-plugins/src/lib.rs` 导出新插件并在 `register_builtin_plugins(registry: &PluginRegistry)` 中调用 `registry.register(Arc::new(MyPlugin::new()))?;`。
2. 在 `crates/ponyllm-plugins/src/lib.rs` 的测试模块补充单元测试，验证 Manifest、权限/安全校验与错误分类。
3. 运行：
   ```bash
   cargo test -p ponyllm-plugin-sdk -p ponyllm-plugins
   ```

---

## 5. 宿主机安全护栏（插件开发者必读）

`crates/ponyllm-server/src/plugin_host.rs` 对所有外部 Sidecar 强制实施以下安全边界，违反会返回 `PluginError::SecurityRejected`：

1. **回环隔离（Loopback Confinement）**：
   - 默认只允许 `127.0.0.1`、`::1`、`localhost` 的端点；
   - 仅当宿主机显式设置 `PONYLLM_PLUGIN_ALLOW_REMOTE=1` 时允许远端端点，且**强制 `https://`**，每次请求前重做 DNS 解析级 SSRF 校验；
   - 端点 URL 禁止嵌入 `user:pass@`、query 或 fragment，长度上限 1024 字符。
2. **禁止 HTTP 重定向**：宿主客户端固定 `redirect::Policy::none()`，防止 302 重定向绕过 SSRF 策略。
3. **响应头白名单过滤**：`auth/resolve`、`egress/resolve` 与 `invoke` 返回的 HTTP 头若包含控制字符或以下禁用头，会被直接拒绝或剥离：
   `host`、`content-length`、`transfer-encoding`、`connection`、`keep-alive`、`upgrade`、`proxy-connection`、`proxy-authorization`、`te`、`trailer`、`set-cookie`。
4. **出口代理与目标 URL SSRF 校验**：`EgressRoute` 返回的 `proxy_url` 与 `upstream_url_override` 都会经过宿主机 SSRF 校验，禁止指向内网元数据地址或未授权私网段。
5. **凭据脱敏**：所有敏感配置项在 Manifest 中标记 `secret: true`，日志中不得打印原始 Token 或 `shared_secret`。

---

## 6. 插件自测与验收清单

提交新插件前请确认以下检查全部通过：

- [ ] `GET /v1/manifest` 返回合法 `id`、`api_version: "1.0"` 与分级 `config_fields`（凭据均标记 `secret: true`）。
- [ ] 配置 `shared_secret` 时，无头或错误 `X-Ponyllm-Plugin-Secret` 返回 `401`。
- [ ] 返回头不含 CRLF 注入或禁用头；代理/上游地址符合 SSRF 策略。
- [ ] 运行宿主集成测试确认契约无回归：
  ```bash
  cargo test -p ponyllm-plugin-sdk -p ponyllm-plugins
  cargo test -p ponyllm-server --test plugin_host_tests
  ```
