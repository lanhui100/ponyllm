# Agent Note: Nested Routing Groups (`AutoStandIn`) & System One Intent Classification Routing

- Status: implemented
- Date: 2026-12-20
- Scope: `crates/ponyllm-core/src/routing_group.rs`, `crates/ponyllm-config/src/config.rs`, `crates/ponyllm-server/src/{config,state}.rs`, `crates/ponyllm-cli/src/{main,wizard}.rs`, `crates/ponyllm-server/tests/routing_group_tests.rs`

## Problem
`ponyllm`'s existing `aggregate_models` only supports flat ordered chains of physical `provider/model` entries with fixed priority failover. Operators cannot compose reusable nested routing tiers (e.g., a gold tier delegating to a round-robin coding pool), cannot automatically fall back to `auto` smart-routing stand-ins when every explicit target in a pool is paused or spend-capped, and cannot dynamically steer `auto`/`intent` requests to specialized models or groups based on prompt intent (coding vs. reasoning vs. translation) without adding high latency.

## Decision
1. **Declarative Nested Routing Groups (`[[gateway.routing_groups]]`)**:
   - Supports `priority`, `round_robin`, and `weighted` strategies via `RoutingGroupRuntime` atomic per-group counters.
   - Supports nested `"group:<name>"` references with DFS cycle detection (`validate_routing_groups`) and runtime cycle/depth protection (`MAX_ROUTING_GROUP_DEPTH = 8`).
   - Supports `auto_stand_in = true` (with optional `stand_in_models` override or default `auto` smart-routing fallback) so when explicit targets are paused (`off_until`), spend-capped, cooling down, or fail at dispatch, traffic degrades cleanly to healthy stand-ins.
   - Physical model names still win over virtual group names to preserve backwards compatibility.
2. **System One Intent Classification Routing (`[gateway.intent_routing]`)**:
   - Activates on configured `trigger_models` (default `["auto", "intent"]`) using a zero-latency System One heuristic classifier (`classify_prompt_heuristic`) combining built-in multi-language cues (coding, reasoning, translation, summarization, creative) with custom rule `keywords` and `min_prompt_chars` thresholds.
   - Supports routing classified intents directly to a nested routing group (`group:<name>`), aggregate model, or physical `provider/model`, with Fail-Open fallback to `fallback_target` or standard `auto` routing if no target is healthy.
   - Provides `build_system_one_classifier_prompt` / `parse_system_one_intent_label` seams for optional fast LLM escalation in `hybrid`/`llm` modes.

## Alternatives considered
- **Extending `AggregateModelSpec` in-place**: Would complicate the existing admin API contract (`AggregateModelView`) and blur the strict "declared order IS execution order" guarantee of aggregate models. Keeping `[[gateway.routing_groups]]` as a distinct, composable layer keeps legacy `aggregate_models` byte-for-byte intact.
- **Always calling an external LLM classifier on every `auto` request**: Adds 200–800ms TTFT overhead even for obvious coding/translation prompts. A zero-latency System One heuristic front-end avoids latency penalties on clear prompts while keeping Fail-Open behavior.

## Consequences
- Virtual routing group names are surfaced in `/v1/models` alongside `aggregate_models`.
- Both `routing_groups` and `intent_routing` are placed after all scalar fields on `GatewaySection` / `GatewayConfig` with `skip_serializing_if` so `toml = "0.8"` serialization stays valid.

## Verification
- Core unit tests: `cargo test -p ponyllm-core --lib routing_group`
- Server integration tests: `cargo test -p ponyllm-server --test routing_group_tests`
- Review-only invariant: operators should run `validate_routing_groups` on config updates to reject cyclic or unknown nested group references eagerly (runtime expansion also guards against cycles safely).
