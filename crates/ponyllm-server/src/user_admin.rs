//! Canonical domain helpers for user administration write paths.
//!
//! Shared by both `/api/admin/users` (`routes/admin.rs`) and `/api/user/admin/users`
//! (`routes/user.rs`) so user persistence mutations, cascade gateway-key deletion,
//! and in-memory tracker/config mirroring have a single source of truth while each
//! route retains its own frozen HTTP/auth contract.

use ponyllm_config::{ConfigFile, UserEntry};

use crate::state::AppState;

/// Mirror a newly created or updated user into in-memory trackers
/// and the live `AppState` config snapshot (prevents read-after-write drift).
/// Lock order matches `reload_config_with_pools`: `state.config.write()` first,
/// then `user_tracker` update (no `.await` inside).
pub fn mirror_user_upsert(state: &AppState, user: UserEntry) {
    let mut cfg = state.config.write();
    if let Some(slot) = cfg.users.iter_mut().find(|u| u.id == user.id) {
        *slot = user.clone();
    } else {
        cfg.users.push(user.clone());
    }
    state.user_tracker.upsert_user(user);
}

/// Remove `user_id` and all gateway keys owned by `user_id` from `file`.
/// Returns `(removed_user, cascade_key_ids)` if the user existed, or `None`.
pub fn cascade_delete_user_from_config(
    file: &mut ConfigFile,
    user_id: &str,
) -> Option<(UserEntry, Vec<String>)> {
    let idx = file.gateway.users.iter().position(|u| u.id == user_id)?;
    let removed = file.gateway.users.remove(idx);

    let cascade_key_ids: Vec<String> = file
        .gateway
        .gateway_keys
        .iter()
        .filter(|k| k.user_id.as_deref() == Some(user_id))
        .map(|k| k.id.clone())
        .collect();
    file.gateway
        .gateway_keys
        .retain(|k| k.user_id.as_deref() != Some(user_id));

    Some((removed, cascade_key_ids))
}

/// Mirror a deleted user and its cascaded gateway keys into in-memory trackers
/// and the live `AppState` config snapshot.
pub fn mirror_user_delete(state: &AppState, user_id: &str, cascade_key_ids: &[String]) {
    let mut cfg = state.config.write();
    cfg.users.retain(|u| u.id != user_id);
    cfg.gateway_keys
        .retain(|k| k.user_id.as_deref() != Some(user_id));
    state.user_tracker.remove_user(user_id);
    for kid in cascade_key_ids {
        state.token_tracker.remove(kid);
    }
}

/// Reset a user's accumulated token usage counter in memory.
pub fn reset_user_usage(state: &AppState, user_id: &str) -> bool {
    state.user_tracker.reset_usage(user_id)
}
