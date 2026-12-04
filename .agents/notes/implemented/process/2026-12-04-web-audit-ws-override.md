# Agent Note: web 依赖高危公告收敛（ws override + dompurify 升级）恢复 main 发布链

Status: implemented

## Problem

main 上 `CI & Docker Build` 自 2026-12-04 起在 `Dependency audits (cargo + pnpm)` 失败，连锁导致
`Build & Push GHCR Image` 与 `GitOps Deploy (prod)` 双双 `skipped`，生产部署无法通过 CI 落地：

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

门禁命令是 `pnpm audit --dir web --audit-level high`，只有 high 阻断。同一处**先后**命中两条 high
公告（公告库随 runner 每次安装刷新，所以是「修掉一条、下一条浮上来」）：

1. run `47237585757`（commit `f9daa23`，PR #12 合并后）：

   ```console
   high | ws: Memory exhaustion DoS via unbounded automatic pong responses
   Package ws; Vulnerable >=8.0.0 <8.23.0; Patched >=8.23.0; Paths: .>happy-dom>ws
   GHSA-37g9-w4hg-h9qr
   ```

   `web/pnpm-lock.yaml` 锁定 `ws@8.21.3`，唯一来源是 devDependency `happy-dom@21.0.4`；
   `happy-dom` 自身已是 npm 最新版，升它无解。

2. run `47242241350`（commit `a2d1a8c`，即上面那条 ws 修复合入后）：

   ```console
   high | DOMPurify SAFE_FOR_TEMPLATES bypass: nested <form> makes a template
        | expression reassemble when sanitized output is reparsed
   Package dompurify; Vulnerable <3.5.0; Patched >=3.5.0; Paths: .>dompurify
   GHSA-hrxw-jjj6-2g2j
   ```

   `web/package.json` 声明的区间是 `^3.4.17`，lock 钉在 `dompurify@3.4.17`；最新可用的修复版是
   `3.5.1`。这条不是 devDependency——`web/src/utils/markdown.ts:20` 用 `DOMPurify.sanitize(text)`
   消毒不可信 Markdown，属于**生产代码路径**。

## Decision

1. `web/package.json` 的 `pnpm.overrides` 增加 `"ws": "^8.23.1"`（与既有 `brace-expansion` /
   `source-map-js` / `@vue/server-renderer` 三条 override 同址同风格），lock 收敛为 `ws@8.23.1`。
2. `web/package.json` 的 `dompurify` 依赖区间由 `^3.4.17` 抬到 `^3.5.1`（`pnpm add dompurify@^3.5.1`），
   lock 由 `3.4.17` → `3.5.1`。
3. **不豁免、不降级门禁**：`pnpm audit --audit-level high` 语义保持不变，两条都按官方修复版本收敛，
   不引入 `|| true` 或忽略清单。
4. 生效证据（本机 2026-12-04，pnpm 10.27.0，官方审计端点）：

   ```console
   $ pnpm audit --audit-level high --registry https://registry.npmjs.org
   4 vulnerabilities found
   Severity: 4 moderate        # high 清零，退出码 0
   ```

   同轮 `pnpm lint` 0 warning / `pnpm typecheck` 通过 / `pnpm test` 38 文件 257 用例全绿 /
   `pnpm build` 成功（含 `gen-sri` 注入）。

## Alternatives considered

- **只修 ws 不修 dompurify**：落选。ws 修好后 dompurify 立即浮出为唯一 high，门禁仍红；一次 push
  只收敛一条等于把同一条发布链反复打断（实证：`a2d1a8c` 正是这么红的）。
- **升 `happy-dom` 到含 ws≥8.23.0 的版本**：落选。`happy-dom@21.0.4` 已是 npm 最新版，对 `ws` 的
  依赖区间仍是 `^8.x`，换版本改不了 transitive 解析结果。
- **只升 lock 里的 `ws`（`pnpm update ws`）**：落选。`ws` 不是直接依赖，不经 overrides 无法钉住
  transitive 版本；下次重装 lock 会漂回 `8.21.3`，门禁再红一次。
- **dompurify 只升到 3.5.0**：落选。3.5.0 是公告给出的最低修复版，但 3.5.1 已发布且同 major，取最新
  可用版本可同时覆盖后续补丁；`^3.5.1` 仍允许 minor 内前进。
- **在 CI 里忽略这两条 GHSA / 跳 pnpm audit**：落选。pnpm audit 没有精确 ignore 机制，唯一等价物是
  放宽整体门禁；两条都有官方修复版本、成本接近零，其中 dompurify 还在生产渲染路径上。
  （对照 2026-11-29 的 cargo-audit 豁免：那条是**不参与编译**的 feature 代码路径，性质不同。）
- **绕过 CI 手工走 runbook §3（本地构建 → ACR push → `set image`）**：落选。CI 的 `deploy` job 承担
  digest pin 回写 + 4 角色串行滚动 + parity 硬门禁 + 冒烟，手工路径等于把同一批门禁在无人看守处
  重做一遍；且 main 会继续停在「门禁红」，下次发布同样被挡。

## Consequences

- `web/pnpm-lock.yaml`：`ws` `8.21.3` → `8.23.1`，`dompurify` `3.4.17` → `3.5.1`。
- `dompurify` 在 `web/src/utils/markdown.ts` 的调用签名未变（`DOMPurify.sanitize` 同签名），
  `markdown.test.ts` 的消毒断言全绿即为行为证据。
- 待变更合入 main，`Dependency audits (cargo + pnpm)` 恢复绿后 `build-and-push-image` →
  `GitOps Deploy (prod)` 才能继续；生产 tag 仍按 runbook §2 的 `<semver>[-<suffix>]` + digest 引用落地。
- 解除条件：`happy-dom` 后续版本若自行把 `ws` 抬到 `>=8.23.0`，可删掉该条 override（删前先跑
  `pnpm install --lockfile-only` + audit 验证 lock 不回落到 8.21.x）。dompurify 的区间随常规依赖升级前进，
  无需额外解除动作。
- 遗留风险：公告库仍在漂移，下一轮安装若命中新的 high，本链会再次被挡——这是门禁的预期行为，
  处置方式同上（收敛到官方修复版），不是本记录要消除的问题。

## 发布结局（2026-12-04 实测）

`8f84bca` 的 main run `47244975658`：

- `Dependency audits (cargo + pnpm)` → **success**（两条 high 清零，`4 vulnerabilities / 4 moderate`）。
- `Build & Push GHCR Image` → **success**（ACR digest `sha256:acac02165e46…`）。
- `GitOps Deploy (prod)` → **failure**，但**失败点已不是门禁，而是冒烟**：digest pin 回写
  （`dca0754`，4 行全钉）、IngressRoute apply、4 角色串行滚动（dev→preprod→proserver→tencent 逐条
  `PASS`）、镜像 parity（4 Deployment + 7 Pod 100% 一致）全部通过；`scripts/post-deploy-smoke.sh`
  第 3 步对默认模型 `deepseek-v4-flash` 连续 3 次 429（内层 `HTTP 402 Insufficient Balance from
  key-5105`）判红。
- 该冒烟失败是**既有缺陷**，已登记为 backlog `B1795955233625`（`post-deploy-smoke` 默认模型
  `deepseek-v4-flash` 不在任何 provider 的 `models` 中 + deepseek 账户欠费），本轮不重复修复。
- 集群实况（发布后本机复核）：4 个 Deployment 全部 `@sha256:acac0216…`、7 个 Pod Running、
  逐角色 `rollout status` 全部 successfully rolled out；`https://tokens.ponyjob.top/health` 200。
- 操作员补跑（本机，具集群权限）：
  - `PONYLLM_ADMIN_TOKEN=<admin> bash scripts/phase3-verify.sh --pod-ips` → `PASS`（含 [6/7]
    并发双写 `A=412 B=200`、还原至 `config_version=554`）；
  - `PONYLLM_API_KEY=<admin> PONYLLM_MODEL=auto bash scripts/post-deploy-smoke.sh` → `PASS`
    （`/health` 200 + SPA 资产 `index-B7kWF527.js` 与本地构建一致 + `auto` 补全 200）。
- 结论：**生产已发布到目标 digest，验收通过**；CI 上那条红只反映冒烟脚本的默认模型选型问题。

