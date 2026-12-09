//! Session-scoped checkpoint history. Full byte hashes protect manual edits, including encoding changes.
mod capture;
mod restore;
mod snapshot;
mod storage;
#[cfg(test)]
mod tests;

use crate::commit::transaction::commit_mutex;
use crate::lock_diagnostics::LockConflicts;
use crate::services::LockDiagnostics;
use crate::types::PlannedWrite;
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use storage::sweep_orphan_tx_dirs;

pub const CHECKPOINT_KEYS: &[&str] = &[
    "action", "cwd", "label", "target", "paths", "dry_run", "force",
];

fn deserialize_null_default_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn with_session_in<T>(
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

fn with_session<T>(
    root: Option<&Path>,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    with_session_in(&SESSION, root, f)
}

/// Call after draining resident requests, before process::exit bypasses Rust destructors.
pub fn close_checkpoint_session() {
    SESSION.lock().take();
}

pub fn has_active_checkpoints() -> bool {
    let guard = SESSION.lock();
    guard.as_ref().is_some_and(|session| {
        session.records.iter().any(|r| r.id > session.floor)
            || session
                .labels
                .values()
                .any(|&anchor| anchor >= session.floor)
    })
}

#[derive(Default)]
struct Session {
    dir: PathBuf,
    owner: Option<File>,
    latest: u64,
    floor: u64,
    bytes: usize,
    limit: usize,
    records: VecDeque<Record>,
    blobs: HashMap<String, (usize, usize)>,
    pending_deletions: BTreeMap<String, usize>,
    pending: BTreeSet<u64>,
    labels: BTreeMap<(PathBuf, String), u64>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.owner.take();
        if !self.dir.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn digest(bytes: &[u8]) -> io::Result<String> {
    let mut hash = gix_hash::hasher(gix_hash::Kind::Sha256);
    hash.update(bytes);
    hash.try_finalize()
        .map(|v| v.to_hex().to_string())
        .map_err(io::Error::other)
}

#[derive(Clone, Debug, Serialize)]
enum Image {
    Absent,
    Directory,
    Link(PathBuf),
    File(String),
}
impl Image {
    fn same_content(&self, other: &Image) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) | (Self::Directory, Self::Directory) => true,
            (Self::Link(a), Self::Link(b)) => a == b,
            (Self::File(a), Self::File(b)) => a == b,
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Serialize)]
struct Change {
    before_path: PathBuf,
    after_path: PathBuf,
    before: Image,
    after: Image,
}

impl Change {
    fn new(path: &Path, before: Image) -> Self {
        Self {
            before_path: path.into(),
            after_path: path.into(),
            before,
            after: Image::Absent,
        }
    }
}

#[derive(Default, Serialize)]
struct Record {
    id: u64,
    root: PathBuf,
    time_ms: u128,
    changes: Vec<Change>,
    #[serde(skip)]
    disk_bytes: usize,
}

impl Record {
    fn blob_hashes(&self) -> BTreeSet<&str> {
        self.changes
            .iter()
            .flat_map(|c| [&c.before, &c.after])
            .filter_map(|img| match img {
                Image::File(hash) => Some(hash.as_str()),
                _ => None,
            })
            .collect()
    }
}

impl Session {
    fn check_workspace(&self, root: &Path) -> Result<(), String> {
        if crate::commit::fs_ops::inside_writable_workspace(
            &canonicalize_best_effort(&self.dir),
            root,
        ) {
            Err("Private checkpoint storage would fall inside this workspace".into())
        } else {
            Ok(())
        }
    }

    fn expire_through(&mut self, id: u64) {
        self.floor = self.floor.max(id);
        self.labels.retain(|_, anchor| *anchor >= self.floor);
        let expired_ids: Vec<u64> = self
            .records
            .iter()
            .filter(|r| r.id < self.floor)
            .map(|r| r.id)
            .collect();
        for expired_id in expired_ids {
            self.remove_record(expired_id);
            self.pending.remove(&expired_id);
        }
    }

    fn record(
        &mut self,
        root: &Path,
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        removed_dirs: &[PathBuf],
    ) -> io::Result<u64> {
        self.latest += 1;
        let id = self.latest;
        let result =
            capture::Capture::from_plans(id, root.to_owned(), plans, created_dirs, removed_dirs)
                .and_then(|batch| self.store(batch));
        if let Err(err) = result {
            // No rollback may cross a lost transaction, even if its output later looks identical.
            self.expire_through(id);
            return Err(err);
        }
        Ok(id)
    }

    fn resolve(&self, root: &Path, target: &str) -> Result<u64, String> {
        if target == "last" {
            let latest_tx = self
                .records
                .iter()
                .rev()
                .find(|r| r.root == root && r.id > self.floor)
                .ok_or_else(|| {
                    if self.floor > 0 {
                        "No active transactions in this workspace (earlier history has expired)"
                            .to_string()
                    } else {
                        "No transactions recorded in this workspace".to_string()
                    }
                })?;
            let prev = self
                .records
                .iter()
                .rev()
                .find(|r| r.root == root && r.id < latest_tx.id && r.id >= self.floor)
                .map(|r| r.id);
            return Ok(prev.unwrap_or(self.floor));
        }
        let id = if let Some(id) = parse_id(target) {
            if id < self.floor {
                return Err("Checkpoint has expired".into());
            }
            let known = if id == self.floor {
                id == 0
                    || self
                        .records
                        .iter()
                        .any(|r| r.root == root && r.id >= self.floor)
                    || self.labels.keys().any(|(dir, _)| dir == root)
            } else {
                self.records.iter().any(|r| r.root == root && r.id == id)
            };
            if !known {
                return Err(format!("Unknown transaction {target} in this workspace"));
            }
            id
        } else if target == "initial" {
            if self.floor > 0 {
                return Err("Checkpoint has expired".into());
            }
            0
        } else if let Some(&id) = self.labels.get(&(root.to_owned(), target.to_owned())) {
            if id < self.floor {
                return Err("Checkpoint has expired".into());
            }
            id
        } else {
            return Err(format!("Unknown checkpoint {target} in this workspace"));
        };
        Ok(id)
    }

    fn previous_baseline_hint(&self, root: &Path, id: u64) -> Option<String> {
        if id == 0 || !self.records.iter().any(|r| r.root == root && r.id == id) {
            return None;
        }
        let prev = self
            .records
            .iter()
            .rev()
            .find(|r| r.root == root && r.id < id && r.id >= self.floor)
            .map(|r| r.id);
        let guidance = match prev {
            Some(prev_id) => {
                format!("to include t{id:03} itself, pass target \"t{prev_id:03}\"")
            }
            None if self.floor < id => {
                let floor_id = self.floor;
                let floor_label = if floor_id > 0 {
                    self.labels
                        .iter()
                        .rev()
                        .find_map(|((dir, label), &anchor)| {
                            (dir.as_path() == root && anchor == floor_id).then_some(label.as_str())
                        })
                } else {
                    None
                };
                match floor_label {
                    Some(label) => format!(
                        "to include t{id:03} itself, pass target \"t{floor_id:03}\" (or \"{label}\")"
                    ),
                    None => format!("to include t{id:03} itself, pass target \"t{floor_id:03}\""),
                }
            }
            None => {
                format!(
                    "earlier history before t{id:03} has expired, so t{id:03} itself cannot be rolled back"
                )
            }
        };
        Some(format!(
            "Target t{id:03} is an exclusive baseline (only transactions after t{id:03} are included); {guidance}."
        ))
    }

    fn list(&self, root: &Path) -> String {
        let mut out = String::from("Checkpoints:");
        let has_surviving_after_floor = self
            .records
            .iter()
            .any(|r| r.root == root && r.id > self.floor);
        if self.floor == 0 {
            out.push_str(
                "\n  t000  (session start baseline; targets are exclusive — pass target \"t000\" to include the first transaction)",
            );
        } else if has_surviving_after_floor {
            let floor = self.floor;
            out.push_str(&format!(
                "\n  t{floor:03}  (post-eviction baseline; targets are exclusive — pass target \"t{floor:03}\" to include the earliest surviving transaction)"
            ));
        }
        let mut has_root_labels = false;
        for ((dir, label), id) in &self.labels {
            if dir == root {
                has_root_labels = true;
                out.push_str(&format!("\n  {label} -> t{id:03}"));
            }
        }
        out.push_str("\nRecent transactions:");
        let mut has_root_records = false;
        for tx in self
            .records
            .iter()
            .rev()
            .filter(|r| r.root == root && r.id >= self.floor)
            .take(30)
        {
            has_root_records = true;
            let paths_summary = summarize_tx_paths(root, &tx.changes);
            out.push_str(&format!(
                "\n  t{:03}  {} ms since epoch  {} path(s){paths_summary}",
                tx.id,
                tx.time_ms,
                tx.changes.len()
            ));
        }
        if !has_root_labels && !has_root_records {
            let mut other_roots: BTreeSet<String> = self
                .records
                .iter()
                .filter(|r| r.root != root && r.id >= self.floor)
                .map(|r| to_posix_path(&r.root.to_string_lossy()))
                .collect();
            other_roots.extend(
                self.labels
                    .iter()
                    .filter(|((dir, _), anchor)| dir.as_path() != root && **anchor >= self.floor)
                    .map(|((dir, _), _)| to_posix_path(&dir.to_string_lossy())),
            );
            if !other_roots.is_empty() {
                let roots_list = other_roots.into_iter().collect::<Vec<_>>().join(", ");
                out.push_str(&format!(
                    "\nNote: no checkpoints recorded under this cwd, but this session has checkpoints under: {roots_list}"
                ));
            }
        }
        out
    }
}

fn format_change_rel_path(root: &Path, path: &Path) -> String {
    rel_posix_under(root, path)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| to_posix_path(&path.to_string_lossy()))
}

fn summarize_tx_paths(root: &Path, changes: &[Change]) -> String {
    const MAX_SHOWN: usize = 3;
    let mut shown = Vec::with_capacity(MAX_SHOWN);
    for c in changes.iter().take(MAX_SHOWN) {
        let label = if c.before_path != c.after_path {
            format!(
                "{} -> {}",
                format_change_rel_path(root, &c.before_path),
                format_change_rel_path(root, &c.after_path)
            )
        } else {
            format_change_rel_path(root, &c.after_path)
        };
        shown.push(label);
    }
    if shown.is_empty() {
        return String::new();
    }
    let extra = changes.len().saturating_sub(shown.len());
    if extra > 0 {
        format!("  [{} (+{extra} more)]", shown.join(", "))
    } else {
        format!("  [{}]", shown.join(", "))
    }
}

fn parse_id(s: &str) -> Option<u64> {
    s.strip_prefix('t')?.parse().ok()
}

pub(crate) struct Recorded {
    id: Option<u64>,
    pub suffix: String,
    pending: bool,
}
impl Drop for Recorded {
    fn drop(&mut self) {
        if self.pending
            && let Some(id) = self.id
        {
            let mut guard = SESSION.lock();
            if let Some(s) = guard.as_mut() {
                s.pending.remove(&id);
            }
        }
    }
}
impl Recorded {
    pub fn empty() -> Self {
        Self {
            id: None,
            suffix: String::new(),
            pending: false,
        }
    }
    pub fn capture(
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        root: &Path,
        enabled: bool,
        pending: bool,
    ) -> Self {
        Self::capture_in(&SESSION, plans, created_dirs, root, enabled, pending)
    }

    fn capture_in(
        store: &Mutex<Option<Session>>,
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        root: &Path,
        enabled: bool,
        pending: bool,
    ) -> Self {
        if !enabled || plans.iter().all(|p| p.is_no_op) {
            return Self::empty();
        }
        match with_session_in(store, Some(root), |s| {
            let id = s
                .record(root, plans, created_dirs, &[])
                .map_err(|e| e.to_string())?;
            if pending {
                s.pending.insert(id);
            }
            let prev = s.resolve(root, "last")?;
            Ok((id, prev))
        }) {
            Ok((id, prev)) => Self {
                id: Some(id),
                pending,
                suffix: format!(" [tx: t{id:03}] [prev: t{prev:03}]"),
            },
            Err(err) => Self {
                id: None,
                pending: false,
                suffix: format!(" [checkpoint unavailable: {err}]"),
            },
        }
    }
    pub(crate) fn discard(id: Option<u64>) {
        if let Some(id) = id {
            let _ = with_session(None, |s| {
                s.remove_record(id);
                Ok(())
            });
        }
    }
    pub(crate) fn id(&self) -> Option<u64> {
        self.id
    }
}

pub(crate) fn verify_inline_rollback(
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
) -> Result<(), String> {
    // Build an ephemeral Capture directly from this commit's PlannedWrites to verify committed
    // images, bypassing global journal quota eviction.
    let recorded = capture::Capture::from_plans(0, PathBuf::new(), plans, created_dirs, &[])
        .map_err(|e| e.to_string())?;
    restore::verify_committed_images(&recorded.record.changes)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
struct Request {
    action: Action,
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    label: Option<String>,
    target: Option<String>,
    paths: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    dry_run: bool,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    force: bool,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Mark,
    List,
    Diff,
    Rollback,
}

fn record_rollback_in_store(
    store: &Mutex<Option<Session>>,
    expected_dir: &Path,
    canon_root: &Path,
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
    removed_dirs: &[PathBuf],
) -> String {
    let mut guard = store.lock();
    let Some(session) = guard.as_mut() else {
        return " [checkpoint unavailable: Checkpoint session is closed]".to_string();
    };
    if session.dir != expected_dir {
        return " [checkpoint unavailable: Checkpoint session changed]".to_string();
    }
    if let Err(err) = session.check_workspace(canon_root) {
        return format!(" [checkpoint unavailable: {err}]");
    }
    match session.record(canon_root, plans, created_dirs, removed_dirs) {
        Ok(id) => format!(" [tx: t{id:03}]"),
        Err(e) => format!(" [checkpoint unavailable: {e}]"),
    }
}

fn mark_label_in_session(
    s: &mut Session,
    canon_root: &Path,
    label: Option<String>,
) -> Result<String, String> {
    let label = label
        .filter(|s| {
            !s.trim().is_empty()
                && s.len() <= 128
                && !s.chars().any(char::is_control)
                && parse_id(s).is_none()
                && !matches!(s.as_str(), "initial" | "last")
        })
        .ok_or_else(|| {
            "mark requires a label of 1-128 bytes distinct from a transaction ID or reserved target (\"initial\" or \"last\")"
                .to_string()
        })?;
    if s.labels.len() >= 1024 {
        return Err("Session checkpoint label limit reached".into());
    }
    let key = (canon_root.to_owned(), label.clone());
    if s.labels.contains_key(&key) {
        return Err(format!("Checkpoint '{label}' already exists"));
    }
    let id = s
        .records
        .iter()
        .rev()
        .find(|r| r.root == canon_root && !s.pending.contains(&r.id))
        .map_or(s.floor, |r| r.id.max(s.floor));
    s.labels.insert(key, id);
    Ok(format!("Marked {label} at t{id:03}"))
}

enum PreparedCheckpointWork {
    Early(String),
    Snapshot(restore::SessionSnapshot),
}

impl Request {
    fn validate_shape(&self) -> Result<(), String> {
        if self.action != Action::Rollback && (self.force || self.dry_run) {
            return Err("dry_run and force apply only to rollback".into());
        }
        if !matches!(self.action, Action::Rollback | Action::Diff) && self.paths.is_some() {
            return Err("paths applies only to diff or rollback".into());
        }
        if self.action != Action::Mark && self.label.is_some() {
            return Err("label applies only to mark".into());
        }
        if matches!(self.action, Action::List | Action::Mark) && self.target.is_some() {
            return Err("target applies only to diff or rollback".into());
        }
        Ok(())
    }

    fn execute_detached(
        self,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.execute_detached_in(&SESSION, scope, max_bytes, config, locks)
    }

    fn execute_detached_in(
        self,
        store: &Mutex<Option<Session>>,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.validate_shape()?;
        let canon_root = scope.canon_root;
        match self.action {
            Action::Mark => {
                let label = self.label;
                with_session_in(store, Some(canon_root), |s| {
                    mark_label_in_session(s, canon_root, label)
                })
            }
            Action::List => with_session_in(store, Some(canon_root), |s| Ok(s.list(canon_root))),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .as_deref()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                let is_rollback = self.action == Action::Rollback;
                let force = self.force;
                // Extract the snapshot while briefly holding SESSION, then release SESSION before
                // waiting on cross-process file locks, reading disk files, or writing commits.
                let prepared = with_session_in(store, Some(canon_root), |s| {
                    let id = s.resolve(canon_root, target)?;
                    let (changes, range) =
                        restore::since_selected(s, canon_root, id, selected, force, is_rollback)?;
                    if changes.is_empty()
                        && let Some(hint) = s.previous_baseline_hint(canon_root, id)
                    {
                        return Ok(PreparedCheckpointWork::Early(if !is_rollback {
                            format!("No changes since t{id:03}. {hint}")
                        } else {
                            format!("No changes to restore. {hint}")
                        }));
                    }
                    Ok(PreparedCheckpointWork::Snapshot(
                        restore::snapshot_from_session(s, changes, range),
                    ))
                })?;

                let snapshot = match prepared {
                    PreparedCheckpointWork::Early(msg) => return Ok(msg),
                    PreparedCheckpointWork::Snapshot(snap) => snap,
                };
                if !is_rollback {
                    restore::summarize_snapshot(
                        &snapshot.dir,
                        snapshot.limit,
                        &snapshot.changes,
                        max_bytes,
                    )
                } else {
                    match restore::execute_rollback_snapshot(
                        &snapshot,
                        scope,
                        restore::RollbackOptions {
                            force: self.force,
                            dry_run: self.dry_run,
                            range: snapshot.range,
                        },
                        config,
                        locks,
                    )? {
                        restore::RollbackExecOutcome::NoOp(msg)
                        | restore::RollbackExecOutcome::DryRun(msg) => Ok(msg),
                        restore::RollbackExecOutcome::Committed(committed) => {
                            let suffix = record_rollback_in_store(
                                store,
                                &snapshot.dir,
                                canon_root,
                                &committed.plans,
                                &committed.created_dirs,
                                &committed.remove_dirs,
                            );
                            Ok(restore::format_rollback_committed(committed, &suffix))
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn execute(
        self,
        s: &mut Session,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.validate_shape()?;
        let canon_root = scope.canon_root;
        match self.action {
            Action::Mark => mark_label_in_session(s, canon_root, self.label),
            Action::List => Ok(s.list(canon_root)),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .as_deref()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                let id = s.resolve(canon_root, target)?;
                let (changes, range) = restore::since_selected(
                    s,
                    canon_root,
                    id,
                    selected,
                    self.force,
                    self.action == Action::Rollback,
                )?;
                if changes.is_empty()
                    && let Some(hint) = s.previous_baseline_hint(canon_root, id)
                {
                    return Ok(if self.action == Action::Diff {
                        format!("No changes since t{id:03}. {hint}")
                    } else {
                        format!("No changes to restore. {hint}")
                    });
                }
                let snapshot = restore::snapshot_from_session(s, changes, range);
                if self.action == Action::Diff {
                    restore::summarize_snapshot(
                        &snapshot.dir,
                        snapshot.limit,
                        &snapshot.changes,
                        max_bytes,
                    )
                } else {
                    match restore::execute_rollback_snapshot(
                        &snapshot,
                        scope,
                        restore::RollbackOptions {
                            force: self.force,
                            dry_run: self.dry_run,
                            range: snapshot.range,
                        },
                        config,
                        locks,
                    )? {
                        restore::RollbackExecOutcome::NoOp(msg)
                        | restore::RollbackExecOutcome::DryRun(msg) => Ok(msg),
                        restore::RollbackExecOutcome::Committed(committed) => {
                            let suffix = match s.record(
                                canon_root,
                                &committed.plans,
                                &committed.created_dirs,
                                &committed.remove_dirs,
                            ) {
                                Ok(id) => format!(" [tx: t{id:03}]"),
                                Err(e) => format!(" [checkpoint unavailable: {e}]"),
                            };
                            Ok(restore::format_rollback_committed(committed, &suffix))
                        }
                    }
                }
            }
        }
    }
}

/// Executes a checkpoint action in the same resident session as apply_edits.
pub async fn run_checkpoint(args: Value, base_cwd: &Path, config: ToolRuntimeConfig) -> ToolOutput {
    run_checkpoint_with_writable_dirs(args, base_cwd, config, &[]).await
}

/// Executes a checkpoint action with additional authorized writable roots (e.g. sibling MCP roots).
pub async fn run_checkpoint_with_writable_dirs(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
) -> ToolOutput {
    run_checkpoint_with_services(args, base_cwd, config, extra_writable_dirs, None).await
}

/// Executes a checkpoint action with additional authorized writable roots and optional host lock diagnostics.
pub async fn run_checkpoint_with_services(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
    lock_diagnostics: Option<&dyn LockDiagnostics>,
) -> ToolOutput {
    run_checkpoint_inner(
        args,
        base_cwd,
        config,
        crate::commit::fs_ops::is_outside_cwd_write_allowed(),
        extra_writable_dirs.to_vec(),
        lock_diagnostics,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_checkpoint_with_outside_cwd(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
) -> ToolOutput {
    run_checkpoint_inner(args, base_cwd, config, allow_outside_cwd, Vec::new(), None).await
}

async fn run_checkpoint_inner(
    mut args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
    extra_writable_dirs: Vec<PathBuf>,
    lock_diagnostics: Option<&dyn LockDiagnostics>,
) -> ToolOutput {
    if let Some(obj) = args.as_object_mut() {
        for key in agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS {
            obj.remove(*key);
        }
        let unknown =
            agyrs_core::args::collect_unknown_key_errors(obj, CHECKPOINT_KEYS, &[], &[], "");
        if !unknown.is_empty() {
            return ToolOutput::err(format!(
                "Invalid checkpoint request: {}",
                unknown.join("; ")
            ));
        }
    }
    let req = match serde_json::from_value::<Request>(args) {
        Ok(req) => req,
        Err(e) => return ToolOutput::err(format!("Invalid checkpoint request: {e}")),
    };
    if config.workspace_engine.is_none() {
        return ToolOutput::err(
            "Checkpoint requires a resident MCP session. Connect with agyrs mcp --ipc.",
        );
    }
    let (norm_cwd, canon_cwd) = crate::commit::fs_ops::anchor_workspace_boundary(base_cwd);
    let max_bytes = config.inline_max_bytes;
    let conflicts = LockConflicts::default();
    let conflicts_bg = conflicts.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _commit = commit_mutex().blocking_lock();
        let scope = restore::RestoreScope {
            norm_root: &norm_cwd,
            canon_root: &canon_cwd,
            allow_outside_cwd,
            extra_writable_dirs: &extra_writable_dirs,
        };
        req.execute_detached(scope, max_bytes, config, &conflicts_bg)
    })
    .await;
    let out = match result {
        Ok(Ok(msg)) => ToolOutput::ok(msg),
        Ok(Err(err)) => ToolOutput::err(err),
        Err(e) => ToolOutput::err(format!("Checkpoint task failed: {e}")),
    };
    let out = clamp_output_to_bytes(out, max_bytes);
    conflicts.annotate(out, lock_diagnostics, max_bytes).await
}
