//! Scope resolution and registry mapping `(workspace_key, session_key)` to `Session`.

use super::{Session, record_in_session};
use crate::types::PlannedWrite;
use agyrs_core::paths::{short_path_hash, short_str_hash};
use parking_lot::{Mutex, MutexGuard};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

pub(crate) const ENV_SESSION_ID: &str = "AGYRS_SESSION_ID";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CheckpointScope {
    pub(crate) workspace_key: String,
    pub(crate) session_key: String,
}

struct SessionEntry {
    session: Mutex<Session>,
    persistent: bool,
    has_active: AtomicBool,
}

impl SessionEntry {
    fn new(session: Session) -> Self {
        let persistent = session.persistent;
        let has_active = AtomicBool::new(session.has_active_entries());
        Self {
            session: Mutex::new(session),
            persistent,
            has_active,
        }
    }

    fn lock_synced(&self) -> ActiveSyncGuard<'_> {
        ActiveSyncGuard {
            session: self.session.lock(),
            has_active: &self.has_active,
        }
    }
}

struct ActiveSyncGuard<'a> {
    session: MutexGuard<'a, Session>,
    has_active: &'a AtomicBool,
}

impl Drop for ActiveSyncGuard<'_> {
    fn drop(&mut self) {
        self.has_active
            .store(self.session.has_active_entries(), Ordering::Release);
    }
}

static SESSIONS: LazyLock<Mutex<HashMap<CheckpointScope, Arc<SessionEntry>>>> =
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

fn get_or_open_entry(
    canon_root: &Path,
    scope: &CheckpointScope,
) -> Result<Arc<SessionEntry>, String> {
    if let Some(existing) = SESSIONS.lock().get(scope).cloned() {
        return Ok(existing);
    }
    // Open session storage and run any periodic sweep outside SESSIONS so unrelated
    // scopes and drain/active probes never block on disk I/O or directory walks.
    let opened = Session::open_for_scope(canon_root, scope).map_err(|e| e.to_string())?;
    let candidate = Arc::new(SessionEntry::new(opened));
    let (entry, _discarded) = {
        let mut guard = SESSIONS.lock();
        match guard.entry(scope.clone()) {
            Entry::Occupied(occ) => (Arc::clone(occ.get()), Some(candidate)),
            Entry::Vacant(vac) => (Arc::clone(vac.insert(candidate)), None),
        }
    };
    Ok(entry)
}

pub(crate) fn with_session_for_scope<T>(
    canon_root: &Path,
    explicit_session_id: Option<&str>,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let scope = resolve_scope(canon_root, explicit_session_id);
    let entry = get_or_open_entry(canon_root, &scope)?;
    let mut session = entry.lock_synced();
    session.session.check_workspace(canon_root)?;
    let _tx_lock = session
        .session
        .acquire_tx_lock()
        .map_err(|e| e.to_string())?;
    if session.session.persistent {
        session
            .session
            .sync_persistent_locked()
            .map_err(|e| e.to_string())?;
    }
    f(&mut session.session)
}

pub(crate) fn with_existing_scope<T>(
    scope: &CheckpointScope,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let Some(entry) = SESSIONS.lock().get(scope).cloned() else {
        return Err("Checkpoint session is closed".to_string());
    };
    let mut session = entry.lock_synced();
    let _tx_lock = session
        .session
        .acquire_tx_lock()
        .map_err(|e| e.to_string())?;
    if session.session.persistent {
        session
            .session
            .sync_persistent_locked()
            .map_err(|e| e.to_string())?;
    }
    f(&mut session.session)
}

pub(crate) fn record_rollback_for_scope(
    scope: &CheckpointScope,
    expected_dir: &Path,
    canon_root: &Path,
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
    removed_dirs: &[PathBuf],
) -> String {
    let Some(entry) = SESSIONS.lock().get(scope).cloned() else {
        return " [checkpoint unavailable: Checkpoint session is closed]".to_string();
    };
    let mut session = entry.lock_synced();
    if session.session.dir != expected_dir {
        return " [checkpoint unavailable: Checkpoint session changed]".to_string();
    }
    if let Err(err) = session.session.check_workspace(canon_root) {
        return format!(" [checkpoint unavailable: {err}]");
    }
    let _tx_lock = match session.session.acquire_tx_lock() {
        Ok(lock) => lock,
        Err(err) => return format!(" [checkpoint unavailable: {err}]"),
    };
    if session.session.persistent
        && let Err(err) = session.session.sync_persistent_locked()
    {
        return format!(" [checkpoint unavailable: {err}]");
    }
    match record_in_session(
        &mut session.session,
        canon_root,
        plans,
        created_dirs,
        removed_dirs,
    ) {
        Ok(id) => format!(" [tx: t{id:03}]"),
        Err(e) => format!(" [checkpoint unavailable: {e}]"),
    }
}

/// Call after draining resident requests, before process::exit bypasses Rust destructors.
pub fn close_checkpoint_session() {
    let drained = std::mem::take(&mut *SESSIONS.lock());
    WORKSPACE_SESSIONS.lock().clear();
    drop(drained);
}

#[cfg(test)]
pub(crate) fn has_active_checkpoints() -> bool {
    SESSIONS
        .lock()
        .values()
        .any(|entry| entry.has_active.load(Ordering::Acquire))
}

/// Returns true only when an ephemeral (`!persistent`) session holds active checkpoints.
pub fn has_ephemeral_checkpoints() -> bool {
    SESSIONS
        .lock()
        .values()
        .any(|entry| !entry.persistent && entry.has_active.load(Ordering::Acquire))
}

#[cfg(test)]
pub(super) fn evict_scope_from_registry(canon_root: &Path, explicit_session_id: Option<&str>) {
    let scope = resolve_scope(canon_root, explicit_session_id);
    let removed = SESSIONS.lock().remove(&scope);
    drop(removed);
}

#[cfg(test)]
pub(crate) fn cleanup_test_workspace_checkpoints(workspace_root: &Path) {
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(workspace_root);
    let ws_key = short_path_hash(&canon_ws);
    let removed: Vec<_> = {
        let mut guard = SESSIONS.lock();
        let keys: Vec<_> = guard
            .keys()
            .filter(|scope| scope.workspace_key == ws_key)
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
    };
    WORKSPACE_SESSIONS.lock().remove(&ws_key);
    drop(removed);
    if let Some(plugin_data) = agyrs_core::paths::resolve_plugin_data_dir() {
        let _ = std::fs::remove_dir_all(plugin_data.join("checkpoints").join(&ws_key));
    }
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
