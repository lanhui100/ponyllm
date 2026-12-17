# Agent Note: 借鉴 magpie 落地高可用与路由策略 P0/P1 优化

Status: implemented

## Problem

对比开源网关 `yetone/magpie` 与 `ponyllm` 在路由策略与高可用容错层面的核心实现，发现八项关键短板（P0 四项 + P1 四项）：

1. **P0-1 运行时冷却/禁用/配额组状态重启丢失**：重启后已被冷却或封禁的 Key 立刻恢复 `Active`，引发重复 429/403 雪崩。
2. **P0-2 远期重置 429 缺少客户端止损头与 `/v1/responses` 语义**：当上游配额重置时间 >300s 时未返回 `X-Should-Retry: false`，且 `/v1/responses` 未映射 `usage_limit_reached`/`insufficient_quota` 与 `resets_at`，导致下游 SDK 无效重试。
3. **P0-3 热缓存 TTL 固定 5 分钟且重启清空**：DeepSeek/Codex/ChatGPT 等上游的 Prompt Prefix Cache 窗口通常达 1 小时，固定 5 分钟过早失效且重启后亲和全部归零。
4. **P0-4 Speed 策略缺少容差滞回与冷节点探测**：微小延迟抖动导致频繁切节点打断 KV 缓存，且未观测节点长期无法获得试探流量。
5. **P1-1 缺少全局与单 Provider 可配置状态码重试/透传策略**：无法按上游特性灵活声明 `retry_codes`、`pass_codes` 与单 Provider `max_retries`。
6. **P1-2 流式输出缺少推理/文本重复死循环熔断**：模型陷入重复输出时持续消耗 Token 直至撞上限。
7. **P1-3 全池瞬时过载缺少 SSE 保活耐心等待**：流式请求在短暂全池 429/503 抖动时立即失败，而不是用 `: keepalive\n\n` 保持连接等待恢复。
8. **P1-4 缺少配额窗口重置与消耗速率感知路由**：现有 `Economy`/`Speed`/`Reliable`/`Balanced` 未利用 5h/weekly 剩余额度与重置时间做"到期优先消耗（Smart）"与"平滑配速（Pace）"调度。

## Decision

分四个阶段完成全部 P0/P1 优化，并保持零破坏性变更与 `check-arch-ratchet.mjs` 全部达标：

1. **Stage 1（P0-1 + P0-3）**：
   - `crates/ponyllm-core/src/pool/entry.rs` 新增 `KeyRuntimeStateSnapshot`、`export_runtime_state`/`import_runtime_state`（含 `scrub_secrets` 脱敏、`truncate_reason` 截断与 `MAX_COOLDOWN` 上限）。
   - `crates/ponyllm-core/src/pool/hot_cache.rs` 按 Provider 设定 TTL（DeepSeek/Codex/ChatGPT 1h，默认 5m）并支持快照导出/导入。
   - `crates/ponyllm-server/src/state_snapshot.rs` 将 `telemetry_snapshot` 升级至 Schema v4（`#[serde(default)]` 向后兼容），以 `"{provider}::{key_id}"` 隔离跨 Provider 同名 Key，并保留启动中尚未认领的快照。
2. **Stage 2（P0-2 + P0-4）**：
   - `crates/ponyllm-server/src/routes/far_reset.rs` 定义 `FAR_RESET_THRESHOLD_SECS = 300`，统一在 chat/messages/responses 路由注入 `X-Should-Retry: false` 与 `Retry-After`，并在 `/v1/responses` 投影 `usage_limit_reached`/`insufficient_quota` + `resets_at`；`extractors.rs` 保留 >300s 的 `RateLimitExceeded` 原始等待时间。
   - `crates/ponyllm-core/src/pool/speed_probe.rs` 实现 10% 滞回带（`SPEED_TIE_BAND_RATIO = 1.10`）、每 5 次请求冷节点探测（`SPEED_PROBE_EVERY = 5`）、`MAX_TRACKED_ROUTES = 512` 内存上限及 `probe_eligible` 优先级保护。
3. **Stage 3（P1-1 + P1-2）**：
   - `crates/ponyllm-core/src/executor/upstream/retry_rules.rs` 提供 `RetryPolicyConfig`（`pass_codes` 优先于 `retry_codes`，仅作用于 `400..=599`，单 Provider `max_retries` 限幅 `1..=32`），接入 `ponyllm-config`（字段置于表/表数组之前避免 TOML `ValueAfterTable`）、CLI、Admin 缓存清理及全部五条路由的所有 `UpstreamExecutor`。
   - `crates/ponyllm-server/src/loop_guard.rs` 实现双通道（reasoning/text）滑动窗口（256 char、`distinct <= 24` 与周期检测、16 字符步长、64 KiB 单行上限、256B 元数据上限、排除 `tool_calls`），触发时先刷出当前分片保证 SSE 分帧完整，再注入符合各协议规范的终止帧并立即释放上游连接。
4. **Stage 4（P1-3 + P1-4）**：
   - `crates/ponyllm-server/src/patience.rs` 提供默认关闭（`patience_secs = 0`，上限 300s）的全池瞬时过载 SSE 保活等待，通过内存扩展 `PatienceEligible` 精确识别短时 429/5xx（绝不等待远期 429/配额耗尽/4xx），按 `2s->4s->8s->16s->30s` 退避并发送 `: keepalive\n\n`，恢复后无缝透传上游流。
   - `crates/ponyllm-core/src/pool/quota_routing.rs` 与 `strategy.rs` 新增 `GatewayRoutingStrategy::Smart`（健康配额临期优先消耗，低余量 <15% 软惩罚）与 `GatewayRoutingStrategy::Pace`（`remaining_fraction - time_remaining_ratio` 配速平衡），无上游探针时平滑回退到按单 Key 5h Token 负载排序。

## Alternatives considered

- **独立新建 SQLite / 单独状态文件持久化 Key 冷却与热缓存**：落选。现有 `telemetry-snapshot.json` 已有原子写盘、定时落盘与退出落盘链路；直接升级为 Schema v4（`#[serde(default)]`）可避免新增运维文件与双写不一致。
- **默认开启 `patience_secs = 60`**：落选。默认开启会改变现有快速失败语义并拖慢调用方及集成测试的超时行为；改为默认 `0`（显式 opt-in）既保证零回归又支持生产按需开启。
- **在 `loop_guard` 中检测到循环后直接丢弃当前分片或重置 TCP 连接**：落选。跨分片拆分的 SSE 行若直接丢弃会拼接出非法 JSON 帧，重置连接会触发客户端重复重试；先完整刷出当前分片再在下一轮发送协议合法的终止帧（`finish_reason: "length"` + `[DONE]` / `message_stop` / `response.incomplete`）更稳健。
- **将 `Smart`/`Pace` 作为独立配置开关叠加到 `Economy` 上**：落选。与 `GatewayRoutingStrategy` 既有路由策略枚举解耦会导致优先级语义混乱；作为一级策略枚举变体接入 `state.rs` 的统一调度分发更清晰且支持按请求头/模型后缀覆盖。

## Consequences

- 机械可查：`cargo test --workspace`、`cargo check --workspace`、`node scripts/check-arch-ratchet.mjs --self-test && node scripts/check-arch-ratchet.mjs` 全部退出码 0；所有巨型文件均保持在基线行数之内，生产代码零新增 `.unwrap()`/`.expect()`/`todo!()`。
- 全部新能力对未修改的旧配置保持向后兼容（`patience_secs = 0`、`retry_codes`/`pass_codes` 为空、快照 Schema v3 自动升维 v4）。
- 后续若需通过 Web Admin UI 直接编辑 `retry_codes`/`pass_codes`/`patience_secs`，可在 `routes/admin/types.rs` 增量暴露对应字段。
