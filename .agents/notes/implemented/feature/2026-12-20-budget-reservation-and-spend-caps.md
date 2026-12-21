# Agent Note: Concurrency-Aware Budget Reservation, Sliding Windows, Model-Subset Exclusion, and Upstream Spend Caps

Status: implemented

## Problem

`ponyllm`'s existing token quota gate (`TokenQuotaTracker` in `crates/ponyllm-core/src/token_quota.rs` and `routes/gate.rs`) checks a single lifetime cumulative token counter (`used >= quota`) before dispatch and only records usage after the upstream response completes. This leaves four production gaps when serving concurrent agent workloads and multi-provider pools:

1. **Concurrent burst overshoot**: N simultaneous requests arriving while `used < quota` all pass the pre-flight check and execute in parallel, overshooting the key's budget before any single request settles.
2. **Single lifetime window only**: Operators cannot express hourly, daily, weekly, or monthly token or USD budgets with automatic window rollover and standard HTTP `Retry-After` guidance.
3. **All-or-nothing key rejection**: When a key exhausts an expensive model subset (e.g., `claude-*`), `auto` or multi-candidate routing has no mechanism to locally exclude the exhausted subset while continuing to route cheaper models (`gpt-*`, `deepseek-*`).
4. **No upstream spend cap**: Upstream providers and individual upstream API keys lack monetary spend caps (`hourly`/`daily`/`weekly`/`monthly`/`total`) that automatically fail over to alternative keys or providers when hit.

## Decision

Introduce a lock-safe, RAII-backed `BudgetTracker` in `crates/ponyllm-core/src/budget.rs` and wire it through `ponyllm-config` and `ponyllm-server`:

- **Data model & config (`crates/ponyllm-core/src/budget.rs`, `crates/ponyllm-config/src/config.rs`, `crates/ponyllm-server/src/config.rs`)**:
  - `BudgetPeriod`: `Hourly`, `Daily`, `Weekly`, `Monthly`, `Total`, computing deterministic UTC window keys and reset timestamps (`retry_after_secs`).
  - `BudgetRule` on `GatewayKeyEntry.budget_rules`: optional `max_tokens`, optional `max_usd` (stored internally as exact `u64` micro-USD `max_micro_usd` so `GatewayKeyEntry` preserves `Eq` and avoids floating-point drift), and optional `models` glob allowlist.
  - `SpendCapConfig` on `ProviderSection.spend_caps` and `KeySection.spend_caps` (mirrored onto `ProviderConfig`).
- **Atomic Reserve / Settle / Release (`BudgetTracker` + `BudgetReservation`)**:
  - `BudgetTracker::reserve` validates all matching rules in a single per-entity mutex critical section (all-or-nothing) and increments `reserved_tokens` / `reserved_micro_usd`.
  - `BudgetReservation` is an RAII guard: `settle(actual_tokens, actual_usd)` atomically converts reserved headroom into settled usage; `cancel()` or `Drop` (on upstream error, timeout, or zero-chunk stream abort) releases reserved headroom so capacity never leaks.
  - `routes/gate.rs` (`token_gate_reserve`, `reserve_for_concrete_model`) returns HTTP `429 Too Many Requests` with `Retry-After` and `code: "budget_exhausted"`.
- **Model-subset local exclusion & upstream spend caps (`state.rs`, `chat.rs`, `messages.rs`, `responses.rs`, `streaming.rs`)**:
  - `BudgetTracker::spent_model_patterns` identifies exhausted model-scoped rules; `AppState::filter_targets_for_spent_models` excludes those candidates during routing without blocking other models on the same key.
  - `AppState::resolve_routed_targets_full` filters out providers whose provider-level spend cap (or all configured keys' spend caps) is exhausted; `AppState::spend_capped_key_ids` feeds `UpstreamExecutor::with_excluded_keys` for per-key failover.
  - Streaming routes attach `StreamBudgetSettlement` to `TelemetryStream` so settlement and upstream spend recording happen reliably on stream completion or drop.

## Alternatives considered

1. **Extend `TokenQuotaTracker` with post-hoc periodic resets only**: Simpler, but fails to prevent concurrent burst overshoot (the primary failure mode for parallel agent loops) and cannot model USD spend caps or per-model subsets cleanly.
2. **Store monetary limits as `f64` directly in `BudgetRule` and `WindowSlot`**: Breaks `Eq` on `GatewayKeyEntry` and accumulates IEEE-754 rounding drift over thousands of small micro-cent requests; fixed-point micro-USD (`1 USD = 1_000_000`) eliminates drift while keeping human-friendly `max_usd` TOML/JSON serialization.
3. **Reject `auto` requests outright when any model-subset rule is exhausted**: Simpler routing, but defeats graceful degradation when a key has an exhausted flagship budget (`claude-*`) while still having budget for standard/economy models.

## Consequences

- Existing configs without `budget_rules` or `spend_caps` deserialize identically (`#[serde(default)]`) with zero runtime overhead on keys/providers without rules.
- `BudgetTracker` state is currently in-memory per gateway process (matching `TokenQuotaTracker` and `UserQuotaTracker`); cross-pod persistence can build on `snapshot_slot` in a future change if needed.
- Verification commands:
  - `cargo test -p ponyllm-core --lib budget`
  - `cargo test -p ponyllm-server --test budget_reservation_and_spend_cap_tests`
  - `bash .agents/skills/write-adr/verify-note.sh .agents/notes/implemented/feature/2026-12-20-budget-reservation-and-spend-caps.md`
