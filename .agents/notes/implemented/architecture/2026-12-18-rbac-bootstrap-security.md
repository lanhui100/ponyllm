# Agent Note: RBAC 权限体系加固、初始管理员引导与四层安全测试

Status: implemented

## Problem

1. `deploy/ponyllm-deployment.yaml` 四个 Deployment 均以明文环境变量硬编码 `PONYLLM_JWT_SECRET`。
2. 管理员账户在热重载/多实例同步时易发生陈旧用户漂移（`sync_users` 缺失），且缺少幂等的初始管理员引导、强密码策略与首次登录强制改密闭环。
3. 用户角色仅支持 `admin` / `user`，缺少面向运维与审计的 `operator` / `auditor` / `super_admin` 细粒度 RBAC 权限模型、最后一名管理员防误删/降权保护、特权管理写面隔离，以及 `/api/user/admin/*` 的 G4 持久化审计与防伪造来源 IP。
4. 登录限流仅按 `(IP, "login")` 单维度计数，CI 缺少自动密钥泄漏扫描（`gitleaks`）。

## Decision

按阶段落地 Phase 0 / 1 / 2 / 4，并将用户存储从 `ponyllm-live-config` Secret 解耦到 PostgreSQL `auth` schema 作为后续演进（Phase 3）：

1. **Phase 0（止血与一致性）**：将四个 Deployment 的 `PONYLLM_JWT_SECRET` 迁移为 `secretKeyRef`（`ponyllm-jwt-secret` / `PONYLLM_JWT_SECRET`）；在 `UserQuotaTracker` 增加 `sync_users` 并在热重载时同步清理陈旧用户；`auth_middleware` 入口剥离调用方伪造的 `x-user-id` / `x-key-id` / `x-resolved-client-ip`；将 `ponyllm_jwt` Cookie Admin Bridge 严格限制为只读 `GET`/`HEAD`；移除密码修改路径中的 `.unwrap()`。
2. **Phase 1（引导与强制改密）**：新增幂等的 `bootstrap_initial_admin_if_needed`（仅当不存在任何 `admin`/`super_admin` 时创建，已存在时严格 no-op）；强密码策略 `12..=128` 字符且至少包含 3 类字符；后端在 `must_change_password = true` 时对受保护接口统一返回 `403 password_change_required`，仅放行 `GET /api/user/me`、`PUT /api/user/me/password` 与 `POST /api/user/logout`；前端 `ForcePasswordChangeModal.vue` 通过 `v-if / v-else` 隔离业务视图。
3. **Phase 2（统一 RBAC 与审计）**：扩展 `UserRole` 为 `user` / `auditor` / `operator` / `admin`（兼容别名） / `super_admin`，引入 `Permission` 矩阵并同步至 JWT `ACCEPTED_ROLES` 与前端 `session.permissions`；在 `/api/user/admin/*` 与历史 `/api/admin/users` 上实施 `last_admin_protected`（`409`）、降权/禁用自动递增 `token_version` 吊销旧 JWT、以及 `RoleManage` 门禁（禁止 `operator` 调用 `/api/admin/gateway-keys`、`/api/admin/keys`、`/api/admin/users` 写操作与 `/api/admin/auth/rotate`）；将 `/api/user/admin/*` 写操作接入 G4 持久化审计日志（使用认证身份与受信任代理解析后的 `ClientIp`，绝不记录密码或哈希）。
4. **Phase 4（四层安全验证）**：在 `AuthRateLimiter` 中增加 `(IP, username)` 双维度限流（check-before-hash）；在 `.github/workflows/ci.yml` 增加 `secret-scan`（`gitleaks`）作业；新增 `phase0_security_hardening_tests`、`phase1_bootstrap_password_tests`、`phase2_rbac_matrix_tests` 与 `phase4_security_matrix_tests` 覆盖 RBAC、IDOR、JWT 篡改、CSRF、限流与伪造头。

## Alternatives considered

1. **继续在 `deploy/ponyllm-deployment.yaml` 保留明文 JWT Secret 仅轮换值**：仍会进入 Git 历史与只读清单，无法通过 `gitleaks` 与最小权限要求，故否决。
2. **在 Phase 2 一次性将用户存储迁入 PostgreSQL**：变更面覆盖生产有状态数据迁移与集群回滚，风险高；先在既有配置存储上闭环 RBAC 与安全门禁，Phase 3 再独立按双写切换推进 PG `auth` schema。
3. **允许 `ponyllm_jwt` Cookie 执行所有 `/api/admin/**` 写操作**：扩大 CSRF 攻击面；保持写操作仅接受 Bearer JWT（或带双提交 CSRF 头的 `ponyllm_session`），Cookie Bridge 仅开放安全只读请求。

## Consequences

- 部署前运维需在目标命名空间创建 `ponyllm-jwt-secret`（键名 `PONYLLM_JWT_SECRET`）并使用**全新轮换**的随机密钥；旧硬编码值应视为已泄漏。
- 既有 `admin` / `user` 配置与测试保持向后兼容，`operator` / `auditor` / `super_admin` 可平滑启用。
- Phase 3 演进路径：在 `ponyllm-lockdb` 建立 `auth.users` / `auth.user_keys` / `auth.audit_log` 表，采用双写 + 读切换 + 离线回填，将人类账户彻底与 `ponyllm-live-config` Secret 解耦。
