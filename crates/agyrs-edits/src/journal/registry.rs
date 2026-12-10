//! Scope resolution and registry mapping `(workspace_key, session_key)` to `Session`.

use super::{Session, record_in_session};
use crate::types::PlannedWrite;
use agyrs_core::paths::{short_path_hash, short_str_hash};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub(crate) const ENV_SESSION_ID: &str = "AGYRS_SESSION_ID";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CheckpointScope {
    pub(crate) workspace_key: String,
    pub(crate) session_key: String,
}

static SESSIONS: LazyLock<Mutex<HashMap<CheckpointScope, Session>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static WORKSPACE_SESSIONS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Registers the active session ID for a workspace (used when `session_id` and `AGYRS_SESSION_ID` are absent).
pub fn register_workspace_session(workspace_root: &Path, session_id: &str) {
    let (_, canon_root) = crate::commit::fs_ops::anchor_workspace_boundary(workspace_root);
    let ws_key = short_path_hash(&canon_root);
    let trimmed = session_id.trim();
    let mut guard = WORKSPACE_SESSIONS.lock();
    if trimmed.is_empty() {
        guard.remove(&ws_key);
    } else {
        guard.insert(ws_key, trimmed.to_owned());
    }
}

pub(crate) fn resolve_session_id(canon_root: &Path, explicit_session_id: Option<&str>) -> String {
    if let Some(explicit) = explicit_session_id.map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.to_owned();
    }
    if let Ok(env_id) = std::env::var(ENV_SESSION_ID) {
        let trimmed = env_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let ws_key = short_path_hash(canon_root);
    if let Some(registered) = WORKSPACE_SESSIONS.lock().get(&ws_key).cloned() {
        return registered;
    }
    "default".to_owned()
}

pub(crate) fn resolve_scope(
    canon_root: &Path,
    explicit_session_id: Option<&str>,
) -> CheckpointScope {
    let workspace_key = short_path_hash(canon_root);
    let session_str = resolve_session_id(canon_root, explicit_session_id);
    let session_key = short_str_hash(&session_str);
    CheckpointScope {
        workspace_key,
        session_key,
    }
}

pub(crate) fn with_session_for_scope<T>(
    canon_root: &Path,
    explicit_session_id: Option<&str>,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let scope = resolve_scope(canon_root, explicit_session_id);
    let mut guard = SESSIONS.lock();
    if !guard.contains_key(&scope) {
        let opened = Session::open_for_scope(canon_root, &scope).map_err(|e| e.to_string())?;
        guard.insert(scope.clone(), opened);
    }
    let session = guard
        .get_mut(&scope)
        .ok_or("Checkpoint session is closed")?;
    session.check_workspace(canon_root)?;
    let _tx_lock = session.acquire_tx_lock().map_err(|e| e.to_string())?;
    if session.persistent {
        session
            .sync_persistent_locked()
            .map_err(|e| e.to_string())?;
    }
    f(session)
}

pub(crate) fn with_existing_scope<T>(
    scope: &CheckpointScope,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = SESSIONS.lock();
    let Some(session) = guard.get_mut(scope) else {
        return Err("Checkpoint session is closed".to_string());
    };
    let _tx_lock = session.acquire_tx_lock().map_err(|e| e.to_string())?;
    if session.persistent {
        session
            .sync_persistent_locked()
            .map_err(|e| e.to_string())?;
    }
    f(session)
}

pub(crate) fn record_rollback_for_scope(
    scope: &CheckpointScope,
    expected_dir: &Path,
    canon_root: &Path,
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
    removed_dirs: &[PathBuf],
) -> String {
    let mut guard = SESSIONS.lock();
    let Some(session) = guard.get_mut(scope) else {
        return " [checkpoint unavailable: Checkpoint session is closed]".to_string();
    };
    if session.dir != expected_dir {
        return " [checkpoint unavailable: Checkpoint session changed]".to_string();
    }
    if let Err(err) = session.check_workspace(canon_root) {
        return format!(" [checkpoint unavailable: {err}]");
    }
    let _tx_lock = match session.acquire_tx_lock() {
        Ok(lock) => lock,
        Err(err) => return format!(" [checkpoint unavailable: {err}]"),
    };
    if session.persistent
        && let Err(err) = session.sync_persistent_locked()
    {
        return format!(" [checkpoint unavailable: {err}]");
    }
    match record_in_session(session, canon_root, plans, created_dirs, removed_dirs) {
        Ok(id) => format!(" [tx: t{id:03}]"),
        Err(e) => format!(" [checkpoint unavailable: {e}]"),
    }
}

/// Call after draining resident requests, before process::exit bypasses Rust destructors.
pub fn close_checkpoint_session() {
    SESSIONS.lock().clear();
    WORKSPACE_SESSIONS.lock().clear();
}

#[cfg(test)]
pub(crate) fn has_active_checkpoints() -> bool {
    SESSIONS.lock().values().any(Session::has_active_entries)
}

/// Returns true only when an ephemeral (`!persistent`) session holds active checkpoints.
pub fn has_ephemeral_checkpoints() -> bool {
    SESSIONS
        .lock()
        .values()
        .any(|session| !session.persistent && session.has_active_entries())
}

#[cfg(test)]
pub(super) fn evict_scope_from_registry(canon_root: &Path, explicit_session_id: Option<&str>) {
    let scope = resolve_scope(canon_root, explicit_session_id);
    SESSIONS.lock().remove(&scope);
}

#[cfg(test)]
pub(super) fn with_session_in<T>(
    store: &Mutex<Option<Session>>,
    root: Option<&Path>,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = store.lock();
    if guard.is_none() {
        *guard = Some(
            Session::open(root.ok_or("Checkpoint session is closed")?)
                .map_err(|e| e.to_string())?,
        );
    }
    let session = guard.as_mut().expect("session opened");
    if let Some(root) = root {
        session.check_workspace(root)?;
    }
    f(session)
}
