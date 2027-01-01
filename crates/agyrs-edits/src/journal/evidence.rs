mod reads;
pub use reads::ReadJournal;

use super::{
    CheckpointScope, Image, Session, delta::ChangeVerification, now_ms, registry, storage,
};
use crate::commit::fs_ops::{
    anchor_workspace_boundary, is_git_internal_path, read_file_bytes_capped,
};
use agyrs_core::paths::{is_safe_private_storage_dir, rel_posix_under, resolve_plugin_data_dir};
use agyrs_core::rev::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const MAX_PROOFS: usize = 4;
const MAX_PROOF_BYTES: usize = 512 * 1024;
const MAX_EVENTS: usize = 8192;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct MarkProof {
    label: String,
    anchor: u64,
    timestamp: u128,
    slot: u8,
    digest: String,
}

impl MarkProof {
    fn filename(&self) -> String {
        format!("mark-{}.json", self.slot)
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalSource {
    Apply,
    Hook,
    Rollback,
    #[default]
    Unknown,
}

pub struct JournalEvent {
    pub transaction: u64,
    pub source: JournalSource,
    pub path: String,
    /// Previous spelling of this entry, if changed. An overwritten destination
    /// can have a different name from the source of the move.
    pub before_path: Option<String>,
    pub renamed_from: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
}

pub struct CheckpointEvidence {
    pub root: PathBuf,
    pub session_key: String,
    pub anchor: u64,
    pub timestamp: Option<u128>,
    pub baseline: Option<Vec<u8>>,
    pub verification: Option<ChangeVerification>,
    pub events: Vec<JournalEvent>,
    pub partial: bool,
}

impl Session {
    pub(super) fn store_proof(&mut self, label: &str, anchor: u64, bytes: &[u8]) -> String {
        if !self.pending.lock().is_empty() {
            return "unavailable (pending transaction)".into();
        }
        if bytes.is_empty() {
            return "unavailable (capture missing or journal changed during capture)".into();
        }
        if bytes.len() > MAX_PROOF_BYTES {
            return format!(
                "unavailable ({} bytes exceeds {MAX_PROOF_BYTES} byte limit)",
                bytes.len()
            );
        }
        if !self.persistent && !cfg!(test) {
            return "unavailable (temporary session)".into();
        }
        // One staging slot keeps the previous inventory intact until meta.json commits.
        let Some(slot) =
            (0..=MAX_PROOFS as u8).find(|slot| self.proofs.iter().all(|proof| proof.slot != *slot))
        else {
            return "unavailable (no free inventory slot)".into();
        };
        let proof = MarkProof {
            label: label.to_owned(),
            anchor,
            timestamp: now_ms(),
            slot,
            digest: sha256_hex(bytes),
        };
        if let Err(err) = storage::write_atomic_file(&self.dir, &proof.filename(), bytes) {
            return format!("unavailable (storage error: {})", err.kind());
        }
        let mut status = String::from("stored");
        // Read only the optional coverage summary. Older and opaque proof payloads are valid.
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Coverage {
            partial: bool,
            reasons: Vec<String>,
            excluded_tracked: bool,
        }
        if let Ok(coverage) = serde_json::from_slice::<Coverage>(bytes) {
            if coverage.partial {
                status.push_str(" [partial]");
                if !coverage.reasons.is_empty() {
                    status.push_str(&format!(" ({})", coverage.reasons.join(", ")));
                }
            }
            if coverage.excluded_tracked {
                status.push_str(" (tracked paths excluded)");
            }
        }
        self.proofs.retain(|proof| proof.label != label);
        if self.proofs.len() >= MAX_PROOFS {
            let evicted = self.proofs.remove(0);
            status.push_str(&format!(" (limit {MAX_PROOFS}, evicted inventory for {} at t{:03}, rollback anchor independent)", evicted.label, evicted.anchor));
        }
        self.proofs.push(proof);
        status
    }

    pub(super) fn load_proof(&self, target: &str, anchor: u64) -> Option<(u128, Vec<u8>)> {
        let proof = self
            .proofs
            .iter()
            .find(|item| item.label == target && item.anchor == anchor)?;
        let path = self.dir.join(proof.filename());
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let (bytes, _) = read_file_bytes_capped(&path, MAX_PROOF_BYTES as u64).ok()?;
        (sha256_hex(&bytes) == proof.digest).then_some((proof.timestamp, bytes))
    }

    fn evidence(
        &self,
        root: &Path,
        target: &str,
        session_key: String,
        verify_session: Option<&str>,
    ) -> Result<CheckpointEvidence, String> {
        let anchor = self.resolve(root, target)?;
        let (timestamp, baseline) = self.load_proof(target, anchor).unzip();
        let mut partial = !self.pending.lock().is_empty();
        let mut previous = anchor;
        let mut events = Vec::new();
        let relative = |path: &Path| {
            rel_posix_under(root, path).filter(|rel| !rel.is_empty() && !is_git_internal_path(path))
        };
        for record in self
            .records
            .iter()
            .filter(|record| record.root == root && record.id > anchor)
        {
            if self.advance_discarded(previous).checked_add(1) != Some(record.id) {
                partial = true;
            }
            previous = record.id;
            for change in &record.changes {
                if events.len() == MAX_EVENTS {
                    partial = true;
                    break;
                }
                // The worktree inventory tracks regular files. A directory
                // replacing a file is a deletion, the reverse is a creation.
                let (before, after) = match (&change.before, &change.after) {
                    (Image::File(a), Image::File(b)) => (Some(a.clone()), Some(b.clone())),
                    (Image::File(a), Image::Absent | Image::Directory) => (Some(a.clone()), None),
                    (Image::Absent | Image::Directory, Image::File(b)) => (None, Some(b.clone())),
                    (Image::Link(_), _) | (_, Image::Link(_)) => {
                        partial = true;
                        continue;
                    }
                    _ => continue,
                };
                let Some(path) = relative(if after.is_some() {
                    &change.after_path
                } else {
                    &change.before_path
                }) else {
                    partial = true;
                    continue;
                };
                let before_path = (before.is_some()
                    && after.is_some()
                    && change.before_path != change.after_path)
                    .then(|| relative(&change.before_path))
                    .flatten();
                let renamed_from = record
                    .renames
                    .iter()
                    .find_map(|(from, to)| {
                        (to == &change.after_path).then(|| relative(from)).flatten()
                    })
                    .or_else(|| before_path.clone());
                events.push(JournalEvent {
                    transaction: record.id,
                    source: record.source,
                    path,
                    before_path,
                    renamed_from,
                    before,
                    after,
                });
            }
        }
        Ok(CheckpointEvidence {
            verification: verify_session
                .filter(|_| baseline.is_some())
                .and_then(|session_id| {
                    ChangeVerification::load(self, root, session_id, target, anchor)
                }),
            root: root.to_owned(),
            session_key,
            anchor,
            timestamp,
            baseline,
            events,
            partial: partial || self.advance_discarded(previous) != self.latest,
        })
    }
}

// A genuinely new scope has head zero. A busy, unsafe or unreadable one has no
// usable head, even if the next writer successfully repairs the checkpoint.
fn checkpoint_dir(
    mut dir: PathBuf,
    root: &Path,
    scope: &CheckpointScope,
) -> Result<Option<PathBuf>, String> {
    for component in ["", "checkpoints", &scope.workspace_key, &scope.session_key] {
        dir.push(component);
        if !is_safe_private_storage_dir(&dir, root) {
            return Err("Checkpoint unavailable or expired for this workspace/session".into());
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err("Checkpoint unavailable or expired for this workspace/session".into()),
        }
    }
    Ok(Some(dir))
}

fn lock_checkpoint(dir: &Path) -> Result<File, String> {
    // A retiring session must close tx.lock before Windows lets it detach the
    // directory. Join the openers' gate until the transaction lock is held.
    let _directories = storage::try_read_directories(dir).map_err(|err| err.to_string())?;
    let lock_path = dir.join("tx.lock");
    if !fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.is_file()) {
        return Err("Checkpoint lock unavailable".into());
    }
    let lock = File::open(lock_path).map_err(|error| error.to_string())?;
    lock.try_lock_shared()
        .map_err(|_| "Checkpoint is busy; retry after the edit completes")?;
    Ok(lock)
}

// Keep tx.lock until the caller has read any sidecar evidence. Only writers
// may create a session, prune history or publish repairs to its metadata.
pub(super) fn open_read_only(
    data: PathBuf,
    root: &Path,
    scope: &CheckpointScope,
    view: storage::ReadView,
) -> Result<Option<(Session, File)>, String> {
    let Some(dir) = checkpoint_dir(data, root, scope)? else {
        return Ok(None);
    };
    let mut session =
        Session::persistent_unopened(&dir, storage::configured_checkpoint_max_bytes());
    session.check_workspace(root)?;
    let lock = lock_checkpoint(&dir)?;
    // Keep the journal alive while observe runs without tx.lock. Older journals
    // may lack a lease; a read-only query must not create one.
    session.owner = storage::try_read_lease(&dir).map_err(|err| err.to_string())?;
    *session.pending.lock() = registry::pending_snapshot(scope);
    session
        .load_records_locked(Some(view))
        .map_err(|error| error.to_string())?;
    Ok(Some((session, lock)))
}

pub fn read_checkpoint_evidence<T>(
    cwd: &Path,
    session_id: Option<&str>,
    target: &str,
    include_verification: bool,
    observe: impl FnOnce(&Path) -> T,
) -> Result<(CheckpointEvidence, T), String> {
    let (_, root) = anchor_workspace_boundary(cwd);
    let session_id = registry::resolve_session_id(&root, session_id);
    let scope = registry::resolve_scope(&root, Some(&session_id));
    let verify_session = include_verification.then_some(session_id.as_str());
    let Some(data) = resolve_plugin_data_dir() else {
        let (latest, mut evidence) = registry::peek_session(&scope, |session| {
            session
                .evidence(&root, target, scope.session_key.clone(), verify_session)
                .map(|evidence| (session.latest, evidence))
        })
        .ok_or_else(|| "Checkpoint session unavailable".to_string())??;
        let current = observe(&root);
        evidence.partial |=
            registry::peek_session(&scope, |session| session.latest) != Some(latest);
        return Ok((evidence, current));
    };
    let (session, lock) = open_read_only(data, &root, &scope, storage::ReadView::Changes)?
        .ok_or_else(|| {
            "Checkpoint unavailable or expired for this workspace/session".to_string()
        })?;
    let mut evidence = session.evidence(&root, target, scope.session_key, verify_session)?;
    drop(lock);
    let current = observe(&root);
    let stable = lock_checkpoint(&session.dir)
        .is_ok_and(|_lock| matches!(session.persistent_changed_locked(), Ok(false)));
    evidence.partial |= !stable;
    Ok((evidence, current))
}
