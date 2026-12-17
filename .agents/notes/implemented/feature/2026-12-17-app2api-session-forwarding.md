# Agent Note: gemini-app2api 上游转发/派生会话身份 x-session-id

Status: implemented

## Problem

`gemini-app2api` 上游（provider `gemini-app2api`，`crates/ponyllm-server/src/routes/` 的 chat/messages/responses/images/systemone 链路）用请求头 `x-session-id` 做两件事：账号池会话亲和（同一会话固定同一 Google 账号）与续写缓存分区（`ContinuationCache`）。ponyllm 网关此前只对 `opencode_zen` 上游注入会话头（`crates/ponyllm-core/src/executor/upstream.rs` 的 `build_headers`），其它上游一律不传。

线上 200 条 app2api 请求记录证实了后果：`sessionSource` 几乎全部回落为 `generated`（无会话头），app2api 账号池于是按请求轮询账号；长会话中**换账号后 57/57 全部变全量重放**（续写游标绑定在账号上），叠加 55.6% 的失败重试重放，额度消耗远高于预期。同时 `resolve_upstream_session` 在无下游头时会生成随机 `ses_…`，该随机值不能直接转发——它会让缓存分区每轮变化、永远命不中。下游客户端（ponycli）也不发送任何会话头，所以网关必须能从请求体派生稳定标识。

## Decision

1. `crates/ponyllm-core/src/executor/upstream.rs` 新增：
   - `is_gemini_app2api_target(provider_name, target_url) -> bool`：provider 名或 URL 小写后包含 `app2api` 即命中。
   - `resolve_app2api_downstream_session(&HeaderMap) -> Option<String>`：按既有 `SESSION_HEADER_PRIORITY` 顺序，取第一个满足 app2api `^[A-Za-z0-9_-]{1,128}$` 的显式值。
   - `derive_app2api_session_id(&Value) -> Option<String>`：取 `messages` 中第一条 `role=="user"` 的 content（字符串直取；数组拼 `text`/`input_text` 项），trim 后为空返回 `None`；否则 `pl-` + SHA-256(utf8)[..32]（用已有 `ring` 依赖，不新增依赖）。
   - `UpstreamExecutor::with_gemini_app2api(bool)`；`build_headers` 在 zen 块之后、仅当 `gemini_app2api && !opencode_zen` 时插入 `x-session-id`：优先显式下游头值，否则派生值；都没有则不插。**不转发** `self.session_id`（可能是随机生成值）。
2. `crates/ponyllm-server/src/routes/{chat,messages,responses,images,systemone}.rs` 在每个已调用 `.with_opencode_zen(is_opencode_zen_target(..))` 的链上紧邻加 `.with_gemini_app2api(is_gemini_app2api_target(..))`，其余上游行为保持字节不变。
3. 验收测试独立落盘 `crates/ponyllm-core/tests/app2api_session_forward_tests.rs`（loopback axum mock 抓 HeaderMap，覆盖真值表、派生稳定性、显式优先、非法值回落、关闭时不插头）。

## Alternatives considered

- **只透传下游会话头、不派生**：落选。实测下游客户端（ponycli）根本不发 `x-session-id` 一类头，只透传等于没有改动，账号轮询与续写失效照旧。
- **直接转发 `resolve_upstream_session` 的结果（含随机生成的 `ses_…`）**：落选。随机值随每次请求变化，app2api 的缓存分区键会每轮不同，反而把本已零散的命中打没，也拿不到账号亲和。
- **对全部非 zen 上游都注入 `x-session-id`**：落选。会改动 OpenAI/Anthropic 等第三方上游的线上 wire 头（既有注释明确要求“其它上游保持历史头不变”），爆炸半径过大；改为按 provider 名/URL 含 `app2api` 精确设门。
- **直接改 app2api 侧（owner 派生、maxEntriesPerOwner 可配）**：不在本仓写域，且上游正在处理（issue #46）；本仓能做的是先把会话身份正确送过去。

## Consequences

- 机械可查：`cargo test -p ponyllm-core --test app2api_session_forward_tests` Exit 0；`cargo check -p ponyllm-core -p ponyllm-server` Exit 0。
- 网关冷启动/无下游头时也能对 app2api 稳定派生同一会话 id（首条 user 消息稳定 → 同一会话同 id），app2api 账号亲和生效、续写缓存不再被账号轮询打断。
- 派生 id 以首条 user 消息为锚：若客户端做上下文压缩把首条 user 消息改掉，会话 id 会变——此时前缀本身也已变化，缓存本就该重来。
- 仍受 app2api 侧 `maxEntriesPerOwner=8`（单 key）上限约束；该问题已在 #46 提出，本仓不重复处理。
