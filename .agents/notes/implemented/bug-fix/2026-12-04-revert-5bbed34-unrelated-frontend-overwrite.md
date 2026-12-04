# Agent Note: 回滚 5bbed34 —— 与仓库无关的前端骨架覆盖导致 main 门禁全红

Status: implemented

## Problem

`5bbed34`（`refactor: project modernization and configuration cleanup`）绕过 PR 直接推进 `main`，
把 `web/` 整体替换成另一套前端骨架，同时删掉生产代码依赖的公开契约。main 上的 `CI & Docker Build`
（run `47320191444`）随即变红，`Build & Push GHCR Image` 与 `GitOps Deploy (prod)` 被 skip，
生产镜像未推送——线上仍是上一个已钉 digest（`sha256:5640a6e`），未被污染，但发布链被堵死。

可复跑的失败收据（对比父提交 `2b9a457`，同命令同环境）：

| 命令 | `5bbed34` | `2b9a457` |
|---|---|---|
| `pnpm --dir web typecheck`（`vue-tsc --noEmit`） | 160 个 `error TS` | 0 |
| `pnpm --dir web install --frozen-lockfile` | `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`（`overrides` 不匹配） | exit 0 |
| `pnpm --dir web build`（`vite build`） | `Missing export "default" from "./router"` | exit 0 |

根因不是「改坏了一处可修」，而是内容与仓库无关：

- 削掉生产契约：`web/src/types/admin.ts` 473 → 178 行、`web/src/stores/session.ts` 237 → 112 行；
  `adminApi.ts` / `alova.ts` / `router.ts` 依赖的 `CreateKeyPayload`、`UpdateKeyPayload`、`ProxyStatusView`、
  `IssueGatewayKeyPayload`、`sessionMode`、`loginWithJwt`、`negotiateSessionMode`、`clearToken`、
  `markUnauthorizedHandled`、`logoutIfGatewayUpgraded` 全部消失（`grep -c` 均为 0），
  连带删除 VULN-05「凭据永不落 storage」的纪律注释。
- 新增孤岛：1316 行 in-memory mock `server.ts`、`metadata.json`、`MAGPIE_*` 前缀的 `.env.example`、
  `ConnectView.vue`、`router/index.ts`（只导命名、与 `main.ts` 的默认导入冲突）——
  `grep -rn "server.ts"` 在构建链（`deploy/Dockerfile`、workflows、scripts）内零引用。
- 配置漂移：`web/package.json` 的 `pnpm.overrides` 被删并上移到新造的根 `package.json`，
  `web/pnpm-lock.yaml` 未同步 → CI 首个 `frozen-lockfile` 步即 fail-closed。

## Decision

以 `git revert 5bbed34` 单提交回滚，走 PR → 合并 → main CI 自动 GitOps 部署。不保留该提交的任何片段。

回滚后本地四道门全绿（同环境复跑）：`frozen-lockfile` exit 0、`typecheck` 0 错、`lint` 0 warning / 0 error、
`vitest run` 38 文件 257 测试全过。

## Alternatives considered

- **原地修复**：重建 `web/package.json` 的 `pnpm.overrides` + 补回 160 处被删契约。落选：等于在别人的
  骨架里重建本仓库的 API 层，工作量远超回滚，且要逐文件判断哪些孤岛该留——判据来自猜测而非代码。
- **只回滚 `web/` 与 `package.json`、保留 `server.ts`/`metadata.json`**：落选：仓库构建链零引用这些文件，
  留下即囤死代码，违反常载命约第 3 条「删除代码前先搜消费者；拒绝『以后可能用得上』式怀旧」。
- **只回滚 `web/src/types/admin.ts` 与 `stores/session.ts`**：落选：lockfile 不匹配与 `router` 导入冲突
  是独立失败点，三者叠加，局部修补仍红。

## Consequences

- `main` 恢复绿，发布链解锁；下次 main push 会重新构建并钉新 digest。
- 该提交的「现代化」意图（若真有）不随之恢复：需要时从 `5bbed34` 取料重做成 PR，届时逐文件过门禁。
- 暴露的流程缺口：`5bbed34` 未走 PR、未经 `web` 四道门即进 main。CI 的 `Web console gates` 是合并后
  才跑的，直推 main 等于把门禁变成事后告警——这是流程问题，靠 review 兜，不在本次代码变更范围。
