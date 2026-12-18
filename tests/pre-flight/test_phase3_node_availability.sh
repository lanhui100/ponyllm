#!/usr/bin/env bash
# ============================================================================
# tests/pre-flight/test_phase3_node_availability.sh
#
# 契约：`scripts/phase3-verify.sh` 对「节点不可用」的处理口径必须与发布链上游两道
# 门禁（scripts/serialized-rollout.sh、tests/pre-flight/check-cluster-image-parity.sh）
# 完全一致——不可用节点上的 role 被 WARN 跳过并排除出 PASS，读不到节点则硬失败，
# 全角色都不可用同样硬失败（空集不得假绿）。
#
# 事故背景（2026-12-18 实证，run 50193037697）：
#   preprod 节点自 12-14 失联 → 其 Deployment 停在旧镜像、2 个副本永远 Pending。
#   上游两道门禁早已按「节点不可用 → 跳过该 role」处理，只有 phase3-verify 仍做无差别
#   硬断言：[1/7] 三角色 parity 因旧镜像必红、[2/7]「Pod 必须全 Running」因 Pending 必红。
#   结果 CI 最后一道门只会重复「某节点掉线」这一已知事实，失去「本次发布是否正确」的
#   判别力。修复后该门禁必须：掉线节点的 role 被跳过，其余 role 仍全量硬断言。
#
# 四个确定性场景（伪造 kubectl + curl，无需集群）：
#   A. nodes 读被 RBAC 拒绝          → 非零退出 + fail-closed 提示（不得降级为跳过）
#   B. 全部节点 NotReady            → 非零退出（空集不得判 PASS）
#   C. preprod NotReady + 旧镜像 + Pending 副本
#                                    → 0 退出；跳过 preprod；parity 不得误判为漂移
#   D. preprod 恢复 Ready 但镜像滞后 → 非零退出（恢复即刻重新纳入硬断言，版本撕裂必红）
#
# 注：场景 C 会走完脚本全流程（含 [4/7] 65s + [5/7] 30s 观察窗口），约 100s。
# ============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
VERIFY="${REPO_ROOT}/scripts/phase3-verify.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

FAILED=0
ok()  { echo "  [ok] $*"; }
bad() { echo "  [FAIL] $*"; FAILED=1; }

# ---------------------------------------------------------------------------
# 伪造 kubectl
#   $1 = 目标目录；$2 = 模式：forbidden | all-notready | preprod-down | preprod-lagging
#
# preprod-down    : preprod 节点 NotReady，其 Deployment 旧镜像 + 2 个 Pending 副本
# preprod-lagging : preprod 节点 Ready（模拟恢复），但 Deployment 仍是旧镜像
# ---------------------------------------------------------------------------
make_kubectl() {
  local dir="$1" mode="$2"
  mkdir -p "$dir"
  cat > "${dir}/kubectl" <<SHIM
#!/usr/bin/env bash
args="\$*"
MODE="${mode}"
CUR_IMG="registry.example/api@sha256:newnew"
OLD_IMG="registry.example/api@sha256:oldold"

node_ready() { # \$1 = node
  case "\$MODE" in
    all-notready) echo "False" ;;
    preprod-down) if [ "\$1" = "jobcopilot-preprod" ]; then echo "False"; else echo "True"; fi ;;
    *) echo "True" ;;
  esac
}

preprod_img() {
  if [ "\$MODE" = "preprod-down" ] || [ "\$MODE" = "preprod-lagging" ]; then echo "\$OLD_IMG"; else echo "\$CUR_IMG"; fi
}

if [ "\$MODE" = "forbidden" ]; then
  case "\$args" in
    *"get nodes"*|*"get node "*)
      echo 'Error from server (Forbidden): nodes is forbidden: User "system:serviceaccount:ponyllm:ci-deployer" cannot get resource "nodes" at the cluster scope' >&2
      exit 1
      ;;
  esac
fi

case "\$args" in
  *"get svc ponyllm-pod-service"*)              echo "10.43.0.1"; exit 0 ;;
  *"get deploy -l"*|*"get deploy  -l"*)         printf 'ponyllm-gateway-dev\nponyllm-gateway-preprod\nponyllm-gateway-proserver\nponyllm-gateway-tencent\n'; exit 0 ;;
  *"get nodes -o name"*)                        echo "node/devserver"; exit 0 ;;
esac

# 单节点读取
if [[ "\$args" == *"get node "* ]]; then
  node="\$(printf '%s' "\$args" | sed -E 's/.*get node ([^ ]+).*/\1/')"
  case "\$args" in
    *"-o name"*) echo "node/\$node"; exit 0 ;;
    *"conditions"*) node_ready "\$node"; exit 0 ;;
    *"unschedulable"*) echo ""; exit 0 ;;
    *"taints"*) echo ""; exit 0 ;;
  esac
  exit 0
fi

# 单 Deployment 读取
if [[ "\$args" == *"get deploy/ponyllm-gateway-"* ]] || [[ "\$args" == *"get deploy ponyllm-gateway-"* ]]; then
  d="\$(printf '%s' "\$args" | grep -oE 'ponyllm-gateway-[a-z]+' | head -1)"
  role="\${d#ponyllm-gateway-}"
  case "\$role" in
    dev) node="devserver" ;;
    preprod) node="jobcopilot-preprod" ;;
    proserver) node="proserver" ;;
    tencent) node="tencent" ;;
    *) node="\$role" ;;
  esac
  case "\$args" in
    *"nodeSelector.kubernetes"*) echo "\$node"; exit 0 ;;
    *"nodeSelector.ponyllm"*)    echo "\$role"; exit 0 ;;
    *"initContainers"*)          echo ""; exit 0 ;;
    *"serviceAccountName"*)      echo "ponyllm-gateway-sa"; exit 0 ;;
    *"runAsUser"*)               echo "10001"; exit 0 ;;
    *"PONYLLM_LOCK_DATABASE_URL"*) echo "ponyllm-lock-dsn"; exit 0 ;;
    *"PONYLLM_LOCK_SSLMODE"*)    echo "require"; exit 0 ;;
    *"PONYLLM_LOCK_CA_FILE"*)    echo "/etc/ponyllm-lock/ca.crt"; exit 0 ;;
    *"volumeMounts"*)            echo "lock-tls data"; exit 0 ;;
    *"readyReplicas"*)
      if [ "\$MODE" = "preprod-down" ] && [ "\$role" = "preprod" ]; then echo ""; else echo "2"; fi
      exit 0 ;;
    *"-o json")
      # 模板按角色只差 image：preprod 在两种故障模式下都是旧镜像
      img="\$CUR_IMG"
      [ "\$role" = "preprod" ] && img="\$(preprod_img)"
      printf '{"spec":{"template":{"spec":{"nodeSelector":{"kubernetes.io/hostname":"%s"},"containers":[{"name":"ponyllm","image":"%s"}]}}}}\n' "\$node" "\$img"
      exit 0 ;;
  esac
  exit 0
fi

# Pod 列表：preprod-down 时 preprod 有 2 个 Pending 副本（模拟失联节点的驱逐残留）
if [[ "\$args" == *"get po"* ]]; then
  if [ "\$MODE" = "preprod-down" ]; then
    rows='ponyllm-gateway-dev-a1	Running	devserver	dev
ponyllm-gateway-preprod-b2	Pending		preprod
ponyllm-gateway-preprod-c3	Pending		preprod
ponyllm-gateway-proserver-d4	Running	proserver	proserver
ponyllm-gateway-tencent-e5	Running	tencent	tencent'
  else
    rows='ponyllm-gateway-dev-a1	Running	devserver	dev
ponyllm-gateway-preprod-b2	Running	jobcopilot-preprod	preprod
ponyllm-gateway-proserver-d4	Running	proserver	proserver
ponyllm-gateway-tencent-e5	Running	tencent	tencent'
  fi
  case "\$args" in
    *"status.phase"*)
      # [2/7]：name / phase / nodeName / role 四列
      printf '%s\n' "\$rows"
      exit 0 ;;
    *"node-role"*)
      # p3_pods_available：name|role 或 ip|role
      if [[ "\$args" == *"podIP"* ]]; then
        printf '%s\n' "\$rows" | awk -F'\t' '{printf "10.0.0.%d\t%s\n", NR, \$4}'
      else
        printf '%s\n' "\$rows" | awk -F'\t' '{printf "%s\t%s\n", \$1, \$4}'
      fi
      exit 0 ;;
    *"podIP"*)
      printf '%s\n' "\$rows" | awk -F'\t' '{printf "10.0.0.%d\n", NR}'
      exit 0 ;;
    *)
      printf '%s\n' "\$rows" | awk -F'\t' '{printf "%s\t%s\t%s\n", \$1, \$2, \$3}'
      exit 0 ;;
  esac
fi

case "\$args" in
  *"auth can-i"*) echo "no"; exit 0 ;;
esac
echo ""
exit 0
SHIM
  chmod +x "${dir}/kubectl"
}

# 伪造 curl：/health → 200；/v1/telemetry/metrics → 稳定 HA 快照
make_curl() {
  local dir="$1"
  mkdir -p "$dir"
  cat > "${dir}/curl" <<'SHIM'
#!/usr/bin/env bash
args="$*"
want_code=0
case "$args" in *"-w %{http_code}"*|*"%{http_code}"*) want_code=1 ;; esac
url=""
for a in "$@"; do
  case "$a" in http://*|https://*) url="$a" ;; esac
done
if [ "$want_code" = "1" ]; then
  printf '200'
  exit 0
fi
case "$url" in
  */health) printf '{"status":"ok"}' ;;
  */v1/telemetry/metrics)
    printf '{"instance_id":"inst-fixed","ha_ops":{"config_reload_total":7,"refresh_lock_acquired_total":100,"refresh_lock_skipped_total":0,"refresh_lock_error_total":0}}'
    ;;
  */api/admin/overview) printf '{"config_version":1}' ;;
  *) printf '{}' ;;
esac
exit 0
SHIM
  chmod +x "${dir}/curl"
}

run_scenario() { # $1 = shimdir, rest = args
  local shim="$1"; shift
  PATH="${shim}:${PATH}" PONYLLM_ADMIN_TOKEN="fake-admin-token" \
    bash "$VERIFY" "$@" 2>&1
}

echo "== [test_phase3_node_availability] 节点可用性口径契约验证开始 =="

# ---------------------------------------------------------------------------
# A. nodes 读被 RBAC 拒绝 → 必须 fail-closed
# ---------------------------------------------------------------------------
echo "--> 场景 A: nodes 读取被 RBAC 拒绝（403 Forbidden）"
make_kubectl "$TMP/forbidden" forbidden
make_curl "$TMP/forbidden"

set +e
out_a="$(run_scenario "$TMP/forbidden" --skip-write-test)"; rc_a=$?
set -e

[ "$rc_a" -ne 0 ] && ok "非零退出 (rc=$rc_a)" || bad "以 0 退出（RBAC 403 被降级为跳过 → 空集假绿）"
printf '%s' "$out_a" | grep -q "RBAC 不足" && ok "打印 RBAC fail-closed 提示" || bad "未打印 RBAC fail-closed 提示"
printf '%s' "$out_a" | grep -q "phase3-verify PASS" && bad "在 RBAC 403 下仍报 PASS" || ok "未误报 PASS"

# ---------------------------------------------------------------------------
# B. 全部节点 NotReady → 空集必须硬失败
# ---------------------------------------------------------------------------
echo "--> 场景 B: 全部节点 NotReady（空集假绿防线）"
make_kubectl "$TMP/all-notready" all-notready
make_curl "$TMP/all-notready"

set +e
out_b="$(run_scenario "$TMP/all-notready" --skip-write-test)"; rc_b=$?
set -e

[ "$rc_b" -ne 0 ] && ok "非零退出 (rc=$rc_b)" || bad "全部节点不可用时以 0 退出（空集假绿）"
printf '%s' "$out_b" | grep -q "禁止判 PASS" && ok "打印空集 fail-closed 提示" || bad "未打印空集 fail-closed 提示"

# ---------------------------------------------------------------------------
# C. preprod NotReady（旧镜像 + Pending 副本）→ 跳过 preprod，其余仍硬断言，整体 PASS
# ---------------------------------------------------------------------------
echo "--> 场景 C: preprod 节点 NotReady + 旧镜像 + 2 个 Pending 副本（核心场景）"
make_kubectl "$TMP/preprod-down" preprod-down
make_curl "$TMP/preprod-down"

set +e
out_c="$(run_scenario "$TMP/preprod-down" --skip-write-test)"; rc_c=$?
set -e

[ "$rc_c" -eq 0 ] && ok "0 退出（其余 role 全量硬断言通过）" || {
  bad "非零退出 (rc=$rc_c)"; printf '%s\n' "$out_c" | tail -15; }
printf '%s' "$out_c" | grep -q "WARN \[role=preprod\]" && ok "打印 preprod 节点不可用 WARN" || bad "未打印 preprod 节点不可用 WARN"
printf '%s' "$out_c" | grep -q "parity 排除 role=preprod" && ok "[1/7] parity 排除掉线 role" || bad "[1/7] 未排除掉线 role"
printf '%s' "$out_c" | grep -q "diverge in pod template" && bad "[1/7] 仍因掉线节点的旧镜像判 parity 漂移" || ok "[1/7] 未误判 parity 漂移"
printf '%s' "$out_c" | grep -q "跳过 rollout status deploy/ponyllm-gateway-preprod" && ok "[2/7] 跳过掉线 role 的收敛断言" || bad "[2/7] 未跳过掉线 role"
printf '%s' "$out_c" | grep -q "gateway pod(s) not Running" && bad "[2/7] 仍因掉线节点 Pending 副本判失败" || ok "[2/7] 未因 Pending 副本判失败"
printf '%s' "$out_c" | grep -q "phase3-verify PASS (with SKIPPED" && ok "PASS 明示存在跳过项（不静默）" || bad "PASS 未明示跳过项"
printf '%s' "$out_c" | grep -q "role=preprod" && ok "PASS 行如实记录被跳过的 role" || bad "PASS 行未记录被跳过的 role"

# ---------------------------------------------------------------------------
# D. preprod 恢复 Ready 但镜像滞后 → 恢复即刻重新纳入硬断言，parity 必须红
# ---------------------------------------------------------------------------
echo "--> 场景 D: preprod 恢复 Ready 但镜像仍是旧 digest（版本撕裂必红）"
make_kubectl "$TMP/preprod-lagging" preprod-lagging
make_curl "$TMP/preprod-lagging"

set +e
out_d="$(run_scenario "$TMP/preprod-lagging" --skip-write-test)"; rc_d=$?
set -e

[ "$rc_d" -ne 0 ] && ok "非零退出 (rc=$rc_d)" || bad "节点恢复后仍放行旧镜像（版本撕裂被静默通过）"
printf '%s' "$out_d" | grep -q "diverge in pod template" && ok "parity 判红并指名漂移" || bad "未判 parity 漂移"
printf '%s' "$out_d" | grep -q "WARN \[role=preprod\]" && bad "节点已 Ready 却仍被跳过（豁免未随状态失效）" || ok "豁免随节点恢复自动失效"

echo "============================================================"
if [ "$FAILED" -eq 0 ]; then
  echo "PASS: 节点可用性口径全部通过（RBAC 硬失败 / 空集硬失败 / 掉线跳过 / 恢复即收紧）"
  exit 0
fi
echo "FAIL: 节点可用性口径存在失败断言"
exit 1
