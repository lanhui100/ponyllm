# Agent Note: 验收门禁的节点不可用口径与上游两道门禁对齐

Status: implemented

## Problem

2026-12-18 生产发布（run 50193037697，commit 1988087）的 GitOps deploy job 里，前 12 步全绿——
串行滚动、镜像一致性门禁、冒烟全部通过——只有最后一道 `Post-deploy full verification
(phase3-verify)` 判红：

```
== [1/7] deployment 形态（多角色架构：dev 1 + preprod/proserver/tencent 各 2） ==
FAIL prod gw deployments (preprod/proserver/tencent) diverge in pod template
```

红的原因不是本次发布有问题，而是 `jobcopilot-preprod` 节点自 2026-12-14 起失联（etcd 死成员已于
12-16 摘除，见外部平台仓 `cluster-infra` 的 `.agents/notes/implemented/bug-fix/2026-12-16-etcd-member-retire-and-etcd-blindspot.md`）。
该节点失联后：

- `ponyllm-gateway-preprod` 的 Deployment 永远停在掉线前的旧 digest，本轮发布拿不到它；
- 它的 2 个副本永远 `Pending`（nodeSelector 钉死在这台不可达节点上）。

而发布链上游两道门禁**早已**对「节点不可用」有明确口径——`scripts/serialized-rollout.sh` 与
`tests/pre-flight/check-cluster-image-parity.sh` 都用 `is_node_schedulable_and_ready()`：
节点缺失/NotReady/cordoned/带阻塞污点 → 打 WARN 跳过该 role；节点读取被 RBAC 拒绝 → 硬失败；
全部 role 被跳过 → 硬失败（防空集假绿，见 `2026-10-14-gitops-fail-closed-deploy-gate.md`）。

只有 `scripts/phase3-verify.sh` 没有这层口径，于是它对三角色做无差别硬断言，两条断言必然红：

1. `[1/7]` 生产三角色 Pod 模板 parity——preprod 的旧 digest 让它与另两个必然不同构；
2. `[2/7]` 「所有网关 Pod 必须 Running」——preprod 的 2 个 Pending 副本必然命中。

结果是最后一道门只会重复「某节点掉线」这一上游已经如实记录过的已知事实，却失去了它本来该有的
判别力：**本次发布是否正确**。红得没有信息量，久了就变成「红着也发」的噪声门禁——这比没有门禁更糟。

## Decision

把「节点不可用」口径下沉为 `phase3-verify.sh` 的一等概念，逐条对齐上游两道门禁：

1. 新增探针 `p3_node_usable()`，返回码语义与上游完全一致：
   `0` = Ready 且可调度（参与全部硬断言）；`1` = 缺失/NotReady/cordoned/带 `NoSchedule|NoExecute`
   污点（WARN 跳过该 role）；`2` = 读取被 RBAC 拒绝（调用方硬失败）。
2. 在 `[1/7]` 之前一次性解析全部 role 的可用性，存进 `P3_ROLE_STATE`/`P3_SKIPPED_ROLES`；
   不可用 role 从下列断言中排除：`[1/7]` 三角色 parity、`[2/7]` rollout 收敛与 Pod 全 Running
   与 role→node 落点、`[3/7]` 逐 Pod 探针与 `--pod-ips`、`[4/7]` 逐副本采集、`[5/7]` 副本计数、
   `[7/7]` kill-drill 的目标与 ready 基线。
3. 防假绿三条硬约束：RBAC 读不到节点 → 硬失败；全部 role 都不可用 → 硬失败；
   可用节点上 Pod 数为 0 → 硬失败。parity 可比对象不足 2 个时降级 WARN 而非 PASS。
4. 跳过项必须显式可见：`SKIPPED_STEPS` 累积（不再被 `[6/7]` 覆盖），PASS 行打印
   `phase3-verify PASS (with SKIPPED: 节点不可用 role=preprod [6/7] ...)`，绝不静默放行。
5. 顺带修掉 `[7/7]` 里写死的 `readyReplicas == 4`：改成「演练前后可用部署的 ready 之和相等」，
   副本数随多角色拓扑变化时不再假红。
6. 新增机械影子 `tests/pre-flight/test_phase3_node_availability.sh`（四个确定性场景，伪造
   kubectl+curl，无需集群），挂进 CI `script-gates` job。

关键性质：**豁免是按实时节点状态的动态判断，不是白名单。** 节点恢复 Ready 的下一刻，
`p3_node_usable` 就返回 0，该 role 立刻重新纳入全部硬断言。届时若它的 Deployment 仍是掉线期间的
旧镜像，`[1/7]` parity 会立刻判红——这正是期望行为：强制下一次发布把版本滞后补齐，不静默放行
版本撕裂。测试场景 D 就是这个性质的反向锁。

配套的操作顺序（写进 `docs/gitops-pipeline-runbook.md` §8）：preprod 恢复后必须
**先 apply 当前清单把它拉到与其它角色同一 digest，再放流量**——否则那 2 个从 12-14 挂到现在的
Pending 副本会在节点 Ready 的瞬间启动并接流量，跑的是旧版本。

## Alternatives considered

1. **保持现状，等 preprod 修好后重跑 CI**：门禁口径不自洽的缺陷会一直留在代码里；下一次任何节点
   掉线都会重演同样的无信息量红灯，且掩盖真实发布问题的风险随次数上升。否决——这是把「已知缺陷」
   转成「运维记得忽略的那条红线」。
2. **把 preprod 从发布链路摘除（副本归零 + 清单删该 Deployment）**：能立刻消红，但代价是丢掉
   一个生产角色和它的节点归位断言；节点只是暂时失联而非退役，摘除需要后续再恢复，两次非平凡变更
   换一次消红。否决——与上游两道门禁「保留 role、只跳过断言」的既有选择不一致。
3. **给 `phase3-verify.sh` 加一个 `--skip-role preprod` 显式参数，由 CI 传**：把「当前哪个节点掉线」
   的知识固化进 CI 配置，节点恢复后没人记得删参数，就变成永久白名单——正是本决策要避免的形态。
   否决。
4. **在 `phase3-verify.sh` 里直接 source 上游的 `is_node_schedulable_and_ready()`**：三份脚本的
   函数名/返回码/日志前缀都不同（上游返回码 2 的文案、`NAMESPACE`/`DRY_RUN` 依赖），硬抽公共库需要
   同时改三处已被门禁测试锁定的脚本。本次只做口径对齐、各自实现，保持改动半径最小；等第三处口径
   再次漂移时再抽库（届时有三个真实调用点，抽象才有依据）。
5. **把 `[1/7]` parity 改成「忽略 image 字段再比对」**：会让 parity 失去对「同批发布是否钉了同一
   digest」的检查能力——那恰恰是它最该守的东西。否决。

## Consequences

- 掉线节点不再让最后一道验收门整片失效：其余 role 仍全量硬断言，跳过项在 PASS 行明示。
- 节点恢复的那一刻门禁自动收紧，版本撕裂必红；恢复顺序（先 apply 再放流量）写进 runbook，靠 review。
- 机械影子：`bash tests/pre-flight/test_phase3_node_availability.sh` 必须 exit 0（CI `script-gates`
  已挂）；把探针改回无条件硬断言、去掉空集/全跳过硬失败、或让豁免不随节点状态失效，任一都会让
  场景 A/B/C/D 之一变红。
- 未改动的共享契约：`phase3-verify.sh` 的 CLI 参数、退出码语义（0 PASS / 1 FAIL / 2 缺 token）、
  `[6/7]` 写测试行为、`serialized-rollout.sh` 与 `check-cluster-image-parity.sh` 的实现全部保持原样。
- 真实收据（2026-12-18，preprod 仍失联）：`bash scripts/phase3-verify.sh --base-url
  https://tokens.ponyjob.top --skip-write-test` → `PASS (with SKIPPED: 节点不可用 role=preprod [6/7])`，
  `[1/7]` 打印 `OK prod parity: proserver tencent 同构`，`[2/7]` 打印 `ready=5 pods=5`。
