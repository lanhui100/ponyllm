# Agent Note: 拆分 `upstream.rs` 与 `routes/admin.rs` 巨型热点模块

Status: implemented

## Problem

`crates/ponyllm-core/src/executor/upstream.rs`（5,294 行，近 200 次提交改动 20 次）与 `crates/ponyllm-server/src/routes/admin.rs`（7,547 行，近 200 次提交改动 12 次）长期是全仓最高频合并冲突热点，多 Agent 并行修改极易冲突且难以局部验证。本决策承接 `.agents/notes/proposed/architecture/2026-12-17-decompose-gateway-god-modules.md` 的首批落地拆分。

## Decision

按业务子域将上述两个巨型单文件拆分为目录级子模块，同时在各模块 `mod.rs` 通过 `pub use` 保持全部既有公共符号与 HTTP/OpenAPI 契约零变化：

1. `crates/ponyllm-core/src/executor/upstream/`：拆分为 `mod.rs`（2,757 行）、`classify.rs`（553 行）、`client.rs`（315 行）、`session_zen.rs`（252 行）、`tests.rs`（1,472 行）。
2. `crates/ponyllm-server/src/routes/admin/`：拆分为 `mod.rs`（865 行）、`types.rs`（791 行）、`quota.rs`（439 行）、`providers.rs`（824 行）、`models.rs`（1,290 行）、`keys.rs`（1,137 行）、`routing_and_users.rs`（955 行）、`oauth_and_upstream.rs`（1,356 行）、`tests.rs`（200 行），9 个文件全部低于 1,500 行。

## Alternatives considered

1. **维持巨型单文件仅靠 review 控制边界**：无法降低并行冲突率与单文件上下文负载，故否决。
2. **拆分为新的独立 Cargo crate**：Rust 目录级子模块已足够隔离，拆 crate 会增加依赖图与 `Cargo.toml` 维护成本，故否决。
3. **一次性把 `upstream.rs`、`admin.rs`、`streaming.rs`、`state.rs` 在同一提交全部重写**：变更半径过大、回归风险高；改为分批按热点拆分，`streaming.rs` 与 `state.rs` 保留在 `proposed/architecture/2026-12-17-decompose-gateway-god-modules.md` 后续推进。

## Consequences

- `routes/admin.rs` 从巨型文件基线（> 1,500 行）彻底移除，所有 93 个 `pub` 导出与 38 个 `#[utoipa::path]` 端点经 `admin_contract_tests` 与 `admin_write_tests` 验证零回归。
- `upstream.rs` 拆出错误分类、HTTP 客户端工厂、Zen/Session 解析与测试四块，剩余核心编排（`upstream/mod.rs` 2,757 行）的进一步细拆与 `streaming.rs`/`state.rs` 拆分继续由 `proposed/architecture/2026-12-17-decompose-gateway-god-modules.md` 跟踪。
