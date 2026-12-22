#!/usr/bin/env bash
set -euo pipefail

SKILL_NAME="ponyllm-gateway-ops"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET_DIR="${1:-${HOME}/.agents/skills/${SKILL_NAME}}"

mkdir -p "${TARGET_DIR}/scripts"
cp "${SCRIPT_DIR}/SKILL.md" "${TARGET_DIR}/SKILL.md"
cp "${SCRIPT_DIR}/scripts/gateway_ops.py" "${TARGET_DIR}/scripts/gateway_ops.py"
chmod +x "${TARGET_DIR}/scripts/gateway_ops.py"

echo "Installed ${SKILL_NAME} to ${TARGET_DIR}"
