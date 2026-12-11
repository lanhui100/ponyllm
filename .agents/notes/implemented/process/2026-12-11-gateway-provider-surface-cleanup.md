# Agent Note: 网关 provider 面清理（删除 542 个测试/变体条目）

Status: implemented

## Problem

生产网关 `tokens.ponyjob.top` 的 live 配置（k8s secret `ponyllm-live-config` 的
`ponyllm.toml`）在 2026-12-11 已累积 **549 个 provider**，其中真实业务上游只有 7 个。
`config_version` 已被 admin API 写到 6011，说明这份配置长期被写入且从未清理。

成因是三股残留叠加：

1. **安全验收残留**：56 个 provider 的上游指向 SSRF 靶点（`httpbin.org`、`example.com`、
   `01010101.0a08b860.rbndr.us` 等），名字形如 `owp1`、`pp83g2`、`w59704`，是 SSRF / egress
   守卫验证时建的临时条目，验收后未删。
2. **自动生成变体**：486 个随机名 provider（`i62370`、`hp764n0ln5`、`Rl39m4`、`t8080` …）
   指向内网 magpie / workbuddy 镜像端口的各条路径，多数带 `models = ["m", ...]` 占位模型。
3. **provider 内部测试模型**：真实上游（`vercel`、`workbuddy`、`magpie`）下也挂着
   `probe-exfil-*`、`p83*`、`i57*`、`t4000_*`、`t80_*`、`u0..u5` 等探针/测试模型。

直接后果在 `GET /v1/models`：返回 1087 条，超过客户端 `MODEL_CATALOG_LIMIT=1000` 的截断线，
触发 `pony-agent` 侧「按字典序截断丢整族」的缺陷（见
`2026-12-11-model-catalog-truncation-drops-provider-family`），使 `workbuddy/*` 从用户
注册表消失、默认模型静默回落到同名异源模型。

## Decision

1. 按「上游是否真实业务地址」分三类（A 探针靶点 56 / B 真实上游 7 / C 疑似自动生成 486），
   本次删除 **A + C 共 542 个**（先试删 `owp1` 验证通道，再批量删 541 个），
   走官方 `DELETE /api/admin/providers/{name}`（带 `If-Match: *`），逐个串行、失败重试 3 次。
2. 保留 `deepseek` / `gemini` / `magpie` / `ppx` / `sense` / `vercel` / `workbuddy` 七个真实上游。
3. 删除前完成三件事：备份 `ponyllm-live-config` 与 `ponyllm-config` 两个 secret 的完整 YAML；
   扫描非 `[providers.*]` 段（`gateway.aggregate_models` / `auto_models` / `gateway.users` /
   `gateway-keys`）确认无任何目标 provider 引用；确认仓库内脚本与 CI 未引用这些名字。
4. 清理后把本地 `~/.config/pony-agent/providers.json` 的 ponyllm 条目按网关现况对齐
   （1005 → 33），保证本地不再持有已删除的模型。

## Alternatives considered

- **直接编辑 secret 里的 toml 再滚动重启**：绕过 admin API 会让 `config_version` 与内存态
  失去一致性，且需要重启三个 gateway Deployment（dev/preprod/proserver/tencent）才能生效；
  admin 删除接口本身会同步 `state.config` / pools / egress_pools / stream_proj /
  connectivity_sampler，热生效无中断。否决。
- **只删 A 类（探针靶点）**：C 类 486 个才是把 `/v1/models` 撑到 1087 条的元凶，
  只删 A 类仍会超过客户端 1000 条截断线，用户侧症状不消失。否决。
- **保留 C 类但调高客户端上限**：把截断线往后推只是延迟复发，且注册表体积与面板渲染都会
  继续被拖着走（`providers.json` 已到 825KB）。否决。
- **顺手删掉 provider 内部测试模型（`probe-exfil-*` / `p83*` 等 41 条）**：它们不撑爆目录
  （删完只剩 70 条），且属于各上游的模型级配置，牵动 `model_configs` / `default_model`
  重指派语义，与本轮「清 provider 面」是两件事。本轮不动，留作后续单独议题。
- **先清 C 类再评估 A 类**：A 类是安全验收残留，留着等于把 SSRF 靶点长期挂在生产网关上，
  风险高于 C 类，必须同批处理。否决分批。

## Consequences

- 网关 provider 数 549 → 7；`/v1/models` 1087 → 70 条，远低于客户端 1000 条截断线，
  「整族被截断」的触发条件消失（客户端侧的家族轮转修复仍保留，作为纵深防御）。
- `config_version` 由 6011 推进到 6553（542 次写入 + 少量其他写入）。
- 实测保留上游可用性：`workbuddy/deepseek-v4.1-flash`、`deepseek-free`、
  `magpie/kimi/k3.1-pro`、`sense/deepseek-flash` 均 200；
  `sense/kimi-k3`、`sense/deepseek-v4.1-flash`、`vercel/laya*`、`gemini/gemini-3.8-flash`
  返回上游失败——**与本次清理无关**：遥测记录显示 `sense/*` 的 429 从 14:14（清理前 20 分钟）
  就已持续，`gemini` 是 key 网络超时，`vercel` 上游 5xx。这些属于上游配额/网络问题。
- 回滚路径：`.tmp/gwbackup/live-config-secret.yaml` 是删除前的完整 secret，可用
  `kubectl apply -f` 恢复；但恢复会连同 542 个测试条目一起回来，仅在确有遗漏时使用。
- 未覆盖：41 个 provider 内部测试模型仍在（见 Alternatives），`/v1/models` 里仍可见
  `vercel/p83*`、`workbuddy/probe-exfil-wb1` 这类条目。
