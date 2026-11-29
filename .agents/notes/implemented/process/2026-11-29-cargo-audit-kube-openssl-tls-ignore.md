# Agent Note: cargo-audit 对 kube-client openssl-tls 公告加豁免（误报）并记录镜像 digest 漂移待办

Status: implemented

## Problem

main 上 `CI & Docker Build` 自 2026-11-29 起在 `Dependency audits (cargo + pnpm)` 失败，
连锁导致 `Build & Push GHCR Image` 与 `GitOps Deploy (prod)` 双双 `skipped`：

```console
$ gh run view 46237712660 --json jobs | jq -r '.jobs[] | "\(.name) | \(.conclusion)"'
Dependency audits (cargo + pnpm) | failure
Script & contract drift gates (offline) | success
Test on ubuntu-latest | success
Test on macos-latest | success
Test on windows-latest | success
Web console gates | success
Backlog ledger gate (v3: lint + doctor + verify-archive) | success
Build & Push GHCR Image | skipped
GitOps Deploy (prod) | skipped
```

`cargo audit` 输出唯一 **vulnerability**（其余 9 条为 unmaintained/unsound 警告，不阻断）：

```console
Crate:     kube-client
Version:   0.95.0
Title:     `openssl-tls` trusts OpenSSL's default CA store in addition to the configured cluster CA
Date:      2026-11-24
ID:        RUSTSEC-2026-0600
Severity:  6.8 (medium)
Solution:  Upgrade to >=4.2.1, <5.0.0 OR >=5.2.0 (patched)
```

同日对照（2026-11-24 的 main run `45456084676`）该 job 是 success —— 公告 2026-11-24 发布，
属**新增公告命中既有依赖**，与本轮 gemini 配置改动无因果关系（本轮只改 `.toml` 与 `.md`，
`Cargo.lock` 零变更）。

## Decision

1. **判定为误报并豁免，不改依赖**。公告的影响面是 `kube-client` 的 `openssl-tls` feature
   （OpenSSL 默认 CA store 与集群 CA 一并被信任）。本仓的实际 feature 集是
   `kube = { version = "0.95", default-features = false, features = ["client", "rustls-tls"] }`
   （`Cargo.toml:73`），`Cargo.lock` 中**没有** `openssl` / `openssl-sys` / `hyper-openssl`
   （仅 `openssl-probe`，那是 rustls 的 CA 探测依赖），即该 feature 与它引入的代码路径
   不参与编译。`cargo-audit` 按 crate 粒度比对 advisory，不做 feature 解析，因此无法自行区分。
2. **豁免写在 CI 命令里而不是 `.cargo/audit.toml`**：`run: cargo audit --ignore RUSTSEC-2026-0600`
   并附上判定依据与解除条件（`.github/workflows/ci.yml` 的 `Rust dependency audit` 步骤）。
   理由：单点、与步骤注释同屏，review 时一眼能看到「为什么豁免这一条」；另建配置文件会让
   豁免与理由分居两处，容易只看到 ignore 看不到依据。
3. **其余 unmaintained/unsound 警告维持不阻断**（既有语义），同时把注释里的警告清单
   更新为当前实际集合（chrono/fxhash/paste/rustls-pemfile/unsafe-libyaml/lru）。
4. **镜像 digest 漂移登记为待办**（backlog `Defect`）：集群 4 个 Deployment 实际运行
   `sha256:b2d4d0ea791e…`，而 main 的 `deploy/ponyllm-deployment.yaml` 钉的是
   `sha256:a242d3162fb2…`；两者不同说明集群侧在 2026-11-24 之后被改动过（`deployment.kubernetes.io/revision=180`，
   `lastUpdateTime=2026-11-24T18:42:36Z`），「清单即真相」在这一点上不成立。本轮只登记，不擅自改集群。

## Alternatives considered

- **升 `kube` 0.95 → 5.2.0 真修公告**：落选。跨大版本（0.95 是 0.x 末代，5.x 是新线），
  `kube::Client` / `Config` / `Api` 的构造与错误类型都要迁移，影响
  `crates/ponyllm-server/src/admin_store.rs` 整个 k8s 配置后端；为一条**本仓未编译**的
  feature 公告承担这种风险，收益为负。等真有其它理由升 kube 时一并做，届时删掉本 ignore。
- **改用 `.cargo/audit.toml` 的 `[advisories] ignore`**：落选，理由见 Decision 2（豁免与
  依据同屏优先）。副作用是 cargo-audit 的配置文件对所有调用方生效，包括本地临时跑
  `cargo audit` 的人——但那些人同样需要知道豁免存在，这点不构成优势。
- **直接放宽门禁（`cargo audit || true` 或 `--ignore` 通配）**：落选。那会把「一条已知误报」
  扩成「全部漏洞不阻断」，门禁语义被破坏；`--ignore <ID>` 是精确豁免，新公告仍会红。
- **跳过 CI 手动发布**（沿用 `scripts/serialized-rollout.sh` 手发）：落选。本轮无代码变更，
  手动发布不会带来任何镜像差异，只是把「main 红」这个事实留在原地，下次真发布时同样被挡。
- **把 digest 漂移一并「修好」（直接 set image 对齐清单）**：落选。集群上跑的
  `b2d4d0ea` 与清单里的 `a242d316` 谁是新版本尚未判定（清单提交 `69001cb` 的 digest 是
  `a242d316`，而运行态是更早的 `b2d4d0ea`）；在没有确认「该回滚还是该前滚」之前动集群，
  等于把一次观察变成一次未评审的发布。登记待办 + 走正常发布流程是唯一安全路径。

## Consequences

**生效证据（2026-11-29 本机 cargo-audit 0.23.0 复跑，公告库同上）：**

```console
$ cargo audit > /dev/null 2>&1; echo $?
1                                  # 无豁免：kube-client RUSTSEC-2026-0600 命中 → 非零
$ cargo audit --ignore RUSTSEC-2026-0600 > /dev/null 2>&1; echo $?
0                                  # 有豁免：0 vulnerability，9 allowed warnings
$ grep -E "^Crate:|^ID:" /tmp/audit0.log | head -3
Crate:     kube-client
ID:        RUSTSEC-2026-0600
```

- main 的 `Dependency audits` 恢复绿灯，`Build & Push` / `GitOps Deploy` 可以继续跑；
  下一次 main 合并会真正产出镜像并滚动到 4 个角色。
- 门禁仍是精确豁免：除 `RUSTSEC-2026-0600` 外的任何新 vulnerability 依然非零退出。
- 代价是**豁免靠 review 看守**：`cargo-audit` 不会提醒「你哪天打开了 openssl-tls」，
  因此解除条件必须写在显眼处（已写在 CI 注释与本记录）。
- 镜像 digest 漂移作为已知不一致存在，直到 backlog 那条待办被处理。

**发布链实际结局（2026-11-29，PR #11 合并后 run 46259012425）：**

| job | 结论 |
|---|---|
| Script & contract drift / Backlog ledger / Web console / Test ×3 | success |
| Dependency audits | **success**（本豁免生效） |
| Build & Push GHCR Image | success |
| GitOps Deploy (prod) | **failure**（前 11 步全 success，失败在 `Post-deploy smoke`） |

Deploy job 的 1–11 步（钉 digest → 串行滚动 4 角色 → C1 gate + C3 长流 prober → 镜像一致性门）
全部 success：4 个 Deployment 已滚到 `sha256:263f87ae67e9…`，并把同一 digest 钉回 main
（`0c20088`），`/health` = `{"status":"ok"}`。失败点与本次改动无关：

```console
[attempt 3/3] http_code=429 ... HTTP 402 from key-5105:
  {"message":"Insufficient Balance", "type":"insufficient_balance_error"}
SMOKE-TRANSIENT: http_code=429 ...
##[error]Process completed with exit code 1.
```

冒烟默认模型 `deepseek-v4-flash`（`scripts/post-deploy-smoke.sh:16`）只在
`gateway.auto_models`（聚合/兜底视图）里，不在任何 provider 的 `models` 中；且 deepseek
key `key-5105` 账户欠费 402。两因叠加使该步必红。已登记 `backlog:B1795955233625`
（含复现命令与两种修法），本记录不擅自改冒烟目标模型。

## Reintroduction conditions

删除 `--ignore RUSTSEC-2026-0600`（即恢复该公告阻断发布）的条件，满足任一即触发：

1. `Cargo.toml` 里 `kube` 的 feature 集出现 `openssl-tls`（或改用 `kube` 默认 features）；
2. `cargo tree -i openssl-sys` 或 `cargo tree -i hyper-openssl` 能列出依赖树（说明 OpenSSL
   后端被真正链接进来）；
3. `kube` 升到 `>=4.2.1, <5.0.0` 或 `>=5.2.0`（公告给出的 patched 区间）——升级本身即解除条件；
4. `RUSTSEC-2026-0600` 被撤回或被标注为误报撤销。

看守方式（机器到不了，**靠 review**）：改动 `Cargo.toml` 的 kube 行、或任何 `Cargo.lock`
中 `openssl*` 包的出现，都应在同一个 PR 里检查本 ignore 是否仍需保留。

## Removed surface

本轮不删代码面。检索收据（确认除 CI 那一行外没有第二处豁免点，2026-11-29 实测）：

```console
$ grep -rn "RUSTSEC-2026-0600" --include="*.yml" --include="*.yaml" --include="*.toml" --include="*.sh" .
./.github/workflows/ci.yml:166:        # 豁免：RUSTSEC-2026-0600（kube-client 0.95.0，medium 6.8，2026-11-24 发布）
./.github/workflows/ci.yml:175:        run: cargo audit --ignore RUSTSEC-2026-0600
$ grep -rn "RUSTSEC-2026-0600" --include="*.md" . | grep -v "^./.agents/notes" | grep -v "^./.dev-team"
(无输出)
```
