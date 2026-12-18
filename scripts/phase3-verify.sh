#!/usr/bin/env bash
# Phase 3 verification gate (T11 revision) — run AFTER the Phase 3 deployment
# is APPLIED by the operator (this script does not apply anything). Non-zero
# exit on failure.
#
# ══ 观察方法学（阅读后再跑）════════════════════════════════════════════════
# · HA 计数器（config_reload_total / refresh_lock_*_total）是进程内 AtomicU64：
#   Pod 重建即归零。因此：基线（reload/lock 快照）必须在本脚本跑完、且所有
#   Pod 已稳定运行 ≥10 分钟后重新记录；任何 rollout / 杀 Pod 演练之后都要重置
#   基线再计数（本脚本 [4/7] 窗口内的值仅当窗口内无重建才可信）。
# · [6/7] 是【刻意写测试】：会向 live-config 写一次（版本 +1）并在测试后还原
#   原始字节；执行前请确认处于受控窗口。
# · 本脚本只读为主；唯一写操作是 [6/7] 的写+还原（经 admin API + Secret）与
#   --kill-drill 段的一次性 `kubectl delete po`（默认不跑）。
# ══════════════════════════════════════════════════════════════════════════
#
# Usage:
#   export PONYLLM_ADMIN_TOKEN=...        # 必需：admin/ 版 metrics/412 段
#   export NS=ponyllm
#   bash scripts/phase3-verify.sh               # 完整（除 kill-drill）
#   bash scripts/phase3-verify.sh --pod-ips     # + 逐 Pod IP /health 与逐副本采集
#   bash scripts/phase3-verify.sh --kill-drill  # + 杀单节点演练（明确授权才用）
#   bash scripts/phase3-verify.sh --base-url https://tokens.ponyjob.top --skip-write-test
#       # 集群外（如 CI runner）运行：基址走公网入口，跳过 Pod IP 逐副本探测
#   bash scripts/phase3-verify.sh --skip-write-test
#       # 跳过 [6/7] 的 live-config 写测试（CI 的 scoped ci-deployer 无 secret 写权限；
#       # 写测试由发布操作员本地执行，或给 runner 提权后再跑完整版）
set -euo pipefail

NS="${NS:-ponyllm}"
TOKEN="${PONYLLM_ADMIN_TOKEN:-}"
SKIP_WRITE_TEST=0
case " ${*:-} " in *" --skip-write-test "*) SKIP_WRITE_TEST=1 ;; esac
KUBECTL=(kubectl)
[ -n "${KUBECTL_CTX:-}" ] && KUBECTL=(kubectl --context "$KUBECTL_CTX")

# --- S3: GW_SVC 动态取（勿硬编码） ---
GW_IP=$("${KUBECTL[@]}" -n "$NS" get svc ponyllm-pod-service -o jsonpath='{.spec.clusterIP}' 2>/dev/null || true)
[ -n "$GW_IP" ] || { echo "FAIL cannot resolve ponyllm-pod-service clusterIP"; exit 1; }
GW_SVC="http://$GW_IP:8080"

# --- S3: 统一版本读取助手（V0/CUR 同口径） ---
read_version() {
  if [ -n "$TOKEN" ]; then
    curl -s --max-time 8 -H "Authorization: Bearer $TOKEN" "$GW_BASE/api/admin/overview" \
      | python3 -c "import sys,json; print(json.load(sys.stdin)['config_version'])" 2>/dev/null || echo "?"
  else
    "${KUBECTL[@]}" -n "$NS" get secret ponyllm-live-config -o jsonpath='{.data.ponyllm\.toml}' \
      | base64 -d | grep -m1 '^config_version' | grep -oE '[0-9]+'
  fi
}
CAN_READ_LIVE_CONFIG=$("${KUBECTL[@]}" auth can-i get secrets/ponyllm-live-config 2>/dev/null || echo no)
secret_hash() {
  # scoped runner（如 CI ci-deployer）通常无 live-config 读权限：返回哨兵，表示
  # "无从判定 Secret 是否变更"，后续按聚合口径降级，但绝不静默跳过整个门禁。
  if [ "$CAN_READ_LIVE_CONFIG" != "yes" ]; then
    echo "rbac-forbidden"
    return 0
  fi
  "${KUBECTL[@]}" -n "$NS" get secret ponyllm-live-config -o jsonpath='{.data.ponyllm\.toml}' \
    | base64 -d | sha256sum | cut -d' ' -f1
}

# --- B019: 多角色 Deployment 解析（dev/preprod/proserver/tencent） ---
# 本脚本早期假定单一 Deployment `ponyllm-gateway`；2026-10 起按节点角色拆为 4 个
# （`ponyllm-gateway-<role>`）。这里按 label 解析全部网关 Deployment，并要求它们的
# Pod 模板规格完全一致（parity），从而对"任一"做详细断言即可代表全部；
# 若部署被拆分得互不一致，则直接 FAIL（不能用一个模板代表另一个）。
mapfile -t GW_DEPLOYS < <("${KUBECTL[@]}" -n "$NS" get deploy \
  -l app.kubernetes.io/name=ponyllm,app.kubernetes.io/component=gateway \
  -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null)
[ "${#GW_DEPLOYS[@]}" -ge 1 ] || { echo "FAIL no gateway deployments found (label app.kubernetes.io/name=ponyllm,app.kubernetes.io/component=gateway)"; exit 1; }
# 角色专属字段（nodeSelector = ponyllm.io/node-role=<role>）与存储形态按设计不同
# （dev: PVC；生产角色: emptyDir），逐 Deployment 的断言在 [1/7] 内完成，
# 生产三角色的模板 parity 也在 [1/7] 校验。此处只解析清单；"代表 Deployment"
# 在 [1/7] 前按节点可用性选定（不可用节点的 role 不能当代表）。
echo "  gateway deployments: ${GW_DEPLOYS[*]}"

# --- 基址覆盖（集群外运行，如 CI runner）：--base-url / GW_BASE_URL ---
GW_BASE_OVERRIDE=""
_prev=""
for _a in "$@"; do
  [ "$_prev" = "--base-url" ] && GW_BASE_OVERRIDE="$_a"
  _prev="$_a"
done
GW_BASE="${GW_BASE_OVERRIDE:-${GW_BASE_URL:-$GW_SVC}}"
echo "  gateway base url: $GW_BASE (clusterIP=$GW_SVC)"

# --- 只读探针有界重试（传输层失败重试，判定口径不放宽） ---
# 集群外 runner 对公网入口单次探测会把偶发断链判成部署失败（2026-11-24 实证：
# [3/7] /health=000 与 [5/7] 首次快照为空，同一时刻人工复测均正常）。
_P3_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib/http-retry.sh
. "$_P3_DIR/lib/http-retry.sh"
# shellcheck source=lib/ha-window.sh
. "$_P3_DIR/lib/ha-window.sh"

# --- S3: TOKEN 缺失 → exit 2（非 1，可与环境类失败区分） ---
if [ -z "$TOKEN" ]; then
  echo "FAIL PONYLLM_ADMIN_TOKEN not set — admin/metrics/412 段依赖网关凭证（exit 2）"
  exit 2
fi

# ══ 节点可用性探针（与 serialized-rollout.sh / check-cluster-image-parity.sh 同口径）══
# 为什么存在（2026-12-18 实证，run 50193037697）：preprod 节点自 12-14 失联后，其
# Deployment 永远停在旧镜像、Pod 永远 Pending。发布链上游两道门禁（串行滚动、镜像
# 一致性）早已按「节点不可用 → WARN 跳过该 role」处理，只有本验收脚本仍对三角色做
# 无差别硬断言：[1/7] 三角色 parity 因 preprod 旧镜像必红、[2/7]「Pod 必须全 Running」
# 因 preprod Pending 必红。门禁因此失去「本次发布是否正确」的判别力，只剩「某节点掉线」
# 这一已知事实——而后者上游两道门禁已如实记录，不该在最后一道门再红一次。
#
# 口径（逐条对齐上游两道门禁）：
#   0 = 节点 Ready 且可调度                       → 该 role 参与全部硬断言
#   1 = 节点缺失/NotReady/cordoned/带阻塞污点     → WARN 跳过该 role 的节点相关断言
#   2 = 节点读取被 RBAC 拒绝                      → 调用方必须硬失败（「读不到」≠「可跳过」）
#
# 跳过是**按实时节点状态的动态豁免，不是白名单**：节点恢复 Ready 的下一刻，该 role 立即
# 重新纳入全部硬断言；届时若其 Deployment 仍是掉线期间的旧镜像，parity 立刻判红——这正是
# 期望行为（强制下一次发布补齐版本滞后，不静默放行版本撕裂）。
P3_SKIPPED_ROLES=()
declare -A P3_ROLE_STATE=()
SKIPPED_STEPS=""

p3_role_node() { # role → 目标节点名（优先取 Deployment 的 nodeSelector hostname）
  local role="$1" node
  node=$("${KUBECTL[@]}" -n "$NS" get "deploy/ponyllm-gateway-${role}" \
    -o jsonpath='{.spec.template.spec.nodeSelector.kubernetes\.io/hostname}' 2>/dev/null || true)
  if [ -z "$node" ]; then
    case "$role" in
      dev) node="devserver" ;;
      preprod) node="jobcopilot-preprod" ;;
      proserver) node="proserver" ;;
      tencent) node="tencent" ;;
      *) node="$role" ;;
    esac
  fi
  printf '%s\n' "$node"
}

p3_node_usable() { # role → 0/1/2（1 时直接打印 WARN，进日志不吞）
  local role="$1" node err rc=0
  node="$(p3_role_node "$role")"

  err=$("${KUBECTL[@]}" get node "$node" -o name 2>&1 >/dev/null) || rc=$?
  if [ "$rc" -ne 0 ]; then
    if printf '%s' "$err" | grep -qiE 'forbidden|unauthorized|cannot (get|list)|access denied'; then
      echo "::error::[phase3-verify] Node '$node' (role=$role) 读取被拒（RBAC 不足），无法判定节点健康: $err"
      echo "::error::[phase3-verify] fail-closed：读不到节点不得降级为「跳过」，否则门禁会以空集误判 PASS。"
      return 2
    fi
    echo "WARN [role=$role] Node '$node' 不存在于集群 —— 跳过该 role 的节点相关断言（不计入 PASS）"
    return 1
  fi

  local ready_status
  ready_status=$("${KUBECTL[@]}" get node "$node" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null || true)
  if [ "$ready_status" != "True" ]; then
    echo "WARN [role=$role] Node '$node' Ready='$ready_status'（NotReady）—— 跳过该 role 的节点相关断言（不计入 PASS）"
    return 1
  fi

  local unschedulable
  unschedulable=$("${KUBECTL[@]}" get node "$node" -o jsonpath='{.spec.unschedulable}' 2>/dev/null || true)
  if [ "$unschedulable" = "true" ]; then
    echo "WARN [role=$role] Node '$node' 已 cordon（spec.unschedulable=true）—— 跳过该 role 的节点相关断言"
    return 1
  fi

  local taints
  taints=$("${KUBECTL[@]}" get node "$node" -o jsonpath='{range .spec.taints[*]}{.key}={.value}:{.effect} {end}' 2>/dev/null || true)
  if printf '%s' "$taints" | grep -Eq 'NoSchedule|NoExecute'; then
    echo "WARN [role=$role] Node '$node' 存在阻塞污点: $taints —— 跳过该 role 的节点相关断言"
    return 1
  fi

  return 0
}

# 首轮判定所有 role 的可用性：结果存 P3_ROLE_STATE[role]=0/1，跳过者进 P3_SKIPPED_ROLES。
# 全 role 都不可用 → 硬失败（防空集假绿：什么都没验就不能报 PASS）。
p3_resolve_role_availability() {
  local d role rc
  for d in "${GW_DEPLOYS[@]}"; do
    role="${d#ponyllm-gateway-}"
    rc=0
    p3_node_usable "$role" || rc=$?
    if [ "$rc" -eq 2 ]; then
      echo "FAIL 无法读取集群 Node（RBAC 不足）—— fail-closed，拒绝以空集判定发布成功"
      exit 1
    fi
    if [ "$rc" -eq 0 ]; then
      P3_ROLE_STATE["$role"]=0
    else
      P3_ROLE_STATE["$role"]=1
      P3_SKIPPED_ROLES+=("$role")
    fi
  done

  if [ "${#P3_SKIPPED_ROLES[@]}" -gt 0 ]; then
    local n_total="${#GW_DEPLOYS[@]}" n_skip="${#P3_SKIPPED_ROLES[@]}"
    if [ "$n_skip" -ge "$n_total" ]; then
      echo "FAIL 全部 $n_total 个网关 Deployment 的节点均不可用（跳过: ${P3_SKIPPED_ROLES[*]}）—— 未验证任何节点，禁止判 PASS"
      exit 1
    fi
    echo "NOTE 节点不可用而跳过其节点相关断言: ${P3_SKIPPED_ROLES[*]}（其余 $((n_total - n_skip)) 个 role 仍全量硬断言）"
    SKIPPED_STEPS="${SKIPPED_STEPS:+$SKIPPED_STEPS }节点不可用 role=${P3_SKIPPED_ROLES[*]}"
  fi
}

p3_role_available() { # role → 0 表示该 role 参与硬断言
  [ "${P3_ROLE_STATE[$1]:-0}" = "0" ]
}

# 可用 role 的网关 Pod 列表（$1 = name | ip）——逐 Pod 探针只打可用角色的副本，
# 不可用节点上的副本既探测不到（exec/curl 均不可达），也不构成本轮发布的证据。
p3_pods_available() {
  local field="$1" jp
  case "$field" in
    name) jp='{range .items[*]}{.metadata.name}{"\t"}{.metadata.labels.ponyllm\.io/node-role}{"\n"}{end}' ;;
    ip)   jp='{range .items[*]}{.status.podIP}{"\t"}{.metadata.labels.ponyllm\.io/node-role}{"\n"}{end}' ;;
    *)    echo "p3_pods_available: unknown field '$field'" >&2; return 1 ;;
  esac
  "${KUBECTL[@]}" -n "$NS" get po \
    -l app.kubernetes.io/name=ponyllm,app.kubernetes.io/component=gateway \
    -o jsonpath="$jp" 2>/dev/null \
    | awk -F'\t' -v skip=" ${P3_SKIPPED_ROLES[*]:-} " 'NF && $1 != "" { if (index(skip, " " $2 " ")) next; print $1 }'
}

# 节点可用性判定必须早于任何 role 维度断言：不可用节点的 role 被排除在硬断言之外
p3_resolve_role_availability

echo "== [1/7] deployment 形态（多角色架构：dev 1 + preprod/proserver/tencent 各 2） =="
# 2026-10 起按节点角色拆分（B019）：每角色一个 Deployment，通过 nodeSelector
# ponyllm.io/node-role=<role> 固定到对应节点；dev 与生产角色存储形态不同（PVC vs emptyDir），
# 故这里逐 Deployment 断言"共性安全/治理不变量"，并对生产三角色额外做 Pod 模板 parity。
EXPECT_READY=0
declare -A ROLE_READY=()
for D in "${GW_DEPLOYS[@]}"; do
  ROLE="${D#ponyllm-gateway-}"
  # 角色归位方式不唯一：生产角色用 nodeSelector(ponyllm.io/node-role)，
  # dev 用 affinity/节点 taint 固定到 devserver。此处只在 key 存在时校验其取值，
  # 实际落点由 [2/7] 的 role→node 映射断言兜底。
  NSEL=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.nodeSelector.ponyllm\.io/node-role}' 2>/dev/null || true)
  if [ -n "$NSEL" ] && [ "$NSEL" != "$ROLE" ]; then
    echo "FAIL $D: nodeSelector role='$NSEL' (want '$ROLE')"; exit 1
  fi
  IC=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.initContainers}' 2>/dev/null || true)
  [ -z "$IC" ] || { echo "FAIL $D: initContainers still present"; exit 1; }
  SA=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.serviceAccountName}')
  [ "$SA" = "ponyllm-gateway-sa" ] || { echo "FAIL $D: serviceAccountName=$SA"; exit 1; }
  RUID=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.securityContext.runAsUser}')
  [ "$RUID" = "10001" ] || { echo "FAIL $D: runAsUser=$RUID (want 10001, non-root)"; exit 1; }
  LOCKREF=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.containers[?(@.name=="ponyllm")].env[?(@.name=="PONYLLM_LOCK_DATABASE_URL")].valueFrom.secretKeyRef.name}')
  [ "$LOCKREF" = "ponyllm-lock-dsn" ] || { echo "FAIL $D: LOCK_DATABASE_URL not secretRef(ponyllm-lock-dsn): $LOCKREF"; exit 1; }
  SM=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.containers[?(@.name=="ponyllm")].env[?(@.name=="PONYLLM_LOCK_SSLMODE")].value}')
  [ "$SM" = "require" ] || { echo "FAIL $D: PONYLLM_LOCK_SSLMODE=$SM (want require)"; exit 1; }
  CMA=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.containers[?(@.name=="ponyllm")].env[?(@.name=="PONYLLM_LOCK_CA_FILE")].value}')
  [ "$CMA" = "/etc/ponyllm-lock/ca.crt" ] || { echo "FAIL $D: LOCK_CA_FILE=$CMA"; exit 1; }
  "${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.spec.template.spec.containers[?(@.name=="ponyllm")].volumeMounts[*].name}' \
    | grep -qw "lock-tls" || { echo "FAIL $D: lock-tls not mounted"; exit 1; }
  R=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.status.readyReplicas}')
  ROLE_READY["$ROLE"]="${R:-0}"
  EXPECT_READY=$((EXPECT_READY + ${R:-0}))
done
# 生产三角色必须同构（去掉角色专属 nodeSelector 后比对；dev 允许不同存储形态）。
# 节点不可用的 role 不参与比对：它的 Deployment 可能停在掉线前的旧镜像，与本轮发布的
# 其它角色必然不同构——那不是「模板漂移」，而是掉线节点的版本滞后。此处如实打印被排除
# 的 role，且当参与比对的 role 少于 2 个时无法构成 parity 证据，降级为 WARN 而非 PASS。
PROD_ROLES_IN_PARITY=()
for R in preprod proserver tencent; do
  echo " ${GW_DEPLOYS[*]} " | grep -q " ponyllm-gateway-$R " || continue
  p3_role_available "$R" || { echo "WARN [1/7] parity 排除 role=$R（节点不可用，其 Deployment 可能滞后于本轮发布）"; continue; }
  PROD_ROLES_IN_PARITY+=("$R")
done
if [ "${#PROD_ROLES_IN_PARITY[@]}" -ge 2 ]; then
  PROD_SIGS=$(for R in "${PROD_ROLES_IN_PARITY[@]}"; do
    D="ponyllm-gateway-$R"
    "${KUBECTL[@]}" -n "$NS" get deploy "$D" -o json \
      | jq -S '.spec.template.spec | del(.nodeSelector)' | sha256sum | cut -d' ' -f1
  done | sort -u | wc -l)
  [ "$PROD_SIGS" -eq 1 ] || {
    echo "FAIL prod gw deployments (${PROD_ROLES_IN_PARITY[*]}) diverge in pod template"; exit 1; }
  echo "OK prod parity: ${PROD_ROLES_IN_PARITY[*]} 同构"
elif [ "${#PROD_ROLES_IN_PARITY[@]}" -eq 1 ]; then
  echo "WARN [1/7] 仅 role=${PROD_ROLES_IN_PARITY[0]} 可用，生产三角色同构无法构成证据（不足 2 个可比对象）—— 不计入 PASS"
else
  echo "WARN [1/7] 生产角色全部不可用，parity 未执行 —— 不计入 PASS"
fi
echo "OK shape: per-role nodeSelector / no init / SA=ponyllm-gateway-sa / non-root 10001 / lock env 3件套 + lock-tls"
for R in "${!ROLE_READY[@]}"; do echo "   role=$R ready=${ROLE_READY[$R]}"; done

echo "== [2/7] 全角色 rollout 收敛与节点归位（节点不可用 role 跳过） =="
TOTAL_READY=0
for D in "${GW_DEPLOYS[@]}"; do
  ROLE="${D#ponyllm-gateway-}"
  if ! p3_role_available "$ROLE"; then
    echo "WARN [2/7] 跳过 rollout status deploy/$D（节点不可用，收敛断言不计入 PASS）"
    continue
  fi
  "${KUBECTL[@]}" -n "$NS" rollout status deploy/"$D" --timeout=300s >/dev/null || { echo "FAIL rollout $D"; exit 1; }
  R=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.status.readyReplicas}')
  TOTAL_READY=$((TOTAL_READY + ${R:-0}))
done
[ "$TOTAL_READY" -ge 1 ] || { echo "FAIL no ready gateway replicas"; exit 1; }
PODS_ALL=$("${KUBECTL[@]}" -n "$NS" get po -l app.kubernetes.io/name=ponyllm,app.kubernetes.io/component=gateway \
  -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.status.phase}{"\t"}{.spec.nodeName}{"\t"}{.metadata.labels.ponyllm\.io/node-role}{"\n"}{end}')
# 只保留「节点可用 role」的 Pod：不可用节点上的 Pending/Terminating 副本是其必然结果，
# 不构成本轮发布的失败证据（口径同上游两道门禁）。
# role 取 Pod 自身的 ponyllm.io/node-role 标签（而非从名字里猜），避免命名规则变化导致漏筛。
PODS=$(printf '%s\n' "$PODS_ALL" | awk -F'\t' -v skip=" ${P3_SKIPPED_ROLES[*]:-} " '
  NF {
    if (index(skip, " " $4 " ")) next
    print $1 "\t" $2 "\t" $3
  }')
NOT_RUNNING=$(printf '%s\n' "$PODS" | awk '$2!="Running"' | wc -l | tr -d ' ')
[ "$NOT_RUNNING" = "0" ] || { echo "FAIL $NOT_RUNNING gateway pod(s) not Running:"; printf '%s\n' "$PODS" | awk '$2!="Running"'; exit 1; }
POD_COUNT=$(printf '%s\n' "$PODS" | grep -c . || true)
[ "$POD_COUNT" -ge 1 ] || { echo "FAIL 可用节点上没有任何网关 Pod —— 空集不得判 PASS"; exit 1; }
ALLOWED="devserver jobcopilot-preprod proserver tencent"
BAD_NODE=0
for n in $(printf '%s\n' "$PODS" | awk '{print $3}' | sort -u); do
  echo "$ALLOWED" | grep -qw "$n" || { echo "FAIL pod scheduled on non-target node '$n'"; BAD_NODE=1; }
done
[ "$BAD_NODE" = "0" ] || exit 1
# role → 期望节点映射（dev 固定 devserver；生产三角色各自节点）
declare -A ROLE_NODE=( [dev]=devserver [preprod]=jobcopilot-preprod [proserver]=proserver [tencent]=tencent )
for R in "${!ROLE_NODE[@]}"; do
  p3_role_available "$R" || { echo "WARN [2/7] 跳过 role=$R 的落点断言（节点不可用）"; continue; }
  WANT="${ROLE_NODE[$R]}"
  GOT=$(printf '%s\n' "$PODS" | awk -v r="-gateway-$R-" 'index($1,r){print $3}' | sort -u | tr '\n' ' ')
  [ -n "$GOT" ] || { echo "FAIL no running pod for role=$R"; exit 1; }
  echo " $GOT " | grep -qw "$WANT" || { echo "FAIL role=$R not placed on '$WANT' (got: $GOT)"; exit 1; }
done
echo "OK rollout converged: ready=$TOTAL_READY pods=$POD_COUNT on nodes: $(printf '%s\n' "$PODS" | awk '{print $3}' | sort -u | tr '\n' ' ')"
echo "OK role→node placement verified (dev→devserver, preprod/proserver/tencent→各自节点)"

echo "== [3/7] /health（svc + 逐 Pod；in-pod 探针空输出来自镜像无 curl 时需 --pod-ips） =="
HCODE=$(http_code_retry "$GW_BASE/health" 8 3)
[ "$HCODE" = "200" ] || { echo "FAIL svc /health=$HCODE"; exit 1; }
PODS=$(p3_pods_available name)
INPOD_EMPTY=0
for p in $PODS; do
  body=$("${KUBECTL[@]}" -n "$NS" exec "$p" -c ponyllm -- sh -c \
    "wget -qO- --timeout=5 http://127.0.0.1:8080/health 2>/dev/null || curl -s --max-time 5 http://127.0.0.1:8080/health" 2>/dev/null || true)
  if [ -n "$body" ] && [ "$body" != "ok" ]; then
    echo "FAIL $p in-pod unhealthy body: $body"; exit 1
  elif [ -z "$body" ]; then
    INPOD_EMPTY=1
  fi
done
if [ "$INPOD_EMPTY" = "1" ] && [[ ! " ${*:-} " == *" --pod-ips "* ]]; then
  # 运行镜像不含 curl/wget 时 in-pod 探针必然为空；此时不误判为健康失败：
  # svc 基址健康 + [2/7] 的 readyReplicas/Pod Running 仍是硬门禁，
  # 逐副本 IP 探测由集群内环境用 --pod-ips 完成。
  echo "WARN in-pod probe unavailable (image lacks curl/wget) — 依赖 svc 基址健康 + readyReplicas 门禁；如需逐副本 IP 探测请在集群内用 --pod-ips"
fi
if [[ " ${*:-} " == *" --pod-ips "* ]]; then
  for ip in $(p3_pods_available ip); do
    ipc=$(curl -s -o /dev/null -w "%{http_code}" --max-time 5 "http://$ip:8080/health" || true)
    echo "  pod $ip: HTTP $ipc"
    [ "$ipc" = "200" ] || { echo "FAIL pod $ip /health=$ipc"; exit 1; }
  done
fi
echo "OK health: svc=200 + per-pod"

echo "== [4/7] 配置 reload 稳定性（逐副本采集；Secret hash 变则 Δ≤1） =="
# 严格逐副本口径需要 --pod-ips（否则走 svc 聚合的降级口径，附 WARN）。
# 多次已知变更（如演练/人为写）时按变更数放宽：设 P3_EXPECTED_RELOADS=N 覆盖
# 默认 1，并由运维在对账记录中核对实际变更次数。
P3_EXPECTED_RELOADS="${P3_EXPECTED_RELOADS:-1}"
# 窗口前置：Secret 内容 hash（base64 解码后 SHA-256）
H0=$(secret_hash)
# 逐副本采集（--pod-ips 时按 Pod IP 配对，严禁 svc 随机命中）
POD_IPS=()
if [[ " ${*:-} " == *" --pod-ips "* ]]; then
  POD_IPS=( $(p3_pods_available ip) )
fi
B=()
if [ "${#POD_IPS[@]}" -gt 0 ]; then
  for ip in "${POD_IPS[@]}"; do
    B+=("$(http_body_retry "http://$ip:8080/v1/telemetry/metrics" 8 3 "$TOKEN" | python3 -c "import sys,json; print(json.load(sys.stdin)['ha_ops']['config_reload_total'])" 2>/dev/null || echo '?')")
  done
else
  echo "WARN 未用 --pod-ips：svc 聚合戳可能随机命中副本（逐副本口径仅在 --pod-ips 下严格）"
  B=( "$(http_body_retry "$GW_BASE/v1/telemetry/metrics" 8 3 "$TOKEN" | python3 -c "import sys,json; print(json.load(sys.stdin)['ha_ops']['config_reload_total'])" 2>/dev/null || echo '?')" )
fi
sleep 65
H1=$(secret_hash)
if [ "${#POD_IPS[@]}" -gt 0 ]; then
  i=0
  for ip in "${POD_IPS[@]}"; do
    A="$(http_body_retry "http://$ip:8080/v1/telemetry/metrics" 8 3 "$TOKEN" | python3 -c "import sys,json; print(json.load(sys.stdin)['ha_ops']['config_reload_total'])" 2>/dev/null || echo '?')"
    Bv="${B[$i]:-?}"
    echo "  pod $ip reload_total: $Bv -> $A"
    if [ "$H0" = "$H1" ]; then
      [ "$Bv" = "$A" ] || { echo "FAIL pod $ip config_reload_total changed $Bv->$A without Secret change (2s storm?)"; exit 1; }
    else
      DELTA=$((A - Bv))
      if [ "$DELTA" -gt "$P3_EXPECTED_RELOADS" ]; then
        echo "FAIL pod $ip reload delta $DELTA > expected $P3_EXPECTED_RELOADS (qa S2-3: 对账已知变更并设 P3_EXPECTED_RELOADS)"
        exit 1
      fi
      echo "NOTE Secret hash changed during window (H0=$H0 H1=$H1): pod $ip delta $DELTA (≤ $P3_EXPECTED_RELOADS)"
    fi
    i=$((i+1))
  done
else
  A=$(http_body_retry "$GW_BASE/v1/telemetry/metrics" 8 3 "$TOKEN" | python3 -c "import sys,json; print(json.load(sys.stdin)['ha_ops']['config_reload_total'])" 2>/dev/null || echo '?')
  echo "  svc reload_total: ${B[0]} -> $A"
  if [ "$H0" = "$H1" ] || [ "$H0" = "rbac-forbidden" ]; then
    if [ "${B[0]}" != "$A" ]; then
      D=$(( ${A:-0} - ${B[0]:-0} ))
      if [ "$D" -lt 0 ]; then
        echo "WARN config_reload_total ${B[0]}->$A (negative delta = replica switch under LB; 逐副本严格口径需 --pod-ips)"
      else
        echo "FAIL config_reload_total changed ${B[0]}->$A without Secret change (2s storm?)"; exit 1
      fi
    fi
  else
    DELTA=$((A - B[0]))
    [ "$DELTA" -le "$P3_EXPECTED_RELOADS" ] || { echo "FAIL svc reload delta $DELTA > $P3_EXPECTED_RELOADS (qa S2-3)"; exit 1; }
    echo "NOTE Secret hash changed during window: svc delta $DELTA (≤ $P3_EXPECTED_RELOADS)"
  fi
fi
echo "OK reload stability window complete"

echo "== [5/7] 锁 + 刷新健康（同副本窗口 delta 口径，P32-arch） =="
# 为什么按副本配对（实证 2026-11-24 run 45418316435）：HA 计数器是进程内 AtomicU64，
# 各副本独立累加。经 LB 采两次快照若落到不同副本，「换了副本」与「真增长」在数值上
# 不可区分——旧口径据此把 dev 副本 191 次历史锁错误判成「本窗口 +191」而 FAIL。
# 判定逻辑见 scripts/lib/ha-window.sh（同副本才判 delta，跨副本降级为 WARN）。
HA_BEFORE="$(mktemp)"
HA_AFTER="$(mktemp)"
trap 'rm -f "$HA_BEFORE" "$HA_AFTER"' EXIT
# 采样数必须**盖过副本数**，否则同副本配对靠运气：
#   实证 2026-11-24 run 45444791468：7 副本、每侧 3 次采样 → 6 次命中 6 个不同副本，
#   零配对 → [5/7] 降级成 WARN「证据不足」，门禁等于没判。
#   生日问题：n 副本下 k 次采样至少一次撞车的概率 1 - (n-1)!/n^k /(n-k)!，n=7/k=3 仅 ~39%。
# 取 2n+2 次（7 副本 → 16 次）：k≥n+1 时由鸽笼原理**必然**存在重复，配对不再是概率事件。
# 副本数按「可用角色的副本」计：不可用节点上的副本已从 Service 端点摘除，采样永远
# 命中不到它们，把它们算进 n 只会把采样次数抬高而不会提高配对概率。
HA_REPLICAS=$(p3_pods_available ip | grep -c . || true)
[ "${HA_REPLICAS:-0}" -gt 0 ] 2>/dev/null || HA_REPLICAS=3
HA_SAMPLES=$(( HA_REPLICAS * 2 + 2 ))
echo "  采样计划：$HA_REPLICAS 个副本 → 每侧 $HA_SAMPLES 次（同副本必然配对）"
_p3_ha_sample() {
  local out="$1" i
  for (( i = 0; i < HA_SAMPLES; i++ )); do
    ha_snapshot_line "$GW_BASE/v1/telemetry/metrics" 8 3 "$TOKEN" >> "$out"
  done
}
_p3_ha_sample "$HA_BEFORE"
sleep 30
_p3_ha_sample "$HA_AFTER"
if [ ! -s "$HA_BEFORE" ] && [ ! -s "$HA_AFTER" ]; then
  echo "FAIL metrics 不可达（窗口前后均无快照）——无法判定锁错误 delta，中止"
  exit 1
fi
echo "  30s 窗口（前后各 $HA_SAMPLES 次采样，按副本身份配对）:"
ha_window_verdict "$HA_BEFORE" "$HA_AFTER" || exit 1

echo "== [6/7] 并发双写 412（A2）（刻意写测试：写版本+1 并在测试后还原原始字节） =="
SKIP_REASON=""
if [ "$SKIP_WRITE_TEST" = "1" ]; then
  SKIP_REASON="--skip-write-test"
else
  # scoped runner（如 CI 的 ci-deployer）通常无 live-config 写权限：显式降级为 SKIP，
  # 而不是把 RBAC 403 误报成契约失败。
  CANI=$("${KUBECTL[@]}" auth can-i patch secrets/ponyllm-live-config 2>/dev/null || echo "no")
  [ "$CANI" = "yes" ] || SKIP_REASON="no RBAC to patch secret ponyllm-live-config (can-i=$CANI)"
fi
if [ -n "$SKIP_REASON" ]; then
  echo "SKIP [6/7] concurrent double-write test: $SKIP_REASON"
  echo "      → 由发布操作员在具权限终端补跑：PONYLLM_ADMIN_TOKEN=<admin> bash scripts/phase3-verify.sh"
  SKIPPED_STEPS="${SKIPPED_STEPS:+$SKIPPED_STEPS }[6/7]"
else
echo "  current config_version: $(read_version)"
# 测试前备份 live-config 原始字节，测试后还原
"${KUBECTL[@]}" -n "$NS" get secret ponyllm-live-config -o jsonpath='{.data.ponyllm\.toml}' | base64 -d > /tmp/p3-live-before.toml
# 写测试端点（B019，2026-10-23）：`PUT /api/admin/strategy` 已在 wave-2 从契约移除
# （实测 404），改用现存的 CAS 写端点 `PUT /api/admin/auto-models`。
# 并发双写判定：契约 = 恰好一个 200 + 一个 412。
# 控制面慢时合法降级为 503 `admin_store_degraded`（1s 预算），这既不是 CAS 违约、
# 也不能当作通过 —— 视为"本轮不可判定"，有限重试（最多 3 轮），全部 503 才判 FAIL。
# 唯一硬 FAIL：两个都 200（写串行化/CAS 真失效）。
DELTA_503=0
RESULT=""
for attempt in 1 2 3; do
  CUR=$(read_version)
  [ "$CUR" = "?" ] && { echo "FAIL cannot read config_version for write test"; exit 1; }
  AM_BODY=$(curl -s --max-time 10 -H "Authorization: Bearer $TOKEN" \
      "$GW_BASE/api/admin/auto-models" \
    | python3 -c 'import sys,json; d=json.load(sys.stdin); print(json.dumps({"auto_models": d.get("auto_models", [])}))' 2>/dev/null || true)
  [ -n "$AM_BODY" ] || { echo "FAIL cannot read /api/admin/auto-models"; exit 1; }
  ( curl -s --max-time 10 -o /tmp/p3-a -w "%{http_code}" -X PUT \
      -H "Authorization: Bearer $TOKEN" -H "If-Match: \"$CUR\"" -H 'Content-Type: application/json' \
      -d "$AM_BODY" "$GW_BASE/api/admin/auto-models" > /tmp/p3-a.code ) & p1=$!
  ( curl -s --max-time 10 -o /tmp/p3-b -w "%{http_code}" -X PUT \
      -H "Authorization: Bearer $TOKEN" -H "If-Match: \"$CUR\"" -H 'Content-Type: application/json' \
      -d "$AM_BODY" "$GW_BASE/api/admin/auto-models" > /tmp/p3-b.code ) & p2=$!
  wait "$p1" "$p2" || true   # 子 shell 退出码已由 .code 文件捕获；wait 容错（qa S3）
  A=$(cat /tmp/p3-a.code); B=$(cat /tmp/p3-b.code)
  echo "  attempt $attempt: A=$A B=$B (config_version=$CUR)"
  if [ "$A" = "200" ] && [ "$B" = "200" ]; then
    echo "FAIL both writes succeeded (200+200) — write serialization / CAS is broken"; exit 1
  fi
  if { [ "$A" = "200" ] && [ "$B" = "412" ]; } || { [ "$A" = "412" ] && [ "$B" = "200" ]; }; then
    RESULT="ok"; break
  fi
  if [ "$A" = "503" ] || [ "$B" = "503" ]; then
    DELTA_503=$((DELTA_503 + 1))
    echo "  WARN attempt $attempt degraded to 503 admin_store_degraded (control-plane slowness) — retrying"
    sleep 2
    continue
  fi
  echo "FAIL unexpected concurrent-write statuses: A=$A B=$B"; exit 1
done
[ "$RESULT" = "ok" ] || { echo "FAIL concurrent double-write never produced 200+412 in 3 attempts (all degraded: $DELTA_503)"; exit 1; }
echo "OK concurrent double-write: one 200 + one 412 (If-Match or store CAS; degraded_retries=$DELTA_503)"
# qa S2-1 还原守卫：写后快照 H_post；还原前若 H_now ≠ H_post（说明窗口内有第三方
# 写入 live-config）→ 跳过整份还原并 WARN（宁可保留我们测试 +1 的版本，也不 clobber
# 外部写入；细粒度 strategy 回写成本更高且同样有竞态窗口，故选"整体跳过"）。
H_post=$(secret_hash)
H_now=$(secret_hash)
if [ "$H_now" != "$H_post" ]; then
  echo "WARN live-config changed during the write test (H_now=$H_now != H_post=$H_post) — skipping restore to avoid clobbering an external write; config_version left at $((CUR+1))"
else
  # 还原用 merge-patch 仅写 data.ponyllm.toml（P32-arch）：
  #   - 不改 Secret 的 last-applied 注解（apply 全量替换会重写它，patch 不触碰）；
  #   - 不动其余 data 键：rotated_at 由刷新写回维护，必须原样携带，patch 只更新
  #     ponyllm.toml 单一键，rotated_at 自动保留。
  B64=$(base64 -w0 < /tmp/p3-live-before.toml)
  "${KUBECTL[@]}" -n "$NS" patch secret ponyllm-live-config --type=merge \
    -p "{\"data\":{\"ponyllm.toml\":\"$B64\"}}" >/dev/null
  sleep 5
  V_AFTER=$(read_version)
  [ "$V_AFTER" = "$CUR" ] || { echo "FAIL restore: version $V_AFTER != $CUR"; exit 1; }
  echo "OK restored live-config to version $CUR (data-only patch)" 
fi

fi  # end of [6/7]

if [[ " ${*:-} " == *" --kill-drill "* ]]; then
  echo "== [7/7] 杀单节点可用性演练（--kill-drill，明确授权才跑） =="
  # 只从「可用角色」的副本里挑被摘除者：不可用节点上的 Pod 本身已不接流量，
  # 摘它验证不了任何东西（口径同 [2/7] 的 Pod 过滤）。
  KILL_POD=$(p3_pods_available name | head -1)
  [ -n "$KILL_POD" ] || { echo "FAIL kill-drill: 可用节点上没有任何网关 Pod 可摘除"; exit 1; }
  # 演练前后比对的 ready 基线：可用部署的 readyReplicas 之和（失联 role 不参与，
  # 否则永远达不到期望值——原来写死的 4 也不再成立：副本数随多角色拓扑变化）。
  READY_BEFORE=0
  for D in "${GW_DEPLOYS[@]}"; do
    p3_role_available "${D#ponyllm-gateway-}" || continue
    R=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.status.readyReplicas}')
    READY_BEFORE=$((READY_BEFORE + ${R:-0}))
  done
  echo "  deleting $KILL_POD (ready baseline=$READY_BEFORE)"
  "${KUBECTL[@]}" -n "$NS" delete po "$KILL_POD" >/dev/null
  FAILED=0; REFUSED=0
  for i in $(seq 1 24); do  # ≥60s：每 3s 一次
    code=$(curl -s -o /dev/null -w "%{http_code}" --max-time 5 "$GW_BASE/health" || echo refused)
    if [ "$code" = "200" ]; then :; elif [ "$code" = "refused" ]; then REFUSED=$((REFUSED+1)); else FAILED=$((FAILED+1)); fi
    sleep 3
  done
  READY_AFTER=0
  for D in "${GW_DEPLOYS[@]}"; do
    p3_role_available "${D#ponyllm-gateway-}" || continue
    "${KUBECTL[@]}" -n "$NS" rollout status deploy/"$D" --timeout=300s >/dev/null
    R=$("${KUBECTL[@]}" -n "$NS" get deploy "$D" -o jsonpath='{.status.readyReplicas}')
    READY_AFTER=$((READY_AFTER + ${R:-0}))
  done
  echo "  drill: health non-200 count=$FAILED refused=$REFUSED ready $READY_BEFORE -> $READY_AFTER"
  # qa S2-2 阈值：FAILED=0 且 REFUSED≤2 —— 依据：单 Pod 摘除后其余副本持续服务，
  # EndpointSlice 收敛 + preStop 25s 窗口内仅允许少量连接拒绝（kube-proxy 收敛滞后），
  # >2 即视为收敛异常。
  [ "$FAILED" = "0" ] || { echo "FAIL kill-drill: $FAILED non-200 responses (want 0)"; exit 1; }
  [ "$REFUSED" -le 2 ] || { echo "FAIL kill-drill: $REFUSED refused (>2; EndpointSlice/preStop convergence anomaly)"; exit 1; }
  [ "$READY_AFTER" = "$READY_BEFORE" ] || { echo "FAIL kill-drill: ready replicas $READY_BEFORE -> $READY_AFTER (want restored to baseline)"; exit 1; }
  echo "OK kill-drill: 服务持续可用（FAILED=0, REFUSED=$REFUSED ≤2, ready=$READY_AFTER）"
fi

if [ -n "${SKIPPED_STEPS:-}" ]; then
  echo "== phase3-verify PASS (with SKIPPED: ${SKIPPED_STEPS} — see note above) =="
else
  echo "== phase3-verify PASS =="
fi

cat <<'EOF'
== 回滚（Phase 3 → 各基线）==
· Phase 3 → Phase 2 kubernetes 单副本：先 `kubectl apply --dry-run=client -f
  deploy/ponyllm-phase2-baseline.yaml` 校验，再 `kubectl -n ponyllm apply -f
  deploy/ponyllm-phase2-baseline.yaml` + rollout status（详见
  deploy/ponyllm-phase2-rollback.md 的 R0'）。
· 再回 file backend：依 deploy/ponyllm-phase2-rollback.md 的 R0（FORCE_CONFIG_SYNC
  强制重播种 live-config）→ R1（切 args + 移除 lock env）。
· 本脚本不做任何回滚写操作；上方命令由运维在执行阶段手工执行。

== 执行阶段补充（本脚本不执行，以下为执行/观察段命令备忘）==
· 4 副本分布收口（ADP S1-1/arch S2-1）：为小型 izbp* 节点打 taint 防其承接副本；
  **统一顺序（P32-arch）：先 taint → 再 apply Phase 3 清单 → 最后跑本 verify**：
    kubectl taint nodes izbp1iv2fqhiaa3og50r0bz phase3-exclude=true:NoSchedule
  （执行阶段由运维授权执行；本脚本不做集群写）
· 逐副本 reload 基线重记录（观察方法学）：rollout/演练后重新跑本脚本 [4/7] 段
· auth can-i 重跑（sec S3-1/S3-4，命令备忘）：
    kubectl -n ponyllm auth can-i get secrets/ponyllm-live-config --as=system:serviceaccount:ponyllm:ponyllm-gateway-sa   # yes
    kubectl -n ponyllm auth can-i get secrets/ponyllm-lock-dsn    --as=system:serviceaccount:ponyllm:ponyllm-gateway-sa   # no
    kubectl -n ponyllm auth can-i update secrets/ponyllm-live-config --as=system:serviceaccount:ponyllm:ponyllm-gateway-sa  # no
EOF