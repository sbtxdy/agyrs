//! Session-scoped checkpoint history. Full byte hashes protect manual edits, including encoding changes.
mod actions;
mod capture;
pub mod delta;
mod evidence;
mod external;
mod recorded;
mod registry;
mod restore;
mod snapshot;
mod storage;
#[cfg(test)]
mod tests;

use crate::types::PlannedWrite;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_posix_path};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) use actions::AutoMark;
#[cfg(test)]
pub(crate) use actions::run_checkpoint_with_outside_cwd;
#[cfg(test)]
pub(in crate::journal) use actions::{Action, Request};
pub use actions::{
    run_checkpoint, run_checkpoint_with_evidence_and_mutation,
    run_checkpoint_with_services_and_mutation,
};
#[cfg(test)]
pub(crate) use actions::{run_checkpoint_with_evidence, run_checkpoint_with_services};
pub use evidence::{
    CheckpointEvidence, JournalEvent, JournalSource, ReadJournal, read_checkpoint_evidence,
};
pub use external::{
    ExternalBeforeSnapshot, capture_external_before_blob, check_read_only_path,
    commit_external_after_snapshot, commit_external_batch, external_batch_transaction,
};
pub(crate) use recorded::{Recorded, verify_inline_rollback};
#[cfg(test)]
pub(crate) use registry::has_ephemeral_checkpoints;
pub(crate) use registry::{CheckpointScope, bind_checkpoint, checked_session_id, resolve_scope};
#[cfg(test)]
pub(crate) use registry::{cleanup_test_workspace_checkpoints, has_active_checkpoints};
pub use registry::{close_checkpoint_session, register_workspace_session, resolve_session_id};
#[cfg(test)]
pub(in crate::journal) use registry::{evict_scope_from_registry, with_session_in};
pub use storage::sweep_orphan_tx_dirs;

pub const CHECKPOINT_KEYS: &[&str] = &[
    "action",
    "cwd",
    "label",
    "target",
    "paths",
    "dry_run",
    "plan_rev",
    "force",
    "session_id",
];

#[derive(Default)]
struct Session {
    dir: PathBuf,
    owner: Option<File>,
    persistent: bool,
    latest: u64,
    floor: u64,
    bytes: usize,
    limit: usize,
    records: VecDeque<Record>,
    blobs: HashMap<String, (usize, usize)>,
    pending_deletions: BTreeMap<String, usize>,
    discarded: BTreeSet<u64>,
    pending: PendingVerifications,
    labels: BTreeMap<(PathBuf, String), u64>,
    proofs: Vec<evidence::MarkProof>,
    last_meta_bytes: Vec<u8>,
}

// Process-local only. A verifier can finish (or be cancelled) without taking
// the session or transaction locks, even when another process owns tx.lock.
type PendingVerifications = std::sync::Arc<parking_lot::Mutex<BTreeSet<u64>>>;

impl Drop for Session {
    fn drop(&mut self) {
        self.owner.take();
        if !self.persistent && !self.dir.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

pub(super) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

pub(super) fn digest(bytes: &[u8]) -> io::Result<String> {
    Ok(agyrs_core::rev::sha256_hex(bytes))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum Image {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Change {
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

    // Windows lookup keys intentionally fold case. A present entry also owns
    // its exact spelling, while two absent entries have no spelling to compare.
    fn matches_after(&self, image: &Image, path: Option<&Path>) -> bool {
        self.after.same_content(image)
            && (matches!(image, Image::Absent) || path == Some(self.after_path.as_path()))
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Record {
    id: u64,
    root: PathBuf,
    time_ms: u128,
    changes: Vec<Change>,
    #[serde(default)]
    source: JournalSource,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    renames: Vec<(PathBuf, PathBuf)>,
    /// Digest of a stable host call ID. Older readers ignore this optional field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hook_batch: Option<String>,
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

fn record_in_session(
    session: &mut Session,
    root: &Path,
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
    removed_dirs: &[PathBuf],
) -> io::Result<u64> {
    session.record_as(
        root,
        plans,
        created_dirs,
        removed_dirs,
        JournalSource::Rollback,
    )
}

impl Session {
    pub(crate) fn has_active_entries(&self) -> bool {
        self.records.iter().any(|r| r.id > self.floor)
            || self.labels.values().any(|&anchor| anchor >= self.floor)
    }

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

    pub(super) fn advance_discarded(&self, mut cursor: u64) -> u64 {
        while let Some(next) = cursor.checked_add(1)
            && self.discarded.contains(&next)
        {
            cursor = next;
        }
        cursor
    }

    pub(super) fn expire_through_in_memory(&mut self, id: u64) {
        self.floor = self.floor.max(id);
        self.discarded.retain(|&tx| tx > self.floor);
        self.labels.retain(|_, anchor| *anchor >= self.floor);
        let expired_ids: Vec<u64> = self
            .records
            .iter()
            .filter(|r| r.id < self.floor)
            .map(|r| r.id)
            .collect();
        for expired_id in expired_ids {
            self.remove_record_no_meta(expired_id);
            self.pending.lock().remove(&expired_id);
        }
    }

    fn remove_record_no_meta(&mut self, id: u64) {
        let prev = self.persistent;
        self.persistent = false;
        self.remove_record(id);
        self.persistent = prev;
    }

    fn expire_through(&mut self, id: u64) {
        self.expire_through_in_memory(id);
        let _ = self.write_meta_locked();
    }

    fn record(
        &mut self,
        root: &Path,
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        removed_dirs: &[PathBuf],
    ) -> io::Result<u64> {
        self.record_as(
            root,
            plans,
            created_dirs,
            removed_dirs,
            JournalSource::Apply,
        )
    }

    fn record_as(
        &mut self,
        root: &Path,
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        removed_dirs: &[PathBuf],
        source: JournalSource,
    ) -> io::Result<u64> {
        self.latest += 1;
        let id = self.latest;
        let result =
            capture::Capture::from_plans(id, root.to_owned(), plans, created_dirs, removed_dirs)
                .and_then(|mut batch| {
                    batch.record.source = source;
                    self.store(batch)
                });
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
                let rollback = if *id < self.floor {
                    "expired"
                } else {
                    "retained"
                };
                let inventory = if self.load_proof(label, *id).is_some() {
                    "stored"
                } else {
                    "unavailable"
                };
                out.push_str(&format!(
                    "\n  {label} -> t{id:03} [rollback={rollback}, inventory={inventory}]"
                ));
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

pub(super) fn parse_id(s: &str) -> Option<u64> {
    s.strip_prefix('t')?.parse().ok()
}
