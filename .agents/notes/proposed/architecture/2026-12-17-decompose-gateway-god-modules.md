# Agent Note: 拆分剩余网关巨型热点模块（`streaming.rs`、`state.rs` 与 `upstream/mod.rs` 后续细拆）

Status: proposed

## Problem

首批热点拆分（`upstream.rs` 与 `routes/admin.rs`）已落地并独立入册至 `.agents/notes/implemented/architecture/2026-12-17-decompose-upstream-and-admin-modules.md`。但代码库中仍存在以下超大单文件热点：

- `crates/ponyllm-server/src/streaming.rs`：4,769 行，含 33 处 `unwrap()`。
- `crates/ponyllm-server/src/state.rs`：3,647 行，近 200 次提交改动 8 次。
- `crates/ponyllm-core/src/executor/upstream/mod.rs`：2,757 行（首拆后仍含主执行循环与流式派发）。

## Proposal

按业务子域分批完成剩余巨型文件拆分（每次只拆 1 个文件，保持外部公共导出与协议契约零变化）：

1. `crates/ponyllm-server/src/streaming.rs` → `streaming/`（按 chat、responses、anthropic、gemini、heartbeat 拆分）。
2. `crates/ponyllm-server/src/state.rs` → `state/`（按装配、热重载、子系统生命周期拆分）。
3. `crates/ponyllm-core/src/executor/upstream/mod.rs` → 进一步拆出非流式派发与流式派发子模块，使主入口降至 500 行以下。

## Alternatives considered

1. **维持现状仅靠 review 控制边界**：无法降低多 Agent 合并冲突率与上下文加载负担，故否决。
2. **一次性重写整个 `ponyllm-server` 架构**：变更半径过大、回滚成本高，违反 Locality of Change，故否决。
3. **拆分为独立新 Cargo crate**：Rust 目录级子模块已能实现边界隔离，无需增加额外 crate 编译图开销，故否决。

## Acceptance criteria

- 拆分批次各自通过 `cargo test --workspace` 且对外 HTTP/SSE 协议与 `web/openapi.json` 零变化。
- 拆分后各新子模块均低于 1,500 行，且 `node scripts/check-arch-ratchet.mjs` 持续通过。

## Risks

- 大范围移动代码可能与在途功能分支产生一次性 rebase 冲突；需逐文件分批推进降低窗口。
- 私有 helper 提升为 `pub(crate)` 时需控制最小可见性，避免扩大内部耦合面。
