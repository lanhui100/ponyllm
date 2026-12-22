# Agent Note: Skill Authorization Link & Scoped Gateway Ops (Aggregate Models, Providers, Models)

Status: implemented

## Problem

External agent skills need to manage PonyLLM gateway resources—specifically adding/reordering/removing models in aggregate model groups (`GET`/`PUT /api/admin/aggregate-models`) and adding providers and models (`POST /api/admin/providers`, `POST /api/admin/models`)—without requiring users to manually copy-paste a full-privilege `sk-pony-admin-*` key into the skill environment.

Three gaps prevented a safe, least-privilege implementation:
1. PonyLLM had no browser-based authorization-link consent flow for external skills (existing OAuth routes only authorize upstream Antigravity accounts).
2. `KeyScope` is frozen to three machine scopes (`admin`, `inference`, `readonly`); issuing an unrestricted `admin` key to a skill grants access to user management, gateway-key issuance, secret rotation, and destructive deletes.
3. `classify_resource` in `crates/ponyllm-server/src/auth.rs` omitted `GET /api/admin/aggregate-models` from the `Resource::AdminRead` match list, causing read-only callers (`readonly` / `auditor`) to receive 403.

## Decision

1. **Optional fine-grained `skill_scopes` on `GatewayKeyEntry`** (`crates/ponyllm-config/src/config.rs`, `crates/ponyllm-server/src/auth.rs`, `crates/ponyllm-server/src/app.rs`, `crates/ponyllm-server/src/routes/session.rs`):
   - Keep `KeyScope` frozen at three values (`admin` / `inference` / `readonly`) for full backward compatibility.
   - Add `#[serde(default, skip_serializing_if = "Option::is_none")] pub skill_scopes: Option<Vec<String>>` to `GatewayKeyEntry` and propagate it through `AuthVerdict::Allowed` and `CallerIdentity`.
   - When `skill_scopes` is `Some(scopes)`, `auth_middleware` enforces a strict fail-closed allowlist (`skill_scopes_allow`) covering only the granted capabilities (`aggregate_models:read`, `aggregate_models:write`, `providers:read`, `providers:write`, `models:read`, `models:write`, `provider_keys:write`). Destructive `DELETE` routes, `/api/admin/users`, `/api/admin/gateway-keys`, `/api/admin/auth/rotate`, `/api/admin/plugins`, and session-cookie creation (`POST /api/admin/session`) are unconditionally blocked for skill-scoped keys.
   - Add `GET /api/admin/aggregate-models` to `Resource::AdminRead` in `classify_resource`.

2. **Browser authorization-link consent flow** (`crates/ponyllm-server/src/routes/skill_auth.rs`, `crates/ponyllm-server/src/state.rs`, `crates/ponyllm-server/src/app.rs`, `web/src/views/SkillAuthView.vue`, `web/src/router.ts`):
   - `POST /api/skill-auth/sessions` (rate-limited, bounded in-memory store with 10-minute TTL) creates a pending session and returns `session_id`, `auth_path` (`/skill-auth?session=<id>`), and a `poll_secret` returned only to the initiating skill.
   - `GET /api/skill-auth/sessions/{id}`, `POST /api/skill-auth/sessions/{id}/approve`, and `POST /api/skill-auth/sessions/{id}/deny` require an authenticated privileged admin (`Permission::RoleManage` via JWT Bearer, `KeyScope::Admin` session cookie, or non-skill-scoped `KeyScope::Admin` Bearer key). Skill-scoped keys cannot approve or deny sessions.
   - Approving persists a time-limited, revocable `GatewayKeyEntry` with `skill_scopes = Some(approved_scopes)` under `admin_write_lock` and emits a structured `tracing::info!` audit log (`skill authorization approved`).
   - `POST /api/skill-auth/sessions/{id}/poll` requires `poll_secret` (constant-time verified) and delivers the issued `api_key` exactly once (`Cache-Control: no-store`), immediately wiping the plaintext from memory.
   - Web Console adds `/skill-auth` (`SkillAuthView.vue`, `meta: { requiresAuth: true }`) so unauthenticated admins are redirected through `/connect?redirect=...` and returned to the consent screen.

3. **Gateway Ops Skill** (`skills/ponyllm-gateway-ops/`):
   - Provide `SKILL.md`, `install.sh`, and zero-dependency Python 3 CLI `scripts/gateway_ops.py` implementing `auth`, `aggregate` (`list`/`add`/`reorder`/`remove`), `provider` (`list`/`add`), and `model` (`list`/`add`) with `If-Match` concurrency handling, `--dry-run`, and `0600` local token storage.

## Alternatives considered

- **Add a 4th `KeyScope` enum variant (e.g. `KeyScope::Skill`)**: Rejected because `KeyScope` is a frozen 3-value wire/prefix contract across config, CLI, and acceptance tests, and a single flat `Skill` scope cannot distinguish between aggregate-only vs. provider/model-write grants.
- **Full OAuth2 Authorization Code + localhost callback server**: Rejected as the primary path because skills often run in headless/containerized/remote sandboxes where binding a browser-reachable localhost callback port is unavailable; the session-link + `poll_secret` flow works identically locally and remotely while preventing link-interception token theft.
- **Issue short-lived JWTs directly to skills without persisting in `gateway_keys`**: Rejected because admins need visibility and per-skill revocation in the existing gateway-keys registry (`/api/admin/gateway-keys`).

## Consequences

- Admins can authorize skills via a browser link with least-privilege, expiring, revocable keys; existing `GatewayKeyEntry` configs deserialize with zero migration (`skill_scopes = None`).
- Pending authorization sessions are stored in process memory (single-replica / sticky-session scope, 10-minute TTL, max 256 pending entries); multi-replica deployments should route `/api/skill-auth/` with session affinity or later back it with a shared store if needed.
- Mechanical verification: `cargo test -p ponyllm-server --test skill_auth_link_tests`, `python3 -m unittest tests/acceptance/gateway_ops_skill_test.py`, and `bash .agents/skills/write-adr/verify-note.sh`.
