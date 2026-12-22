---
name: ponyllm-gateway-ops
description: |
  ponyllm 网关运维授权 skill：通过浏览器授权链接获取最小权限临时凭证，管理聚合模型组（添加/排序/清理模型），并在网关中添加 Provider 与模型。

  何时用（触发条件）：
  - 授权："给 skill 授权操作 ponyllm"、"生成授权链接"
  - 聚合模型组："把 provider/model 加到聚合模型组"、"调整聚合模型顺序"、"从聚合模型中清理某模型"
  - 网关扩展："在 ponyllm 添加一个 provider"、"给指定 provider 新增模型"
---

# ponyllm-gateway-ops — 授权链接 + 聚合模型组 / Provider / 模型管理

所有写操作走网关 Admin API，凭证通过浏览器授权链接签发并落盘为 `0600` 权限文件（默认 `~/.config/ponyllm/skill-token.json`），绝不要求用户手工粘贴全权 admin key。

## 前置

- 网关已启动（默认 `http://127.0.0.1:8080`，可通过 `--gw` 或 `PONYLLM_GW` 指定）。
- 写操作要求网关开启 `admin_write_enabled = true`。
- 脚本入口（下记 `<CLI>` = `skills/ponyllm-gateway-ops/scripts/gateway_ops.py`）：零第三方依赖，仅用 Python 3 标准库。

## 最小权限作用域（Skill Scopes）

授权链接默认请求以下 3 项最小写权限（管理员可在网页确认页进一步收窄）：

- `aggregate_models:write`：读写聚合模型组（添加、排序、移除模型）
- `providers:write`：查看并在网关中添加/更新 Provider
- `models:write`：查看并在网关中添加/更新模型

该凭证**无法**访问用户管理、网关密钥签发、密钥轮换、删除 Provider/模型或审批其他 Skill 授权，且带过期时间并可在控制台随时吊销。

## 程序步骤

### 步骤 1——通过授权链接获取凭证

```bash
python3 <CLI> --gw <GW> auth \
  --scopes aggregate_models:write,providers:write,models:write \
  --ttl 604800
```

- 脚本输出浏览器链接 `<GW>/skill-auth?session=<id>` 并开始轮询。
- 管理员打开链接，确认权限范围后点击「批准授权」。
- 脚本一次性领回受限凭证并保存至 `~/.config/ponyllm/skill-token.json`（`0600`），仅打印脱敏后的 key 与 `key_id`。

### 步骤 2——管理聚合模型组（添加 / 排序 / 清理）

```bash
# 查看现有聚合模型组
python3 <CLI> --gw <GW> aggregate list --json

# 将指定 provider/model 加入聚合模型组（可指定 --position 与 --create）
python3 <CLI> --gw <GW> aggregate add \
  --group smart-free --target opencode-zen/step-5-preview-free --position 0 --create

# 调整排序（方式一：指定单个模型移动到新位置）
python3 <CLI> --gw <GW> aggregate reorder \
  --group smart-free --target opencode-zen/step-5-preview-free --position 1

# 调整排序（方式二：给完整有序列表，强制精确置换防误删）
python3 <CLI> --gw <GW> aggregate reorder \
  --group smart-free --order opencode-zen/a,acme/b

# 从聚合模型组中清理某个模型（若为最后一条，需显式加 --delete-empty-group）
python3 <CLI> --gw <GW> aggregate remove \
  --group smart-free --target opencode-zen/step-5-preview-free
```

### 步骤 3——在网关中添加 Provider 与模型

```bash
# 添加 Provider（支持 --dry-run 预览）
python3 <CLI> --gw <GW> provider add \
  --name acme-llm \
  --base-url https://api.acme.example/v1 \
  --default-model acme-chat-1 \
  --protocol chat

# 添加模型到指定 Provider
python3 <CLI> --gw <GW> model add \
  --provider acme-llm \
  --name acme-chat-2 \
  --tier S \
  --context-window 128K \
  --max-output 16K \
  --protocol chat \
  --pricing-mode uniform
```

## 验证与报告

- 运行 `python3 -m unittest tests/acceptance/gateway_ops_skill_test.py` 验证 CLI 全链路（授权轮询、聚合组增排删、添加 Provider/模型、dry-run 与错误处理）。
- 任何写操作先用 `--dry-run` 检查 payload，再执行真实写入；输出中报告变更前后的 `config_version` 与最终列表。
