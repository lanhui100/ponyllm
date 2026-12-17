# Agent Note: 收敛管理面用户写路径、配置默认值与 PG TLS 连接器

Status: implemented

## Problem

服务端曾存在多处违背 Single Source of Truth 与 Canonical Implementation 的平行实现：

1. **管理面用户 CRUD 双写**：`crates/ponyllm-server/src/routes/admin.rs` 与 `crates/ponyllm-server/src/routes/user.rs` 各自直接操作 `state.user_tracker`、`state.token_tracker` 与 `state.config` 完成用户增删改、级联删 key 与用量清零。
2. **PG TLS 连接构造 3 处重复**：`crates/ponyllm-server/src/cluster_telemetry.rs` 与 `crates/ponyllm-server/src/refresh_lock.rs`（2 处）各自读取 `PONYLLM_LOCK_DATABASE_URL`/`PONYLLM_LOCK_SSLMODE` 并手写 `postgres_rustls::MakeTlsConnector`。
3. **配置默认值重复定义**：`default_context_window`、`default_max_output`、`default_modalities`、`default_request_body_limit`、`default_upstream_timeout_secs` 同时存在于 `crates/ponyllm-config/src/config.rs` 与 `crates/ponyllm-server/src/config.rs`，且 `crates/ponyllm-cli/src/config.rs` 为 9 行无意义转发层。

## Decision

1. 新增 `crates/ponyllm-server/src/user_admin.rs`，统一承载 `mirror_user_upsert`、`cascade_delete_user_from_config`、`mirror_user_delete`、`reset_user_usage`；`routes/admin.rs` 与 `routes/user.rs` 仅保留各自的鉴权与 HTTP 响应映射。
2. 新增 `crates/ponyllm-server/src/pg_conn.rs`，统一封装 `lock_db_env`、`load_lock_roots`、`build_lock_tls_connector`、`connect_lock_db`；`cluster_telemetry.rs` 与 `refresh_lock.rs` 共同复用（`refresh_lock::load_lock_roots` 保留 re-export）。
3. 将 5 个 `default_*` 函数收敛为 `ponyllm-config` 唯一定义，`crates/ponyllm-server/src/config.rs` 改为 `pub use ponyllm_config::...`；删除 `crates/ponyllm-cli/src/config.rs` 浅转发层并更新 CLI 与测试直接引用 `ponyllm_config`。

## Alternatives considered

1. **维持两套实现仅靠注释提醒同步**：零短期成本，但权限与安全规则演进时必然再次分叉，故否决。
2. **直接合并 `/api/admin/**` 与 `/api/user/admin/**` 路由端点**：会破坏既有的冻结 HTTP/OpenAPI 契约与鉴权家族隔离，故否决。
3. **引入 ORM 替代 `tokio-postgres` 手写连接**：与仓内无 ORM 及离线依赖约束冲突，故否决。

## Consequences

- `MakeTlsConnector` 在 `crates/ponyllm-server/src/` 仅保留 1 处实现（`pg_conn.rs`），`ponyllm_cli::config` 零残留引用。
- `/api/admin/**` 与 `/api/user/**` 对外契约与测试（`ponyllm-server --lib` 152 passed、`admin_write_tests` 17 passed、`ponyllm-config` passed）全部通过无回归。
- 环境变量 `AppEnv` 集中化留待后续独立批次推进。
