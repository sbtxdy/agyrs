//! Scope resolution and registry mapping `(workspace_key, session_key)` to `Session`.

use super::{Session, record_in_session};
use crate::types::PlannedWrite;
use agyrs_core::paths::{short_path_hash, short_str_hash};
use parking_lot::{Mutex, MutexGuard};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

use crate::services::WorkspaceSessions;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CheckpointScope {
    pub(crate) workspace_key: String,
    pub(crate) session_key: String,
}

struct SessionEntry {
    session: Mutex<Session>,
    pending: super::PendingVerifications,
    #[cfg(test)]
    persistent: bool,
    has_active: AtomicBool,
}

impl SessionEntry {
    fn new(session: Session) -> Self {
        #[cfg(test)]
        let persistent = session.persistent;
        let has_active = AtomicBool::new(session.has_active_entries());
        Self {
            pending: Arc::clone(&session.pending),
            session: Mutex::new(session),
            #[cfg(test)]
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

type SessionSlot = OnceLock<Result<Arc<SessionEntry>, String>>;

static SESSIONS: LazyLock<Mutex<HashMap<CheckpointScope, Arc<SessionSlot>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// Direct library callers may register a workspace without an MCP connection.
// Each resident connection owns a separate WorkspaceSessions instead.
static LOCAL_SESSIONS: LazyLock<WorkspaceSessions> = LazyLock::new(WorkspaceSessions::default);

#[cfg(test)]
static TEST_WORKSPACES: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn workspace_key(canon_root: &Path) -> String {
    let key = short_path_hash(canon_root);
    #[cfg(test)]
    TEST_WORKSPACES
        .lock()
        .insert(canon_root.to_owned(), key.clone());
    key
}
/// Registers a candidate in the default library context. An empty ID clears this root.
pub fn register_workspace_session(workspace_root: &Path, session_id: &str) {
    LOCAL_SESSIONS.register_workspace_session(workspace_root, session_id);
}

pub(crate) fn checked_session_id(root: &Path, explicit: Option<&str>) -> Result<String, String> {
    LOCAL_SESSIONS.resolve(root, explicit)
}

pub fn resolve_session_id(canon_root: &Path, explicit_session_id: Option<&str>) -> String {
    checked_session_id(canon_root, explicit_session_id).unwrap_or_else(|_| "default".to_owned())
}

pub(crate) fn bind_checkpoint(
    sessions: Option<&WorkspaceSessions>,
    batch: &mut crate::types::PreparedBatch,
) -> Result<String, String> {
    let root = &batch.checkpoint_root;
    let explicit = batch.session_id.as_deref();
    let session = match sessions {
        Some(sessions) => sessions.resolve(root, explicit)?,
        None => checked_session_id(root, explicit)?,
    };
    let receipt = scope_receipt(root, &session);
    batch.session_id = Some(session);
    Ok(receipt)
}

pub(crate) fn scope_receipt(root: &Path, id: &str) -> String {
    format!(
        "[session: {}] [Checkpoint root: {}]",
        short_str_hash(id),
        root.display()
    )
}

pub(crate) fn resolve_scope(
    canon_root: &Path,
    explicit_session_id: Option<&str>,
) -> CheckpointScope {
    let workspace_key = workspace_key(canon_root);
    let session_str = resolve_session_id(canon_root, explicit_session_id);
    let session_key = short_str_hash(&session_str);
    CheckpointScope {
        workspace_key,
        session_key,
    }
}

fn get_or_open_entry(
    scope: &CheckpointScope,
    open: impl FnOnce() -> std::io::Result<Session>,
) -> Result<Arc<SessionEntry>, String> {
    let slot = Arc::clone(SESSIONS.lock().entry(scope.clone()).or_default());
    // Only callers of this scope wait for disk I/O. Probes can inspect ready entries.
    let result = slot.get_or_init(|| {
        open()
            .map(|s| Arc::new(SessionEntry::new(s)))
            .map_err(|e| e.to_string())
    });
    if result.is_err() {
        // A waiter returning the old error must not evict a newer retry.
        let mut sessions = SESSIONS.lock();
        if sessions
            .get(scope)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            sessions.remove(scope);
        }
    }
    result.clone()
}

pub(crate) fn with_session_for_scope<T>(
    canon_root: &Path,
    explicit_session_id: Option<&str>,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let id = checked_session_id(canon_root, explicit_session_id)?;
    let scope = resolve_scope(canon_root, Some(&id));
    let entry = get_or_open_entry(&scope, || Session::open_for_scope(canon_root, &scope))?;
    let result = {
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
    };
    if result.is_ok() {
        super::storage::maybe_periodic_sweep_for_scope(&scope);
    }
    result
}

fn ready_entry(slot: &Arc<SessionSlot>) -> Option<&Arc<SessionEntry>> {
    slot.get()?.as_ref().ok()
}

fn existing_entry(scope: &CheckpointScope) -> Option<Arc<SessionEntry>> {
    SESSIONS.lock().get(scope).and_then(ready_entry).cloned()
}

// Evidence readers already hold tx.lock. Taking the session mutex here would
// invert the writer's lock order. Only the short-lived pending lock is needed.
pub(super) fn pending_snapshot(scope: &CheckpointScope) -> std::collections::BTreeSet<u64> {
    existing_entry(scope)
        .map(|entry| entry.pending.lock().clone())
        .unwrap_or_default()
}

pub(super) fn peek_session<T>(
    scope: &CheckpointScope,
    inspect: impl FnOnce(&Session) -> T,
) -> Option<T> {
    let entry = existing_entry(scope)?;
    Some(inspect(&entry.session.lock()))
}

pub(crate) fn with_existing_scope<T>(
    scope: &CheckpointScope,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let Some(entry) = existing_entry(scope) else {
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
    let Some(entry) = existing_entry(scope) else {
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
    LOCAL_SESSIONS.roots.lock().clear();
    drop(drained);
}

#[cfg(test)]
pub(crate) fn has_active_checkpoints() -> bool {
    SESSIONS
        .lock()
        .values()
        .filter_map(ready_entry)
        .any(|entry| entry.has_active.load(Ordering::Acquire))
}

/// Returns true only when an ephemeral (`!persistent`) session holds active checkpoints.
#[cfg(test)]
pub fn has_ephemeral_checkpoints() -> bool {
    SESSIONS
        .lock()
        .values()
        .filter_map(ready_entry)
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
    let mut workspace_keys: std::collections::HashSet<_> = TEST_WORKSPACES
        .lock()
        .extract_if(|root, _| crate::commit::fs_ops::is_path_within_dir(root, &canon_ws))
        .map(|(_, key)| key)
        .collect();
    workspace_keys.insert(short_path_hash(&canon_ws));
    let removed: Vec<_> = SESSIONS
        .lock()
        .extract_if(|scope, _| workspace_keys.contains(&scope.workspace_key))
        .collect();
    LOCAL_SESSIONS
        .roots
        .lock()
        .retain(|root, _| !crate::commit::fs_ops::is_path_within_dir(root, &canon_ws));
    drop(removed);
    if let Some(plugin_data) = agyrs_core::paths::resolve_plugin_data_dir() {
        for key in workspace_keys {
            let _ = std::fs::remove_dir_all(plugin_data.join("checkpoints").join(key));
        }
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
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDir;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn concurrent_cold_checkpoint_scope_opens_once_and_retries_after_failure() {
        let dir = TestDir::new("concurrent-open");
        let (_, root) = crate::commit::fs_ops::anchor_workspace_boundary(dir.path());
        let scope = resolve_scope(&root, None);
        let error = get_or_open_entry(&scope, || Err(std::io::Error::other("open failure")));
        assert_eq!(error.err().as_deref(), Some("open failure"));

        let start = Barrier::new(8);
        let opens = AtomicUsize::new(0);
        std::thread::scope(|threads| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    threads.spawn(|| {
                        start.wait();
                        get_or_open_entry(&scope, || {
                            opens.fetch_add(1, Ordering::Relaxed);
                            assert!(
                                existing_entry(&scope).is_none(),
                                "opening scope is not ready yet"
                            );
                            Session::open_for_scope(&root, &scope)
                        })
                        .expect("retry open")
                    })
                })
                .collect();
            let entries: Vec<_> = workers
                .into_iter()
                .map(|w| w.join().expect("worker"))
                .collect();
            assert!(entries.iter().all(|entry| Arc::ptr_eq(&entries[0], entry)));
        });
        assert_eq!(opens.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_dir_cleans_registered_nested_checkpoint_roots_after_eviction() {
        let dir = TestDir::new("nested-cleanup");
        let ws = dir.path().join("nested").join("workspace");
        std::fs::create_dir_all(&ws).expect("mkdir workspace");
        let (_, root) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
        let scope = resolve_scope(&root, None);
        let entry =
            get_or_open_entry(&scope, || Session::open_for_scope(&root, &scope)).expect("open");
        let store = entry.session.lock().dir.clone();
        assert!(store.is_dir());
        drop(entry);
        evict_scope_from_registry(&root, None);
        drop(dir);
        assert!(!store.exists(), "leftover checkpoint {store:?}");
    }
}
