# ADR: PonyGo UI/UX Governance Batch 2 — Zero Violations (ui1 = 0, ui2 = 0)

- **Status**: implemented
- **Date**: 2026-12-18
- **Owner**: UI/UX Governance Migration (Batch 2)

## Problem

After Batch 1 (PR #24) established the PonyGo `ui0`–`ui2` governance baseline, token architecture (`web/src/styles/tokens.css`), and refactored `web/src/style.css` + `web/src/components/ui/*`, two classes of legacy UI debt remained across the repository:

1. **225 static `ui1` violations across 20 files**:
   - 146 violations in legacy governance `<style scoped>` blocks (`KeySection.vue`, `ModelSection.vue`, `ProviderSection.vue`) using hardcoded hex/rgba colors, `6px`/`2px` magic radii, and `transition: all`.
   - 41 violations across `AntigravityPoolCard.vue` (heatmap `bg-[#...]` classes, `rounded-[2px]`, `transition-all`), `FrameDrawer.vue` and `RecorderView.vue` (raw drawer/status badge colors + `transition-all`), and `TrendCharts.vue` (inline tooltip `#94a3b8`/`#334155` + `transition-all`).
   - 38 violations across 13 component/view files using `transition-all` and `rounded-[14px]` (`StatusBanner.vue`).
2. **18 rendered `ui2` violations on `/connect`** (tracked in `.agents/ui-baseline.json`) across `[desktop 1440×900, mobile 390×844] × [light, dark]`:
   - Light-only Tailwind classes (`text-slate-*`, `border-slate-100`) and missing Tailwind v4 `@custom-variant dark` caused dark-mode contrast failures.
   - Touch targets on `/connect` primary action buttons were under the `44px` minimum height on mobile viewports.

## Decision

Eliminate all remaining `ui1` and `ui2` violations in a single cohesive Batch 2 migration while preserving existing visual hierarchy, semantic heatmap distinctions, and Tailwind v4 compatibility:

1. **Semantic Token Expansion (`web/src/styles/tokens.css`)**:
   - Added light and dark semantic tokens for legacy panel/table/drawer surfaces (`--surface-panel`, `--surface-table-header`, `--surface-subtle`, `--surface-hover`, `--border-row`, `--border-strong`, `--text-body`, `--action-primary-*`, `--drawer-*`, `--shadow-drawer*`), status/badge indicators (`--status-success-*`, `--status-ok-*`, `--status-danger-*`, `--status-err-*`, `--status-warning-*`, `--status-info-*`, `--status-sky-*`, `--status-purple-*`), chart tooltips (`--tooltip-muted`, `--tooltip-divider`), and Antigravity pool heatmap levels (`--heat-full`, `--heat-high`, `--heat-medium`, `--heat-low`, `--heat-cooling`, `--heat-pending*`, `--heat-empty*`).
   - Preserved `--pony-*` namespace isolation on primitive scale tokens and `:root { color-scheme: light; }`.
2. **Dark Mode & Accessibility Remediation (`web/src/style.css`, `Connect.vue`, `UiButton.vue`, `UiToast.vue`)**:
   - Added `@custom-variant dark (&:where(.dark, .dark *, [data-theme="dark"], [data-theme="dark"] *));` to `web/src/style.css` so Tailwind v4 `dark:` utilities respond cleanly to `.dark` and `[data-theme="dark"]`.
   - Migrated `Connect.vue` and `UiToast.vue` text/borders to semantic CSS variables and `dark:` alert variants; added `dark:` variants to `UiButton.vue`; upgraded `/connect` action buttons to `size="lg"` + `min-h-11` (`>= 44px`).
3. **Full Repository `ui1` Cleanup (20 Vue files + `AntigravityPoolCard.test.ts`)**:
   - Replaced all `transition-all` / `transition: all` with explicit property transitions (`transition-[width]` for progress bars, `transition-[color,background-color,border-color,box-shadow,transform,opacity]` for interactive elements).
   - Replaced magic radii (`rounded-[14px]` -> `rounded-2xl`, `rounded-[2px]` -> `rounded-xs`, `border-radius: 6px` -> `var(--pony-radius-md)`, `border-radius: 2px` -> `var(--pony-radius-sm)`).
   - Replaced all 49 unique hardcoded color literals with semantic `var(--...)` tokens across Group C and Group D files, and updated `AntigravityPoolCard.test.ts` assertions to verify semantic heatmap token classes (`bg-[var(--heat-cooling)]`, `bg-[var(--heat-pending)]`, `bg-[var(--heat-empty)]`).
4. **Baseline Ratchet Lock (`.agents/ui-baseline.json`)**:
   - Updated `.agents/ui-baseline.json` via `audit-ui.mjs --update-baseline` to `total: 0`, locking the brownfield ratchet at zero rendered violations.

## Alternatives considered

1. **Keep legacy `KeySection.vue`/`ModelSection.vue`/`ProviderSection.vue` exempted via `ui1` ignore list**: Rejected because it leaves 146 hardcoded light-only color literals outside the token system, breaking dark mode consistency and undermining single-source-of-truth governance.
2. **Rewrite legacy governance sections from `<style scoped>` to pure Tailwind utility classes**: Rejected for Batch 2 because refactoring 3 large templates carries unnecessary DOM/layout regression risk; tokenizing their `<style scoped>` blocks achieves 100% `ui1` compliance and full dark-mode support with zero markup churn.

## Consequences

- **Positive**: Full-repo `ui1` drops from 225 to **0** (down from 265 pre-Batch 1); `ui2` rendered violations drop from 18 to **0** across desktop/mobile × light/dark; `.agents/ui-baseline.json` is locked at `total: 0` so future regressions are immediately blocked by CI.
- **Trade-offs**: Legacy governance sections still retain `<style scoped>` blocks (now 100% token-driven); future feature work in those files can gradually migrate to shared UI primitives without any token debt.
- **Maintenance**: `AntigravityPoolCard.vue` heatmap colors now live centrally in `web/src/styles/tokens.css`, making light/dark contrast tuning a single-file change.

## Verification

- `node ../ponygo/skills/ui-onboarding/scripts/check-declaration.mjs --root . --config docs/ui-design.yaml` -> `exit 0` (`0 violations` full repo).
- `cd web && npm run lint` (`oxlint --deny-warnings`) -> `0 warnings, 0 errors` (114 files).
- `cd web && npm run typecheck` (`vue-tsc --noEmit`) -> `exit 0`.
- `cd web && npm run test` (`vitest run`) -> `42/42` test files, `274/274` tests passed.
- `cd web && npm run build` (`vite build` + `gen-sri`) -> `exit 0`; built CSS verified free of `color-scheme: light dark`.
- `NODE_PATH=/tmp/pw-runner/node_modules node ../ponygo/skills/ui-onboarding/scripts/audit-ui.mjs --root . --config docs/ui-design.yaml` -> `exit 0` (`sampled_pages=4, total_violations=0`, `.agents/ui-baseline.json` `total: 0`).
- Vite `dev` Playwright smoke test across `/connect`, `/dashboard`, `/recorder`, `/governance`, `/tokens` × `[light, dark]` -> `10/10` passed with `0` console/page errors and `0` horizontal overflow.
