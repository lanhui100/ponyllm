# ADR: Graduate PonyLLM UI Governance from Brownfield to Greenfield Mode

Status: implemented
Date: 2026-12-18
Owner: UI/UX Governance Graduation

## Problem

Following Batch 1 (PR #24) and Batch 2 (PR #25), `ponyllm` achieved 0 static `ui1` violations across the entire repository and 0 rendered `ui2` violations across desktop/mobile × light/dark. Remaining in `mode: brownfield` still allowed `.agents/ui-baseline.json` to exist and theoretically be updated via `--update-baseline`, weakening the zero-violation guarantee.

## Decision

Graduate `docs/ui-design.yaml` from `mode: brownfield` to `mode: greenfield`:

1. Set `mode: greenfield` in `docs/ui-design.yaml`.
2. Declare `reference_page` (`file: web/src/views/Connect.vue`, `route: /connect`) as the verified visual reference page for light/dark contrast, token usage, and `>= 44px` touch targets.
3. Remove `baseline_file` from `docs/ui-design.yaml` and delete the obsolete `.agents/ui-baseline.json` ratchet file so any future rendered violation immediately fails `ui2` with full diagnostics.

## Alternatives considered

1. **Stay in `mode: brownfield` with `total: 0` baseline**: Rejected because brownfield mode permits `--update-baseline` to absorb regressions rather than enforcing a hard zero-violation contract.

## Consequences

- **Positive**: Both `ui1` and `ui2` now enforce strict zero-tolerance across the repository with no baseline escape hatch, and `ui2` prints itemized violation details directly on any future failure.
- **Trade-offs**: Any intentional temporary exception must now be explicitly declared in `docs/ui-design.yaml` under `exemptions` with an ADR and `TTL <= 180d`.

## Verification

- `node ../ponygo/skills/ui-onboarding/scripts/check-declaration.mjs --root . --config docs/ui-design.yaml` -> `exit 0` (`mode=greenfield, 0 violations`).
- `NODE_PATH=/tmp/pw-runner/node_modules node ../ponygo/skills/ui-onboarding/scripts/audit-ui.mjs --root . --config docs/ui-design.yaml` -> `exit 0` (`mode=greenfield, sampled_pages=4, total_violations=0`).
