# Agent Note: pnpm audit 高危 ws 公告 → 用 pnpm overrides 收敛到 8.23.1 恢复 main 发布链

Status: implemented

## Problem

main 上 `CI & Docker Build`（run `47237585757`，commit `f9daa23`，PR #12 web UI/UX 升级合并后）在
`Dependency audits (cargo + pnpm)` 失败，连锁导致 `Build & Push GHCR Image` 与 `GitOps Deploy (prod)`
双双 `skipped`，生产部署无法通过 CI 落地：

```console
Dependency audits (cargo + pnpm) | failure
Script & contract drift gates (offline) | success
Web console gates | success
Backlog ledger gate (v3: lint + doctor + verify-archive) | success
Test on ubuntu-latest | success
Test on macos-latest | success
Test on windows-latest | success
Build & Push GHCR Image | skipped
GitOps Deploy (prod) | skipped
```

失败步骤只有一条 high（`--audit-level high` 才阻断，其余 5 条 moderate 不阻断）：

```console
high | ws: Memory exhaustion DoS via unbounded automatic pong responses
Package ws; Vulnerable >=8.0.0 <8.23.0; Patched >=8.23.0
Paths: .>happy-dom>ws
GHSA-37g9-w4hg-h9qr
```

`web/pnpm-lock.yaml` 锁定 `ws@8.21.3`，唯一来源是 devDependency `happy-dom@21.0.4`
（`happy-dom.dependencies.ws`）；`happy-dom` 自身已是 npm 上的最新版 `21.0.4`，升它无解。

## Decision

1. 在 `web/package.json` 的 `pnpm.overrides` 里加 `"ws": "^8.23.1"`（与既有 `brace-expansion` /
   `source-map-js` / `@vue/server-renderer` 三条 override 同址同风格），lockfile 收敛为 `ws@8.23.1`。
   这是唯一改动点：`package.json` 的 overrides 块 + `pnpm-lock.yaml`。
2. **不豁免、不降级门禁**：`pnpm audit --audit-level high` 语义保持不变。ws 是纯 test-time 依赖
   （happy-dom 只在 vitest 里当 DOM 环境），但「devDependency 就可以不管」不成立——override 到
   已修复版本的成本是 0，豁免的成本是一条永久口子。
3. 生效证据（本机 2026-12-04，pnpm 10.27.0，`registry.npmjs.org` 审计端点）：
   `pnpm audit --audit-level high --registry https://registry.npmjs.org` → `5 vulnerabilities found /
   Severity: 5 moderate`，退出码 0（high 清零）；`pnpm lint` 0 warning、`pnpm typecheck` 通过、
   `pnpm test` 38 文件 / 257 用例全绿、`pnpm build` 成功。

## Alternatives considered

- **升 `happy-dom` 到含 ws≥8.23.0 的版本**：落选。`happy-dom@21.0.4` 已是当前 npm 最新版，其对
  `ws` 的依赖区间仍是 `^8.x`，registry 解析到锁定时点最早的 `8.21.3`；换版本改不了 transitive 解析。
- **只升 lock 里的 `ws`（`pnpm update ws`）**：落选。`ws` 不是直接依赖，不经 overrides 无法钉住
  transitive 版本；下一个人重装 lock 会漂回 `8.21.3`，门禁会再红一次。
- **在 CI 里加 `--ignore GHSA-37g9-w4hg-h9qr` / 跳 pnpm audit**：落选。pnpm audit 无精确 ignore 机制，
  唯一等价物是放宽整体门禁；而这条公告有官方修复版本、成本接近零，「devDependency 不发货」不足以
  支撑豁免（对照 2026-11-29 的 cargo-audit 豁免：那条是本仓 feature 集里**不参与编译**的代码路径，
  本条的 ws 真的会被 vitest 加载）。
- **绕过 CI 手工走 runbook §3（本地构建 → ACR push → `set image`）**：落选。CI 的 `deploy` job 承担
  digest pin 回写 + 4 角色串行滚动 + parity 硬门禁 + 冒烟，手工路径等于把同一批门禁在无人看守处
  重做一遍；且 main 会继续停在「门禁红」状态，下次发布同样被挡。

## Consequences

- `web/pnpm-lock.yaml` 的 `ws` 由 `8.21.3` → `8.23.1`，`happy-dom` 的测试行为不变（同 major，257 用例
  全绿即为证据）。
- 待本变更合入 main，`Dependency audits (cargo + pnpm)` 恢复绿，`build-and-push-image` → `GitOps Deploy
  (prod)` 才能继续；生产 tag 仍按 runbook §2 的 `<semver>[-<suffix>]` + digest 引用落地。
- 解除条件：`happy-dom` 后续版本若自行把 `ws` 依赖抬到 `>=8.23.0`，可删掉这条 override（删前先跑
  一次 `pnpm install --lockfile-only` + audit 验证 lock 不再回落到 8.21.x）。
