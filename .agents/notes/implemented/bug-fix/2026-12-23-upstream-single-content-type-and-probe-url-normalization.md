# Agent Note: 上游请求只发单个 Content-Type 头，拨测 URL 统一按协议规范化

Status: implemented

## Problem

生产环境调用 `deepseek/deepseek-flash` 时下游请求返回 HTTP 400，上游实际返回 HTTP 415
（`Expected request with Content-Type: application/json`）：

- `crates/ponyllm-core/src/executor/upstream/mod.rs` 的发送路径先用 `headers`（`build_headers`
  已 `insert(CONTENT_TYPE, "application/json")`）调用 `.headers(...)`，又追加一行
  `.header(CONTENT_TYPE, "application/json")`。reqwest 的 `.header()` 是追加语义，
  出站请求因此携带两条 `Content-Type`。Sense/WorkBuddy 等上游容忍重复头，DeepSeek 严格校验直接 415。
- 管理面拨测（`POST /api/admin/models/{name}/test` 与后台生命周期探针共用
  `routes/admin/models.rs::probe_single_model`）以及 key 拨测（`routes/admin/keys.rs`）
  直接使用 provider 的 `chat_url` / `responses_url` / `messages_url` 原值作为请求地址。
  现网 `deepseek.chat_url = "https://api.deepseek.com/v1"` 是版本根而不是完整端点，
  POST 到 `/v1` 返回 404；key 拨测对 `chat_url` 发 GET 同样打不到模型列表端点。

## Decision

- 出站发送路径在克隆 `headers` 后使用 `HeaderMap::insert(CONTENT_TYPE, "application/json")`
  强制覆盖为单值，并让首次请求与 HTTP/1.1 降级重试共用同一份 `request_headers`，不再追加重复头。
- `probe_single_model` 先按协议选择 endpoint 基址（provider 的 protocol 覆写或 `effective_base_url`），
  再统一经 `normalize_chat_completions_url` / `normalize_responses_url` / `normalize_messages_url`
  补齐完整路径。生命周期探针复用该函数，一并修复。
- key 拨测在 `chat_url` 存在时先规范化为 chat-completions 端点，再裁剪 `/chat/completions`
  并拼接 `/models`，使服务根、`/v1` 版本根与完整端点三种写法都能命中模型列表端点。
- 回归测试：`crates/ponyllm-core/src/executor/upstream/tests.rs` 断言 JSON 与流式两条发送路径
  都只携带一条 `Content-Type: application/json`；`crates/ponyllm-server/tests/admin_write_tests.rs`
  用服务根形态的 `chat_url` / `responses_url` / `messages_url` 覆盖模型拨测与 key 拨测。

## Alternatives considered

- **仅删除发送路径的 `.header(CONTENT_TYPE, ...)` 行**：最小改动，但若未来调用方传入的 header map
  未含 Content-Type，请求会退化为无 JSON 类型头；显式 `insert` 覆盖让发送层自带兜底。
- **在 `build_headers` 之后调用 `headers.remove(CONTENT_TYPE)` 再追加**：多一次移除操作且语义绕；
  直接 `insert` 到请求头 map 更直观。
- **拨测侧改用上游 `GET /models` 判断模型可用性**：需要上游支持且拿不到该模型的真实生成能力，
  与现有“1 token 真实补全”语义不一致，且改动面更大；保留补全探测，仅修 URL 规范化。
- **只修 `chat_url` 不修 `responses_url` / `messages_url`**：现网同 provider 已配置同形态的根地址，
  留着会让 Responses/Anthropic 协议拨测继续 404，故一次按协议补齐。

## Consequences

- DeepSeek 等严格校验重复头的上游可正常接收网关请求；管理面模型拨测、生命周期探针和 key 拨测
  在 provider 使用服务根或版本根覆写 URL 时都能打到真实端点。
- 未改动上游请求的认证头、请求体与协议选择逻辑；Gemini 原生协议的拨测格式问题不在本次范围内。
