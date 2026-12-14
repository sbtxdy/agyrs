//! Bounded journal evidence for the prior-read hook. A stored Apply
//! record alone does not distinguish success from pending verify or partial writes.

use super::{JournalSource, checkpoint_dir, lock_checkpoint};
use crate::commit::fs_ops::{anchor_workspace_boundary, is_git_internal_path};
use crate::journal::{CheckpointScope, Image, Record, Recorded, registry, storage};
use crate::types::{EditEffects, VerifyStatus};
use agyrs_core::ToolOutput;
use agyrs_core::encoding::{
    RequestedEncoding, decode_text_buffer_with_gb_fallback, normalize_crlf_cow,
};
use agyrs_core::paths::{
    rel_posix_under, resolve_plugin_data_dir, short_str_hash, to_windows_io_path,
};
use agyrs_core::rev::{content_rev, sha256_hex};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_TRANSACTIONS: u64 = 32;
const MAX_METADATA: u64 = 256 * 1024;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const COMPLETIONS: &str = "read-applied-v1.json";

fn read_private(path: &Path, limit: u64) -> Option<Vec<u8>> {
    // Commit-side sharing retries alone can exceed the hook's 60 ms budget.
    let path = to_windows_io_path(path);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 == meta.len()).then_some(bytes)
}

fn completions(dir: &Path) -> BTreeMap<u64, String> {
    read_private(&dir.join(COMPLETIONS), 4096)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn confirm_apply(scope: &CheckpointScope, id: u64) -> Option<()> {
    let (dir, root, digest) = registry::peek_session(scope, |session| {
        let record = session
            .records
            .iter()
            .rev()
            .find(|record| record.id == id)?;
        if !session.persistent
            || record.source != JournalSource::Apply
            || id <= session.floor
            || record.disk_bytes > MAX_METADATA as usize
        {
            return None;
        }
        Some((
            session.dir.clone(),
            record.root.clone(),
            sha256_hex(&serde_json::to_vec(record).ok()?),
        ))
    })??;
    // A hook runs in another process and cannot see the verifier's pending set.
    // Bind success to the exact immutable transaction, never just a reusable id.
    if checkpoint_dir(resolve_plugin_data_dir()?, &root, scope).ok()?? != dir {
        return None;
    }
    let lock = File::options()
        .read(true)
        .write(true)
        .open(dir.join("tx.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    let mut confirmed = completions(&dir);
    confirmed.insert(id, digest);
    while confirmed.len() > MAX_TRANSACTIONS as usize {
        confirmed.pop_first();
    }
    storage::write_atomic_file(&dir, COMPLETIONS, &serde_json::to_vec(&confirmed).ok()?).ok()
}

fn completed(output: &ToolOutput) -> bool {
    let Some(data) = &output.structured_content else {
        return false;
    };
    !output.is_error
        && data["effects"] == EditEffects::Applied.as_str()
        && data["rollback"] == "not_run"
        && (data["verify_status"] == VerifyStatus::NotRun.as_str()
            || data["verify_status"] == VerifyStatus::Passed.as_str())
}

impl Recorded {
    /// Called after the final effects and verification result are known, outside
    /// the commit and file locks. Missing proof only costs a drift notification.
    pub(crate) async fn finish_read_tracking(self, output: ToolOutput) -> ToolOutput {
        if completed(&output)
            && let (Some(scope), Some(id)) = (self.scope().cloned(), self.id())
            && scope.session_key != short_str_hash("default")
        {
            let _ = tokio::task::spawn_blocking(move || confirm_apply(&scope, id)).await;
        }
        output
    }
}

fn metadata(dir: &Path) -> Option<storage::SessionMeta> {
    let bytes = read_private(&dir.join("meta.json"), MAX_METADATA)?;
    let meta: storage::SessionMeta = serde_json::from_slice(&bytes).ok()?;
    let next = meta.latest.checked_add(1)?;
    // A completed index can outlive a failed meta.json replacement. Do not infer
    // a stale head while waiting for normal journal recovery to reconcile it.
    (meta.version == storage::SESSION_META_VERSION
        && meta.floor <= meta.latest
        && !dir.join(format!("t{next:03}.json")).try_exists().ok()?)
    .then_some(meta)
}

/// Only the contiguous tail after a read can establish ownership. The hook
/// cannot afford to reload the entire checkpoint store on every invocation.
pub struct ReadJournal {
    root: PathBuf,
    records: Vec<Record>,
    unconfirmed: BTreeSet<u64>,
    blobs: BTreeMap<String, Vec<u8>>,
}

impl ReadJournal {
    /// Snapshot after reading, so a concurrent commit is never replayed as a
    /// later edit. Missing history and a new (empty) session are distinct.
    pub fn anchor(cwd: &Path, session: &str) -> Option<u64> {
        let (_, root) = anchor_workspace_boundary(cwd);
        let scope = registry::resolve_scope(&root, Some(session));
        let Some(dir) = checkpoint_dir(resolve_plugin_data_dir()?, &root, &scope).ok()? else {
            return Some(0);
        };
        let _lock = lock_checkpoint(&dir).ok()?;
        Some(metadata(&dir)?.latest)
    }

    pub fn since(cwd: &Path, session: &str, anchor: u64, deadline: Instant) -> Option<Self> {
        if Instant::now() >= deadline {
            return None;
        }
        let (_, root) = anchor_workspace_boundary(cwd);
        let scope = registry::resolve_scope(&root, Some(session));
        let dir = checkpoint_dir(resolve_plugin_data_dir()?, &root, &scope).ok()??;
        let _lock = lock_checkpoint(&dir).ok()?;
        let meta = metadata(&dir)?;
        let floor = anchor
            .max(meta.floor)
            .max(meta.latest.saturating_sub(MAX_TRANSACTIONS));
        if floor >= meta.latest {
            return None;
        }
        let confirmed = completions(&dir);
        let mut journal = Self {
            root,
            records: Vec::new(),
            unconfirmed: registry::pending_snapshot(&scope),
            blobs: BTreeMap::new(),
        };
        let mut remaining = MAX_BYTES;
        for id in (floor + 1..=meta.latest).rev() {
            if meta.discarded.contains(&id) || Instant::now() >= deadline {
                break;
            }
            let Some(bytes) = read_private(
                &dir.join(format!("t{id:03}.json")),
                MAX_METADATA.min(remaining),
            ) else {
                break;
            };
            remaining -= bytes.len() as u64;
            let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
                break;
            };
            if record.id != id
                || record.root != journal.root
                || record.changes.is_empty()
                || record.time_ms > meta.updated_at_ms
            {
                break;
            }
            // Retain unconfirmed paths so only their watches lose proof.
            let confirmed_source = match record.source {
                // A call ID only deduplicates delivery. The post-tool disk
                // snapshot can include writes that raced the host edit.
                JournalSource::Hook => true,
                JournalSource::Apply => confirmed.get(&id) == Some(&sha256_hex(&bytes)),
                _ => false,
            };
            if !confirmed_source {
                journal.unconfirmed.insert(id);
            }
            if !journal.unconfirmed.contains(&id)
                && journal
                    .load_blobs(&dir, &record, &mut remaining, deadline)
                    .is_none()
            {
                break;
            }
            journal.records.push(record);
        }
        journal.records.reverse();
        (!journal.records.is_empty()).then_some(journal)
    }

    fn load_blobs(
        &mut self,
        dir: &Path,
        record: &Record,
        remaining: &mut u64,
        deadline: Instant,
    ) -> Option<()> {
        for hash in record.blob_hashes() {
            if self.blobs.contains_key(hash) {
                continue;
            }
            if hash.len() != 64
                || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                || Instant::now() >= deadline
            {
                return None;
            }
            let bytes = read_private(&dir.join(hash), *remaining)?;
            if sha256_hex(&bytes) != hash {
                return None;
            }
            *remaining -= bytes.len() as u64;
            self.blobs.insert(hash.to_owned(), bytes);
        }
        Some(())
    }

    /// Return the examined head and whether all in-place edits connect the
    /// observed revisions. A broken before/after link proves drift even if a
    /// later edit reinstates the original text. None means no usable evidence.
    pub fn matches_read(
        &self,
        anchor: u64,
        timestamp: u64,
        path: &str,
        encoding: RequestedEncoding,
        read_rev: &str,
        disk_rev: &str,
    ) -> Option<(u64, bool)> {
        if self.records.first()?.id > anchor.checked_add(1)? {
            return None;
        }
        let target = self.root.join(path);
        if is_git_internal_path(&target) || rel_posix_under(&self.root, &target)?.is_empty() {
            return None;
        }
        let text_rev = |hash: &str| {
            let text =
                decode_text_buffer_with_gb_fallback(self.blobs.get(hash)?, path, encoding, true)
                    .ok()?;
            Some(content_rev(&normalize_crlf_cow(&text.raw_content)))
        };
        let head = self.records.last()?.id;
        let mut previous: Option<&str> = None;
        for record in self.records.iter().filter(|record| record.id > anchor) {
            if record
                .renames
                .iter()
                .any(|(from, to)| from == &target || to == &target)
            {
                return None;
            }
            let mut matching = record
                .changes
                .iter()
                .filter(|change| change.before_path == target || change.after_path == target);
            let Some(change) = matching.next() else {
                continue;
            };
            if self.unconfirmed.contains(&record.id)
                || record.time_ms < u128::from(timestamp)
                || matching.next().is_some()
                || change.before_path != change.after_path
            {
                return None;
            }
            let (Image::File(before), Image::File(after)) = (&change.before, &change.after) else {
                return None;
            };
            let linked = match previous {
                Some(hash) => hash == before.as_str(),
                None => text_rev(before)? == read_rev,
            };
            if !linked {
                return Some((head, false));
            }
            previous = Some(after);
        }
        Some((head, text_rev(previous?)? == disk_rev))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{capture_external_before_blob, commit_external_after_snapshot};
    use crate::tests::{TestDir, isolated_plugin_data};
    use crate::types::with_edit_state;
    use std::time::Duration;

    #[test]
    fn only_successful_final_receipts_confirm_an_apply() {
        let receipt = |effects, status| with_edit_state(ToolOutput::ok(""), effects, status);
        for status in [VerifyStatus::NotRun, VerifyStatus::Passed] {
            let mut output = receipt(EditEffects::Applied, status);
            assert!(completed(&output));
            output.is_error = true;
            assert!(!completed(&output));
        }
        for status in [
            VerifyStatus::Failed,
            VerifyStatus::TimedOut,
            VerifyStatus::Running,
            VerifyStatus::Skipped,
        ] {
            assert!(!completed(&receipt(EditEffects::Applied, status)));
        }
        for effects in [
            EditEffects::Partial,
            EditEffects::Unknown,
            EditEffects::None,
        ] {
            assert!(!completed(&receipt(effects, VerifyStatus::NotRun)));
        }
        assert!(!completed(&ToolOutput::ok("")));
    }

    #[test]
    fn missing_pending_and_corrupt_records_break_the_read_chain() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let workspace = TestDir::new("read-evidence");
        let root = workspace.path();
        let path = root.join("file.txt");
        let other = root.join("other.txt");
        let session = "alpha";
        let deadline = || Instant::now() + Duration::from_secs(5);
        let load = || ReadJournal::since(root, session, 0, deadline());
        let match_path = |name, anchor, time| {
            load()?.matches_read(
                anchor,
                time,
                name,
                RequestedEncoding::Auto,
                &content_rev("one\n"),
                &content_rev("two\n"),
            )
        };
        let expected = |anchor, time| match_path("file.txt", anchor, time);
        assert_eq!(ReadJournal::anchor(root, session), Some(0));
        for target in [&other, &path] {
            fs::write(target, "\u{feff}one\r\n").expect("seed");
            let before = capture_external_before_blob(root, Some(session), target).expect("before");
            fs::write(target, "two\r\n").expect("edit");
            commit_external_after_snapshot(root, Some(session), target, before).expect("commit");
        }
        let after = Some((2, true));
        assert_eq!(expected(0, 0), after);
        assert_eq!(expected(2, 0), None, "cannot replay a pre-read transaction");
        assert_eq!(expected(0, u64::MAX), None, "predates this read");
        assert!(ReadJournal::since(root, "beta", 0, deadline()).is_none());
        assert!(ReadJournal::since(&root.join("nested"), session, 0, deadline()).is_none());

        let (_, canonical) = anchor_workspace_boundary(root);
        let scope = registry::resolve_scope(&canonical, Some(session));
        let dir = registry::peek_session(&scope, |s| {
            s.pending.lock().insert(2);
            s.dir.clone()
        })
        .expect("active session");
        assert_eq!(expected(0, 0), None, "pending edit on the watched path");
        assert_eq!(
            match_path("other.txt", 0, 0),
            after,
            "unrelated pending edit"
        );
        registry::evict_scope_from_registry(&canonical, Some(session));
        assert_eq!(expected(0, 0), after, "cold reader");
        let lock = File::options()
            .read(true)
            .write(true)
            .open(dir.join("tx.lock"))
            .expect("lock file");
        lock.try_lock().expect("exclusive lock");
        assert_eq!(ReadJournal::anchor(root, session), None);
        assert!(load().is_none());
        drop(lock);

        let first = dir.join("t001.json");
        fs::rename(&first, dir.join("missing")).expect("simulate a gap");
        assert_eq!(
            expected(0, 0),
            None,
            "missing transaction could have touched this path"
        );
        assert_eq!(expected(1, 0), after, "the gap precedes this read");
        fs::rename(dir.join("missing"), first).expect("restore index");
        fs::write(dir.join(sha256_hex(b"two\r\n")), b"bad").expect("corrupt blob");
        assert!(load().is_none());
    }
}
