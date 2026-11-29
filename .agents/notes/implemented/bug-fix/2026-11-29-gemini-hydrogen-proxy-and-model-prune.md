# Agent Note: 修复 gemini-4-hydrogen 不可用（死回环代理）并下线 3.6-flash / 3.1-flash-lite

Status: implemented

## Problem

生产与 dev 网关对 `gemini-4-hydrogen` 的请求长期失败，表现为两种互斥症状：

1. **秒级 503**（latency 0~9ms）：`Network error with key-0043: error sending request for
   url (https://generativelanguage.googleapis.com/v1beta/models/gemini-4-hydrogen:generateContent)`；
2. **长时间挂死**（60~90s 无响应，客户端 `curl: (28)`）：请求停在连接阶段，
   网关侧只有 `tower_http` 的 `on_request`，没有 `on_response`。

配置侧线索（Secret `ponyllm-live-config`，config_version 537）：

```toml
[providers.gemini]
proxy = "http://user:***@pproxy-host:8899"     # provider 级：Pod 内可达

[[providers.gemini.model_configs]]
name = "gemini-4-hydrogen"
proxy = "http://127.0.0.1:8899"                 # 模型级：Pod 内【无】该监听
```

`GatewayConfig::effective_proxy_url_for` 的优先级是
**模型级 > provider 级 > gateway 默认**（`crates/ponyllm-server/src/state.rs:1000-1027`），
所以模型级这一行把 provider 级那个能用的 pproxy 出口整段覆盖掉了。
而网关 Pod 是非 hostNetwork 的单容器 Pod（`kubectl get pod -o jsonpath='{.spec.hostNetwork}'`
为空，容器只有 `ponyllm` 一个），Pod 内 `127.0.0.1:8899` 没有任何监听
（`/proc/net/tcp` 无 `:22C3`）—— 该地址是**开发机宿主的 pproxy 回环口**，
被误写进集群配置。同一问题还命中 `gemini-4-carbon`、`gemini-4-neon`。

上游侧同一时段对照（经 `pproxy-host` 直连 `generativelanguage.googleapis.com`）：
`gemini-4-hydrogen` 与 `gemini-3.8-flash` 都存在**单 key 503 high demand / 另一 key 200** 的
双 key 差异，因此「全部候选耗尽」既有代理配置错误、也有上游真实抖动，
但代理错误会让抖动变成**必然失败**（连不上 = 不会重试到好 key）。

另有一项使用方要求：`gemini-3.6-flash` 与 `gemini-3.1-flash-lite` 不再需要，
不应出现在模型列表，也不应作为任何模型的 fallback。

## Decision

1. **模型级 `proxy` 必须写在网关进程内可达的地址**。`gemini-4-hydrogen` 的
   `proxy = "http://127.0.0.1:8899"` 被清空（Admin API `PUT /api/admin/models/gemini-4-hydrogen`
   的 `proxy: ""` 归一化为 `None`，语义为「继承 provider」），改为走 provider 级
   `proxy = http://user:***@pproxy-host:8899`。
2. **`gemini-3.6-flash` 与 `gemini-3.1-flash-lite` 下线**：从 `[providers.gemini].models`
   移除，并从 `gemini-4-hydrogen` / `gemini-3.8-flash` 的 `fallbacks` 中移除。
   现状：`models = [gemini-4-hydrogen, gemini-3.8-flash, gemini-4-neon, gemini-4-carbon,
   gemini-nano-banana-2.1, gemini-3.8-live]`；hydrogen 的 fallback 仅剩 `gemini-3.8-flash`，
   3.8-flash 的 `fallbacks` 为空（上游两条链路都在抖，链到同一 family 无增益）。
3. **仓库示例配置同步**：`deploy/ponyllm-config.example.toml` 的 gemini 段删除两个模型条目
   及其 fallback 引用，并在段首写明「模型级 proxy 只能写网关进程内可达地址」的约束，
   防止下一次照抄回环地址。
4. **live 配置通过 Admin API 写回**（带 `If-Match: <config_version>`），不手改 Secret；
   写入后 4 个角色（dev / preprod / proserver / tencent）均在 ~0.5s 内打印
   `Gateway configuration reloaded. Active providers: [... "gemini" ...]`，无重启。

生效证据（2026-11-29 02:35Z 写入 config_version 537→539）：

- 公网 `https://tokens.ponyjob.top/v1/chat/completions` `gemini-4-hydrogen`
  连续两次 **HTTP 200**，`content="OK"`，5.4~5.5s（含 reasoning tokens）；
- 同一入口 `gemini-3.8-flash` 仍间歇 503/挂死 —— 属上游 high demand，
  与本次配置修复无关（直连上游两把 key 同现象）。

## Alternatives considered

- **把 `127.0.0.1:8899` 改成 `pproxy-host:8899`（保留模型级 proxy）**：
  可行但把「同一 provider 内所有模型走同一出口」的既有设计拆成两处维护点；
  provider 级已配置同一出口，模型级留空即可，少一处漂移面。
- **在网关 Pod 内起 pproxy sidecar / 改 hostNetwork，让 `127.0.0.1:8899` 成立**：
  为一个配置错误引入新的进程与网络面（sidecar 生命周期、出口 IP 记账、NetworkPolicy），
  爆炸半径远大于改一行配置；且会掩盖「回环地址被误抄进集群配置」这类错误的可发现性。
- **只删模型级 proxy，保留 3.6-flash / 3.1-flash-lite**：使用方明确表示不需要这两个模型，
  留着会让 `/v1/models` 与 fallback 链继续暴露无人使用的入口，并且每次失败都多消耗
  一次免费层额度（20 次/日/模型）。
- **把 fallback 链扩到其它 family（如 gemini-4-carbon / neon）**：两者当前上游均返回
  429 配额耗尽，链上去只会把失败延后，不产生可用性。

## Consequences

- `gemini-4-hydrogen` 在网关侧恢复可用；失败时错误信息回到真实上游语义
  （503 high demand / 429 配额），不再被连接层错误掩盖。
- `gemini-4-carbon` / `gemini-4-neon` 当时仍带 `proxy = "http://127.0.0.1:8899"`，
  本次未改动 —— 它们当前上游 429 配额耗尽，改动收益不可测；条件见下节。
  **后续（同日）已处理**：两条模型级 proxy 已清空，六个模型的参数一并按官方页对齐，
  见 `.agents/notes/implemented/bug-fix/2026-11-29-gemini-model-param-alignment.md`。
- 免费层每模型 20 次/日仍是硬约束；`gemini-3.8-flash` 的可用性取决于上游 demand，
  与配置无关。
- 单 key 差异（`key-0043` 频繁 503、`gemini-1` 常态 200）当时被记为「key 优先级/权重值得
  复核」。后续实测修正：`strategy = "priority"` 下 `weight` 不参与选择
  （`pool.rs:370-375` 只读 `priority`），且 503 是模型级抖动、两把 key 成对出现，
  故不改 key 权重。详见同日 param-alignment 记录的 `## Alternatives considered`。

## Reintroduction conditions

把 `gemini-3.6-flash` / `gemini-3.1-flash-lite` 接回 `models` 或某条 `fallbacks` 的条件（全部满足）：

1. 使用方明确要求恢复这两个模型（当前诉求是「不需要」，非「暂时不用」）；
2. 上游 `GET /v1beta/models` 仍返回该模型名，且经 `pproxy-host` 直连
   `:generateContent` 得到 200（不是 404/429）；
3. 同一次变更里同步更新 `deploy/ponyllm-config.example.toml` 与本条记录的 Status，
   避免示例与 live 再次漂移。

`gemini-4-carbon` / `gemini-4-neon` 的模型级 `proxy` 处理条件：

1. 上游这两条模型的配额恢复（不再是 429 `GenerateRequestsPerDayPerProjectPerModel`）；
2. 届时用 `PUT /api/admin/models/{name}` 传 `proxy: ""` 清掉回环地址，
   再实测一次 200 —— 不要把「上游能通」当成「代理配置正确」。

## Removed surface

删除的配置面（非代码面）与检索收据，用于证明没有其它生产消费者仍引用这两个模型：

```console
$ grep -rn "3\.6-flash\|3\.1-flash-lite" deploy/ponyllm-config.example.toml
200:# 2026-11-29：按使用方要求下线 `gemini-3.6-flash` / `gemini-3.1-flash-lite`
$ grep -n "3\.6-flash\|3\.1-flash-lite" /tmp/live-after.toml    # config_version 539
(无输出)
```

代码侧仍保留这两个模型名的地方只有测试夹具
（`crates/ponyllm-protocol/tests/gemini_translator_tests.rs` 用 `gemini-3.6-flash`
作为**任意模型名占位**验证翻译器，与线上模型清单无关），不构成消费者。
