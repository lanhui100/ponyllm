# GitOps 发布流水线手册（生产发布操作手册，单一真相源）

> 描述当前生产发布链路（2026-09-29 实测校准）。本手册是发布链路事实的唯一权威；
> 其他文件若与本手册冲突，以本手册为准并修正该文件。发布链路任何变更（registry /
> 命名 / tag 规范 / 构建方式 / 凭据存放）必须同步更新本手册。
>
> **仓库边界（2026-10-01）**：本手册只覆盖 **ponyllm 自身交付物**——网关镜像构建与
> 发版、`ponyllm` 命名空间下的 Deployment/Service/IngressRoute 发布。集群级运维
> （节点维保、K3s 生命周期、多主切换、灾难恢复、监控）见外部平台仓
> `cluster-infra/docs/runbooks/`（索引见 [docs/AGENTS.md](AGENTS.md) §1.5），本手册不复述。

## 1. 发布链路全图

```
源码 commit
  │
  ├─ 本地多阶段构建（deploy/Dockerfile）：
  │    builder = rust:1.91-bookworm（glibc 2.36 内 cargo build --release --bin ponyllm）
  │    runtime = debian:bookworm-slim（定 pin digest；与 builder glibc 版本匹配）
  │    web = COPY web/dist → /opt/ponyllm/web/dist（先 pnpm --dir web build）
  │    注：本仓库没有 web 自动构建流水线；web build 是发布操作员本地手工步骤。
  │
  ├─ docker push 阿里云 ACR：
  │    crpi-3cfwwtc3um8h6d3q.cn-hangzhou.personal.cr.aliyuncs.com/job-copilot/api-v2:<tag>
  │    tag 命名规范：<semver>[-<suffix>]（例：v0.2.45-ha1；后缀可选，见 §2）
  │
  └─ 生产 Deployment（deploy/ponyllm-deployment.yaml）纯 digest 引用
       （image: …api-v2@sha256:…）—— tag 仅是载体，运行版本以 digest 为准。
       Keel（deploy/keel-autodeploy.yaml，keelhq/keel:0.20.0）poll 模式
       （keel.sh/trigger: poll, pollSchedule: @every 10m, policy: minor）监听
       digest 变化 → RollingUpdate(maxSurge:1 / maxUnavailable:0) 滚动。
       注：Keel 只在 digest 变化时触发滚动（watch/diff 判定），不是每次 poll 都
       重建；滚动本身仍受 Deployment 策略与 maxUnavailable=0 约束，运维侧
       rollout status 为准（T18 4 副本跨节点滚动零中断已实证）。
```

**GHCR 与 ACR 是同一 Dockerfile 的两次独立构建**（arch S3-1）：GitHub Actions 的
`build-and-push-image`（`.github/workflows/ci.yml`）构建后推往 **GHCR**
（`ghcr.io/<repo>:latest|sha-<short>`），产物 digest 与本地 ACR 构建**不同**；
生产只认 `crpi-…/job-copilot/api-v2@sha256:…`，两者不可互换、不可混用。

关联文件（只引用不复述）：构建定义 `deploy/Dockerfile`、Deployment 形态
`deploy/ponyllm-deployment.yaml`、Keel 部署 `deploy/keel-autodeploy.yaml`、
回滚预案 `deploy/ponyllm-phase2-rollback.md`。

## 2. 镜像坐标归属

| 项 | 值 | 备注 |
|---|---|---|
| registry | `crpi-3cfwwtc3um8h6d3q.cn-hangzhou.personal.cr.aliyuncs.com` | 阿里云 ACR 个人版 |
| namespace | `job-copilot` | |
| repo | `api-v2` | |
| 完整坐标 | `crpi-…/job-copilot/api-v2` | 部署用 `@sha256:` digest 引用 |
| 现网运行 digest | 取号：`kubectl -n ponyllm get deploy ponyllm-gateway -o jsonpath='{.spec.template.spec.containers[0].image}'` | 本手册不写死易变 digest（单一真值源在集群） |
| 历史回滚 digest | 见 `deploy/ponyllm-phase2-rollback.md` R2 | 本手册不重复 |

**凭据存放与获取**（未落任何明文；本手册只写位置与方式，需 `jq`）：
- 集群拉取：Secret `ponyllm/aliyun-registry`（`imagePullSecrets`），由 Deployment
  `imagePullSecrets` 引用，运行期自动生效。
- 本地推送（docker login）：
  ```bash
  kubectl -n ponyllm get secret aliyun-registry -o jsonpath='{.data.\.dockerconfigjson}' | base64 -d > /tmp/acr.json && chmod 600 /tmp/acr.json
  docker login crpi-3cfwwtc3um8h6d3q.cn-hangzhou.personal.cr.aliyuncs.com \
    -u "$(jq -r '.auths | to_entries[0].value.username' /tmp/acr.json)" \
    --password-stdin <<< "$(jq -r '.auths | to_entries[0].value.password' /tmp/acr.json)"
  rm -f /tmp/acr.json   # 用完即删
  ```
  **受控终端约束**：上述命令输出/临时文件含明文凭据，只在操作者本机受控终端执行，
  禁止落入日志、消息、仓库或任何共享/备份路径；`/tmp/acr.json` 用完即删。

## 3. 发布检查表（机械可查，逐条非零退出）

发布前先在仓库根目录跑 `bash scripts/release-gate.sh --tag <tag> --digest <digest>
--rollback-digest <现网digest>`（§6 门禁）；随后按序人工执行（`<镜像>=<完整坐标>:<tag>`）：

| # | 检查 | 命令（非零退出即失败） |
|---|---|---|
| 0 | **前置 Secret 就绪（阻塞级，PR #20）**：`ponyllm/ponyllm-jwt-secret` 含非空 `PONYLLM_JWT_SECRET` | `kubectl -n ponyllm get secret ponyllm-jwt-secret -o jsonpath='{.data.PONYLLM_JWT_SECRET}' \| grep -q .`（缺失会导致 4 个 Deployment 全部 `CreateContainerConfigError`，创建与轮换见 §9） |
| 1 | 构建产物 glibc 与 bookworm-slim（2.36）兼容，无 GLIBC_x.y 缺失 | `! docker run --rm --entrypoint ldd <镜像> /usr/local/bin/ponyllm 2>&1 \| grep -qE 'GLIBC_[0-9]+\.[0-9]+[^ ]* not found'`（ERE 版本通用化；真实 ldd 输出形如 `version 'GLIBC_2.39' not found`，字面模式会假绿——T24 已实测对照） |
| 2 | 取新镜像 digest | `docker inspect --format '{{index .RepoDigests 0}}' <镜像>`（输出应等于 `$IMAGE@$TARGET_DIGEST`） |
| 3 | 新镜像宿主侧冒烟（/health；一次性配置，不挂真实 Secret） | 单条原子命令（任何结果必清理）：`CID=$(docker run --rm -d --name pg-smoke --entrypoint sh -p 127.0.0.1:18080:8080 <镜像> -c 'ponyllm init --non-interactive --output /tmp/ponyllm.toml && exec ponyllm serve --bind 0.0.0.0:8080 --config /tmp/ponyllm.toml'); sleep 3; curl -sf http://127.0.0.1:18080/health; RC=$?; docker rm -f pg-smoke >/dev/null; exit $RC`（curl 失败 exit 7 同样走清理行）。已实测：`{"status":"ok"}`（T22/T24） |
| 4 | 部署清单 digest 与目标一致后 `set image` | `kubectl -n ponyllm set image deploy ponyllm-gateway ponyllm=<完整坐标>@<digest>` |
| 5 | 滚动完成 | `kubectl -n ponyllm rollout status deploy ponyllm-gateway --timeout=300s` |
| 6 | **运行镜像 == 目标 digest 复核**（sec S3-3，与清单对照） | `kubectl -n ponyllm get deploy ponyllm-gateway -o jsonpath='{.spec.template.spec.containers[0].image}'`（输出须含 `@<digest>`） |
| 7 | verify 全量门禁 | `PONYLLM_ADMIN_TOKEN=<网关admin token> bash scripts/phase3-verify.sh --pod-ips`（[6/7] 写测试端点 = `PUT /api/admin/auto-models` 原值回写；B019 起不再使用已移除的 `/api/admin/strategy`） |
| 8 | kill-drill（单 Pod 摘除零中断） | `PONYLLM_ADMIN_TOKEN=<…> bash scripts/phase3-verify.sh --pod-ips --kill-drill` |
| 9 | 观察基线记录（各 Pod 计数器起点 + 时间） | **靠 review**：记录到 24h 观察日志（verify 头部方法学：计数器随 Pod 重建归零，基线在 rollout/演练后重记录） |
| 10 | 回滚 digest 预填（release-gate 已校验） | 回滚命令见 `deploy/ponyllm-phase2-rollback.md` R0'/R0/R1 |

依赖：`docker`、`jq`、`kubectl`、`curl`。

## 4. web 入口归属

- 外部静态入口：Traefik `deploy/ponyllm-ingress-routes.yaml` 的
  `ponyllm-https` IngressRoute 将 `tokens.ponyjob.top` 的
  `Path(/|/app|/app/|/assets|/assets/|/connect|/dashboard|/recorder|/governance|/favicon.*)`
  路由到 `ponyllm-pod-service:8080`（同一 Deployment 的 Pod）。
- Pod 内控制台：同一镜像内 `/opt/ponyllm/web/dist`（build 时 COPY），经 `serve`
  的 `/app/*` 挂载。静态入口与 Pod 内控制台服务**同一份构建产物、同一个镜像**。
- favicon：`deploy/ponyllm-favicon.yaml` ConfigMap 以 subPath 挂载覆盖
  `/opt/ponyllm/web/dist/favicon.{svg,ico}`；ConfigMap 变更不随镜像热生效，
  需滚动重启（subPath 语义）。

## 5. 发布偏差与禁用声明

- 历史文档
  `.agents/notes/implemented/process/2026-09-28-zero-downtime-rolling-update-and-pull-based-cd.md`
  描述的"GHCR + build-and-push-image 自动推镜像 + sha-<GITHUB_SHA> 标签治理"与实测
  链路（**本地构建 → ACR 手动 push → `<semver>[-<suffix>]` 标签 → digest 引用 →
  Keel poll 滚动**）不一致，以本手册为准。
- **GHCR 镜像（含 `latest` 与 `sha-…` 标签）在全部环境禁用**（sec S3-1）：GHCR 构建
  产物不参与任何环境的部署与回滚；生产/预演/测试一律使用 `crpi-…/job-copilot/api-v2@sha256:…`。

## 6. 发布门禁层级（sec S3-3）

```
CI script-gates（每次 push/PR，离线：`scripts/check-verify-contract-drift.sh`——脚本 bash -n +
  引用的 /api 路径 vs web/openapi.json + Deployment 名 vs deploy/ponyllm-deployment.yaml）
  → release-gate.sh（§6 机械门禁：tag/digest 格式+本地+远端存在性+清单一致+verify bash -n+回滚预填）
    → runbook §3 人工检查表（1-10，逐条非零退出命令）
      → CI deploy job 自动执行：serialized-rollout + parity + post-deploy-smoke +
        phase3-verify --pod-ips --skip-write-test（[6/7] 写测试由操作员补跑）
        → 操作员本地：phase3-verify.sh（完整，含 [6/7] 并发写 412）
          → kill-drill → 观察基线 → 24h 观察
```
未通过 script-gates / release-gate **禁止** push/上线；§3 或 CI 门禁任一条失败即中止并按 R0'/R0/R1 回滚。
CI 端凭据为 `secrets.PONYLLM_API_KEY`；若其仅为 inference 作用域，CI 会显式 `::warning::` 降级为
kube-only 收敛门禁（不静默放行），并要求用 admin token 补跑 `scripts/phase3-verify.sh`。
CI runner 在集群外，故以 `--base-url https://tokens.ponyjob.top --skip-write-test` 运行；ClusterIP/
Pod IP 探测与 [6/7] Secret 写测试只在集群内由操作员执行（scoped ci-deployer 无 secrets 读写权限，
脚本对这类 RBAC 缺口显式降级并打印 WARN，不静默跳过）。

## 7. digest pin 回写与 main 串行（2026-11-24）

`ci.yml` 的 `Commit digest pin back to main` 是**单点声明**，不带历史语义：

- 只有「本 run 的 `GITHUB_SHA` 仍是 `origin/main` tip」的那次 run 负责钉自己的 digest；
  已被后来者超越的 run 把清单 `git checkout origin/main --` 交还最新版后 `exit 0`（**非失败**）；
- 钉的动作是「以最新清单为基线重跑同一条 sed（只认 `sha256:` 占位）+ commit + push」，
  push 遇并发非快进时丢弃本次提交重试（≤3 轮），**不使用 `git rebase`**——
  pin 改的是同一批 4 行 image，rebase 重放旧 digest 必然 content conflict（2026-11-24 实证：PR#4/#5 连续合并，两次部署均红）；
- workflow 顶层 `concurrency` 串行化 main 部署（`cancel-in-progress` 仅对 PR 生效），
  避免两次 run 交叉向集群滚动；main 上的运行**不可被取消**，否则会留下已 apply 未验收的集群。

判据机械影子：`tests/pre-flight/check-ci-digest-pin-semantics.sh`（+ `.spec.sh` 负样本 P1/N1–N7），
随 CI `test` job 执行——把 pin 改回 rebase、去掉让位判定或去掉 concurrency 即红。
决策记录：`.agents/notes/implemented/process/2026-11-24-digest-pin-supersede-semantics.md`。

## 8. 节点不可用时的发布与验收口径（2026-12-18）

发布链三道门禁（串行滚动、镜像一致性、发布后验收 `phase3-verify`）对「某节点掉线」**口径必须一致**：

| 情形 | 三道门禁的行为 |
|---|---|
| 节点 Ready 且可调度 | 该 role 参与全部硬断言 |
| 节点缺失 / NotReady / cordoned / 带 `NoSchedule`/`NoExecute` 污点 | 打 `WARN` 跳过该 role 的断言，**不计入 PASS**；PASS 行明示被跳过的 role |
| 节点读取被 RBAC 拒绝 | **硬失败**（「读不到」≠「可跳过」，否则会以空集误判 PASS） |
| 全部 role 都不可用 / 可用节点上 Pod 数为 0 | **硬失败**（空集不得判 PASS） |

口径要点：**这是按实时节点状态的动态豁免，不是白名单。** 节点恢复 Ready 的下一刻，该 role 立即
重新纳入全部硬断言；若它的 Deployment 仍是掉线期间的旧镜像，`[1/7]` 生产三角色 parity 会立刻判红——
期望行为，强制下一次发布补齐版本滞后，不静默放行版本撕裂。

机械影子：`tests/pre-flight/test_deploy_failclosed_rbac.sh`（RBAC 403 / 空集）、
`tests/pre-flight/test_phase3_node_availability.sh`（RBAC 硬失败 / 空集硬失败 / 掉线跳过 / 恢复即收紧），
均随 CI `script-gates` job 执行。
决策记录：`.agents/notes/implemented/process/2026-12-18-phase3-verify-node-availability-parity.md`。

### 8.1 掉线节点恢复后的放流量顺序（靠 review，无机械门禁）

节点失联期间它的副本会长期 `Pending`，一旦节点 Ready 这些副本会**立刻启动并接流量**，跑的是掉线前
的旧版本。因此恢复时必须按顺序：

1. 先确认该 role 的 Deployment 已 apply 到与其它角色**同一 digest**（`kubectl -n ponyllm get deploy
   ponyllm-gateway-<role> -o jsonpath='{.spec.template.spec.containers[0].image}'`）；
2. 再让节点 Ready / 放流量；
3. 随后重跑 `bash scripts/phase3-verify.sh --pod-ips`（此时该 role 已被重新纳入全部硬断言，
   本次 PASS 才覆盖全拓扑）。

## 9. 认证密钥、初始管理员与 RBAC 发布指引（2026-12-18，PR #20）

自 PR #20（`62c6f5f`）起，`deploy/ponyllm-deployment.yaml` 中的 4 个 Deployment（`dev` / `preprod` / `proserver` / `tencent`）均已移除明文 `PONYLLM_JWT_SECRET`，改为经 `secretKeyRef` 引用独立 Secret `ponyllm/ponyllm-jwt-secret`。

### 9.1 前置必做：创建并轮换 `ponyllm-jwt-secret`

在首次 apply 新清单或滚动发布前，必须在 `ponyllm` 命名空间创建 Secret `ponyllm-jwt-secret`（键名 `PONYLLM_JWT_SECRET`，**严禁复用历史硬编码值**）：

```bash
NEW_SECRET=$(openssl rand -base64 48 | tr -d '\n')
kubectl -n ponyllm create secret generic ponyllm-jwt-secret \
  --from-literal=PONYLLM_JWT_SECRET="$NEW_SECRET" \
  --dry-run=client -o yaml | kubectl apply -f -
```

- **缺失后果**：若 Secret 或键名不存在，滚动发布的新 Pod 会直接卡在 `CreateContainerConfigError`（受 `maxUnavailable: 0` 保护旧副本不会下线，但 rollout 会超时失败）。
- **轮换影响面**：更换 `PONYLLM_JWT_SECRET` 后，所有现有 Web 用户 JWT 立即失效，用户需重新登录；机器 API Key（`ponyllm_...`）推理流量不受影响。
- **受控终端约束**：上述命令仅在操作员受控终端执行，严禁将明文密钥写入 Git、工单或日志；CI 已接入 `secret-scan`（`gitleaks` + `.gitleaks.toml`，仅放行测试夹具）并在 `build-and-push-image` 前硬阻断明文密钥提交。

### 9.2 初始管理员引导与首次登录强制改密

- **存量集群升级（已有 `admin` 或 `super_admin`）**：启动时的 `bootstrap_initial_admin_if_needed` 为**严格 no-op**，绝不重置或覆盖现有管理员账号与密码。
- **全新空库部署（无任何管理员）**：网关会在持久化配置存储中幂等创建唯一初始管理员并置 `must_change_password = true`：
  - 若注入了 `PONYLLM_BOOTSTRAP_ADMIN_PASSWORD`：强制校验强密码策略（`12..=128` 字符且至少包含大小写字母/数字/符号中的 3 类），**弱口令 fail-closed 拒绝引导**；
  - 若未注入该环境变量：自动生成 CSPRNG 随机强密码并在首次启动日志中打印一次（运维取出后即失效）。
- **首次登录门禁**：`must_change_password = true` 时，后端对除 `GET /api/user/me`、`PUT /api/user/me/password`、`POST /api/user/logout` 之外的所有受保护接口返回 `403 password_change_required`；Web 控制台弹出不可关闭的强制改密弹窗并隔离业务视图，改密成功后原子递增 `token_version` 并签发新 JWT。

### 9.3 多角色 RBAC 与上线后核验

- **角色矩阵**：`super_admin` / `admin`（兼容别名）具备全量治理与 `role_manage` 权限；`operator` 具备常规管理读写（**禁止**访问 `/api/user/admin/*` 写、`/api/admin/users` 写、`/api/admin/gateway-keys` 写、`/api/admin/keys` 写与 `/api/admin/auth/rotate`）；`auditor` 仅具备只读与遥测查看；`user` 仅自助管理自身 Token。
- **防误锁与审计**：`/api/user/admin/users` 与 `/api/admin/users` 均禁止删除/禁用/降权最后一名已启用的管理员（返回 `409 last_admin_protected`）；用户降权或禁用自动递增 `token_version` 立即吊销旧 JWT；`/api/user/admin/*` 写操作落盘 G4 审计日志（使用认证身份与受信任代理解析后的真实客户端 IP，不记录明文密码或哈希）。
- **上线后抽检**：
  1. 确认 4 个 Deployment 均无 `CreateContainerConfigError`，`rollout status` 全部成功；
  2. 使用管理员账号重新登录 Web 控制台，确认 `/api/user/me` 返回 `permissions` 数组且功能正常；
  3. 对 `/api/admin/overview` 与 `/api/user/admin/users` 做一次无凭据/低权限 401/403 回归核验。
