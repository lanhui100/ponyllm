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
- **顺手删掉全部 provider 内部测试模型（`probe-exfil-*` 等 41 条）**：本轮只按用户明确指令
  处理了 `vercel` 一家（见下一条），其余上游的同类残留未动。
- **`vercel` 只留 `convaiinnovations/laya`（第二批，用户追加指令）**：原 `vercel` 有 41 个模型，
  除 `convaiinnovations/laya` 外的 40 个全是 SSRF/egress 验证残留——它们的 `model_configs`
  逐条指向 `httpbin.org`、`example.com`、`rbndr.us`、`1.1.1.1:4000`、`nip.io`、`pproxy-host`
  等靶点，正是这批条目让 `vercel` 成为 SSRF 面。按用户指令删掉 40 个（含
  `convaiinnovations/laya-free` 及其 `systemone` 声明），`vercel` 现只剩
  `convaiinnovations/laya`，`model_configs` 清空。
  `/v1/models` 里仍能看到 `vercel/laya` 与 `vercel/laya-free`，那是
  `crates/ponyllm-core/src/endpoints.rs::model_aliases` 为 `convaiinnovations/laya` 生成的
  客户端别名，不是独立模型。
- **先清 C 类再评估 A 类**：A 类是安全验收残留，留着等于把 SSRF 靶点长期挂在生产网关上，
  风险高于 C 类，必须同批处理。否决分批。
- **删掉最后两个探针模型（第三批，用户追加指令）**：`magpie/probe-exfil-mg1` 与
  `workbuddy/probe-exfil-wb1` 是安全验收遗留的 exfil 探针模型。二者都不是所在 provider 的
  `default_model`（`magpie` 是 `kimi/k3.1-pro`、`workbuddy` 是 `deepseek-v4.1-flash`），
  删掉不触发默认模型重指派；配置文件与仓库脚本均无其他引用。至此 `/v1/models` 里不再有
  任何 `probe-exfil` 条目。

## Consequences

- 网关 provider 数 549 → 7；`/v1/models` 1087 → 28 条（第三批探针模型删除后），
  远低于客户端 1000 条截断线，「整族被截断」的触发条件消失（客户端侧的家族轮转修复仍保留，
  作为纵深防御）。
- `config_version` 由 6011 推进到 6595（542 次 provider 删除 + 40 次 vercel 模型删除
  + 2 次探针模型删除 + 少量其他写入）。配置文件体积 390772 → 约 17KB。
- 实测保留上游可用性：`workbuddy/deepseek-v4.1-flash`、`workbuddy/minimax-m4`、
  `deepseek-free`、`magpie/kimi/k3.1-pro`、`sense/deepseek-flash` 均 200；
  `sense/kimi-k3`、`sense/deepseek-v4.1-flash`、`gemini/gemini-3.8-flash` 返回上游失败
  ——**与本次清理无关**：遥测记录显示 `sense/*` 的 429 从 14:14（清理前 20 分钟）就已持续，
  `gemini` 是 key 网络超时。这些属于上游配额/网络问题。
- `vercel/convaiinnovations/laya` 走 `chat/completions` 会返回
  `Systemone protocol cannot be served by chat endpoint`：该模型声明 `protocol = "systemone"`，
  只能经 `/v1/systemone` 调用。这是既有协议约束，非清理引入。
- 回滚路径：`.tmp/gwbackup/` 下三份完整 secret 快照——`live-config-secret.yaml`（provider
  清理前）、`live-config-secret-before-vercel-prune.yaml`（vercel 剪枝前）、
  `live-config-secret-before-probe-prune.yaml`（探针模型删除前），均可用
  `kubectl apply -f` 恢复；但恢复会连同测试条目一起回来，仅在确有遗漏时使用。
- 全部清理完成后 `/v1/models` 不再包含任何 `probe-exfil`、`p83*`、`i57*`、`t4000_*`、
  `t80_*`、`u0..u5` 条目。
