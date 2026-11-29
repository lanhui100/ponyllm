# Agent Note: 按 Google 官方模型页对齐 gemini 六个模型的参数与模态，并清掉 carbon/neon 的死回环 proxy

Status: implemented

## Problem

2026-11-29 首轮修复（`.agents/notes/implemented/bug-fix/2026-11-29-gemini-hydrogen-proxy-and-model-prune.md`）
只清了 `gemini-4-hydrogen` 的模型级 proxy，把 `gemini-4-carbon` / `gemini-4-neon` 留着「上游 429、
改动收益不可测」；同时整轮没有任何一条记录核对过参数是否与 Google 官方模型页一致。于是 live 配置
（config_version 539）留下一组互相矛盾的数字：

```toml
# 出处：kubectl -n ponyllm get secret ponyllm-live-config | base64 -d，2026-11-29
name = "gemini-4-neon"      # context 1m（小写）/ max_output 16K / text,image,video,audio
name = "gemini-4-carbon"    # context 256k / max_output 16K / text,image / thinking off
name = "gemini-nano-banana-2.1"  # 256k / 16K / 只有 text,image 输入 / output_types = ["text"]
name = "gemini-3.8-live"    # 256k / 16K / text,image / thinking off→high
name = "gemini-4-hydrogen"  # thinking_max = high（但官方支持 xhigh）
name = "gemini-3.8-flash"   # 无 thinking 字段 → 被 `gemini-3` 前缀推断成 Off→Max
```

这些值既与上游 `GET /v1beta/models/<model>` 的自报元数据不一致，也与官方模型页不一致，
后果按模型分三种：

1. **声明过大**：`nano-banana-2.1` / `3.8-live` 声明 256K 上下文，上游元数据分别是 65536 / 131072；
   `max_output` 声明 16K 而官方 32K/64K —— 网关用 `max_output` 做 `max_output_tokens` 的 clamp
   （`crates/ponyllm-core/src/pool/strategy.rs:166-199`），声明偏差直接变成钳制错误。
2. **声明过小/缺项**：`neon`/`carbon` 缺 `file`(PDF) 输入而官方明确支持；`carbon` 被钉成
   `thinking off`，而官方档位是 low/medium(默认)/high —— 默认档写错等于把模型降级成非推理模型。
3. **模型根本不可用而配置不说**：`gemini-3.8-live` 的 `supportedGenerationMethods` 只有
   `bidiGenerateContent`，本网关的 gemini 协议走 HTTP `generateContent`，实测：

   ```
   POST /v1beta/models/gemini-3.8-live:generateContent  ->  HTTP 400 INVALID_ARGUMENT
   "models/gemini-3.8-live only supports real-time bidirectional streaming via WebSocket
    (bidiGenerateContent). Please use the Gemini Live API ... instead of generateContent."
   ```

   即配置在、`models` 里在、调用必然 400。

另有两条实测事实需要一并写进记录，否则「503 是谁的问题」会被反复误判：

- **503 high demand 是模型级、不是 key 级**：同一轮对照里两把 key 同时 503、下一轮同时 200
  （`g1 503 / k43 503`、`g1 200 / k43 200` 成对出现），换 key 买不到可用性。
- **免费层日配额 `limit: 20` 是按「项目+模型」记的**，`neon` / `carbon` / `nano-banana-2.1`
  的 429 body 直接给 `limit: 0` —— 这三个模型在免费层没有配额，参数改对了也仍然 429。

## Decision

1. **六个模型的参数一律以上游 `GET /v1beta/models/<id>` 与官方模型页的交叉一致值为准**，
   按官方页校正后经 Admin API（`PUT /api/admin/models/<name>`，带 `If-Match: <config_version>`）
   写回 live，config_version 539 → 546：

   | 模型 | context | max_output | input_types | output_types | thinking default→max |
   |---|---|---|---|---|---|
   | gemini-4-hydrogen | 1M | 64K | text,image,audio,video,file | text | high→**max**(xhigh) |
   | gemini-3.8-flash | 1M | 64K | text,image,audio,video,file | text | **medium**→**high** |
   | gemini-4-neon | 1M | 64K | text,image,audio,video,**file** | text | high→max |
   | gemini-4-carbon | **1M** | **32K** | text,image,**audio,video,file** | text | **medium**→**high** |
   | gemini-nano-banana-2.1 | **64K** | **64K** | text,image,**video,file** | text,**image** | **medium**→high |
   | gemini-3.8-live | **128K** | 64K | text,image,**audio** | text,**audio** | **off**→off（官方不接受 thinkingLevel） |

   `carbon` 的 `max_output` 取 32K 而非官方页写的 64K：上游元数据 `outputTokenLimit = 32768`
   是硬上限，声明大于它会诱导客户端请求被上游拒。`nano-banana-2.1` 同理取上游硬上限
   `outputTokenLimit = 65536`（= 64K）；早前草稿写成 32K 与上游自报值不符，已回读纠正。
2. **`gemini-4-carbon` / `gemini-4-neon` 的模型级 `proxy` 清空**（Admin API 传 `proxy: ""`，
   归一化为 `None` = 继承 provider 级 pproxy），与首轮 hydrogen 的处理同口径。清空后
   `grep -n "127.0.0.1:8899" live-after.toml` 无输出。
3. **不改 key 的 priority / weight**。理由见 `## Alternatives considered`：当前
   `[providers.gemini] strategy = "priority"`，`crates/ponyllm-core/src/pool/pool.rs:370-375`
   的 Priority 分支只按 `priority` 排序取第一个，`weight` 在这个策略下**完全不参与选择**；
   在 priority 下改 weight 是改一个不被读的字段，不能降低 503。
4. **`deploy/ponyllm-config.example.toml` 同步**：gemini 段补齐 4 个模型条目与 `models` 列表，
   `3.8-flash` 显式写 `thinking_default = "medium"`（否则 `gemini-3` 前缀推断会把默认档写成 low），
   并在段内写明「免费层 limit: 0 / 3.8-live 仅 bidi」这两条可用性事实。
5. `gemini-3.8-live` **保留在配置里但明确标注为不可用**：它的参数（128K/64K、text+image+audio 输入、
   text+audio 输出）是官方事实，留下是为了将来接 Live 通道时参数已就位；不作为「当前可用模型」。
   下线动作（从 `models` 摘掉）需与 Live 通道建设一并决定，本轮不做。

生效证据（2026-11-29，config_version 548 → 554，逐条 `PUT` 均 HTTP 200）：
4 个角色（dev/preprod/proserver/tencent，共 7 Pod）均在 ~2s 内打印
`Gateway configuration reloaded. Active providers: [... "gemini" ...]`，无重启；
`GET /api/admin/models` 回读 6 个模型的 context / 模态 / thinking 与上表逐项一致；
`kubectl get secret ponyllm-live-config` 落盘 `config_version = 554`，
`grep -n "127.0.0.1:8899"` 与 `grep -n "3\.6-flash\|3\.1-flash-lite"` 均无输出。

可用性实测（同一时刻，属配额事实而非配置）：

| 探测 | 结果 |
|---|---|
| 公网 `POST /v1/chat/completions` `gemini-4-hydrogen` | **90s 无响应**（客户端 `curl: (28)`） |
| 直连上游 `gemini-4-hydrogen:generateContent` / key `gemini-1` | 429 `limit: 20`（当日配额已耗尽，冷却至 07:59Z） |
| 直连上游 `gemini-4-hydrogen:generateContent` / key `key-0043` | 40s 无响应（上游挂住） |
| 公网 `POST /v1/chat/completions` `gemini-3.8-flash` | 429 `limit: 20`（retry in 3h15m） |

结论：hydrogen 的「挂死」在**直连上游、绕开网关**时同样复现（key-0043 40s 无响应），
说明当前失败来自上游/额度，而不是配置或代理；当日早间同一入口曾 200（6.58s）。
配额与上游抖动无法用配置修，故本轮不把「hydrogen 可用」列为达成项。

## Alternatives considered

- **给「高频 503 的 key」降 weight（如 gemini-1:10 / key-0043:5 或反之）**：落选，两个理由都是机械可查的。
  其一，`strategy = "priority"` 下 `weight` 不参与选择（`pool.rs:370-375` 只读 `priority`），
  改它不会有任何行为变化；其二，503 实测是模型级抖动——同一轮「g1 503 + k43 503」成对出现，
  下一轮又「g1 200 + k43 200」成对出现，降权只会把同一批 503 换个 key 承担。
  真要让权重生效必须改 `weighted_round_robin`，但那同时会打散 prompt-cache 亲和、把粘滞主备换成轮询，
  换来的不是可用性而是把 503 分摊到两把 key —— 收益为负。
- **把 key 拆成 weighted_round_robin + 双 key 等权以「叠加免费额度」**：落选。免费层配额是按
  「Google Cloud 项目 + 模型」记的，不是按 key；3.8-flash 两把 key 同一时刻都返回
  `limit: 20` 已足以说明它们共享同一个日桶（首轮收据也记过「同项目多把 API key 不叠加」）。
  加 key 不增加配额，只增加被 503 命中的次数。
- **给 `3.8-flash` / `hydrogen` 配模型级 `rate_limits`（如 rpm=20、window=86400）来「防烧穿」**：
  可行性存在（`AdminRateLimits` 有 `rpm/tpm/window_secs/concurrency`，`PUT /api/admin/models/{name}`
  支持 `Some(Some(..))` 写入），但本轮落选：设成 86400 秒窗口的 rpm=20 等于把「上游 429」换成
  「网关本地 20 次后 503」，语义没变好，却让上游 resetTime 这个真实信号被本地估算掩盖。
  要做得对，应当按上游 429 body 的 `resetTime` 校准窗口——那是独立的一次变更。
- **`carbon` 的 `max_output` 按官方页写 64K**：落选。上游 `GET /v1beta/models/gemini-4-carbon`
  自报 `outputTokenLimit = 32768`；官方页的 64K 是「默认同步上限/长解码」的叙述值。
  网关该字段用于 clamp 客户端 `max_output_tokens`，写 64K 会让 32K~64K 的请求打到上游再被拒，
  错误从「本地诚实拒绝」退化成「上游 400」。
- **把 `gemini-3.8-live` 直接从 `models` 摘掉**：本轮不做。它当前是「配了但必然 400」，
  摘掉同样「不可用」但会让未来接 Live 通道时从零补参数；保留 + 显式标注的净成本更低，
  且下线与 Live 通道是同一个决策，不该拆成两次。

## Consequences

- 六个模型的 `context_window` / `max_output` / 模态 / thinking 档位与 Google 官方一致；
  `PUT` 之后 `GET /api/admin/models` 与 `deploy/ponyllm-config.example.toml` 逐项同形，示例不再漂移。
- `gemini-4-hydrogen` `thinking_max = max` 使 `reasoning_effort: "max"` 真正映射到上游 `xhigh`
  （`crates/ponyllm-protocol/src/translator/gemini.rs:75-85` 的 `is_hydrogen` 特判）；
  在此之前 live 配的是 `high`，Max 请求被悄悄降成 high。
- `gemini-3.8-flash` 的默认 thinking 从「推断为 Off（发 low + includeThoughts:false）」
  变成显式 `medium`：请求省略 reasoning_effort 时不再强制降档。这是一次**行为变更**，
  消耗的 thinking token 会上升，属官方默认值对齐的代价。
- **可用性没有实质改善**（本轮不含该目标）：`neon` / `carbon` / `nano-banana-2.1` 在免费层
  仍是 `limit: 0` 的 429，`3.8-live` 仍是必然 400；`hydrogen` / `3.8-flash` 仍受
  「20 次/日/项目/模型 + 503 high demand」双重限制。参数正确只保证「错误不再被配置错误掩盖」。
- `weight` 在 `strategy = "priority"` 下仍是无效字段。要按权重调度必须先把该 provider
  切到 `weighted_round_robin` —— 那是路由语义变更，需单独决策。
