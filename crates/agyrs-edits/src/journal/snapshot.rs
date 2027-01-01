use super::{Change, Image, Session, digest};
use crate::commit::fs_ops::{
    canonicalize_link_path, collect_writable_roots, is_path_within_dir, is_within_boundary_root,
    read_file_bytes_capped,
};
use crate::commit::identity::entry_path_key;
use agyrs_core::paths::{has_windows_ntfs_ads, is_windows_unc_path, resolve_checked_path};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) struct RestoreScope<'a> {
    pub(super) norm_root: &'a Path,
    pub(super) canon_root: &'a Path,
    pub(super) allow_outside_cwd: bool,
    pub(super) extra_writable_dirs: &'a [PathBuf],
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub(super) struct RollbackRange {
    pub(super) first_tx: u64,
    pub(super) last_tx: u64,
    pub(super) kept_baseline: u64,
}

impl RollbackRange {
    pub(super) fn format_clause(self, transactions: &[(u64, u128)], selected: bool) -> String {
        let scope = if selected { "selected paths in " } else { "" };
        let range = if self.first_tx == self.last_tx {
            format!("t{:03}", self.first_tx)
        } else if self.last_tx - self.first_tx + 1 == transactions.len() as u64 {
            format!("t{:03}..=t{:03}", self.first_tx, self.last_tx)
        } else {
            // Path filters and discarded transactions can leave gaps in the range.
            let mut ids = transactions
                .iter()
                .take(8)
                .map(|(id, _)| format!("t{id:03}"))
                .collect::<Vec<_>>();
            if transactions.len() > ids.len() {
                ids.push(format!(
                    "+{} more transactions",
                    transactions.len() - ids.len()
                ));
            }
            ids.join(", ")
        };
        let kept = if self.kept_baseline == 0 {
            "initial baseline kept".to_string()
        } else {
            format!("t{:03} kept", self.kept_baseline)
        };
        format!("{scope}{range} ({kept})")
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct RollbackOptions<'a> {
    pub(super) force: bool,
    pub(super) dry_run: bool,
    pub(super) range: Option<RollbackRange>,
    pub(super) request: Option<&'a super::actions::Request>,
}

pub(super) struct SessionSnapshot {
    pub(super) dir: PathBuf,
    pub(super) latest: u64,
    pub(super) transactions: Vec<(u64, u128)>,
    pub(super) renames: Vec<(PathBuf, PathBuf)>,
    pub(super) limit: usize,
    pub(super) blob_sizes: HashMap<String, usize>,
    pub(super) changes: Vec<Change>,
    pub(super) range: Option<RollbackRange>,
}

pub(super) fn snapshot_from_session(
    s: &Session,
    changes: Vec<Change>,
    range: Option<RollbackRange>,
) -> SessionSnapshot {
    let mut blob_sizes = HashMap::new();
    for c in &changes {
        if let Image::File(hash) = &c.before
            && let Some(&(size, _)) = s.blobs.get(hash)
        {
            blob_sizes.insert(hash.clone(), size);
        }
    }
    let mut transactions = Vec::new();
    let mut renames = Vec::new();
    if let Some(range) = range {
        let selected: BTreeMap<String, &Change> = changes
            .iter()
            .map(|c| (entry_path_key(&c.after_path), c))
            .collect();
        let mut origins: BTreeMap<String, (&PathBuf, &PathBuf)> = BTreeMap::new();
        for record in s
            .records
            .iter()
            .filter(|r| (range.first_tx..=range.last_tx).contains(&r.id))
        {
            // Resolve all sources before publishing destinations, including
            // swaps. Consecutive moves carry the original name forward.
            let moves: Vec<_> = record
                .renames
                .iter()
                .map(|(from, to)| {
                    let origin = origins
                        .remove(&entry_path_key(from))
                        .map_or(from, |(o, _)| o);
                    (entry_path_key(to), (origin, to))
                })
                .collect();
            let mut touched = false;
            for change in &record.changes {
                let key = entry_path_key(&change.after_path);
                let start = selected.get(&key);
                touched |= start.is_some();
                // Deleting or restoring a destination ends its previous move.
                // Later writes to either name cannot revive that move.
                if matches!(change.after, Image::Absent | Image::Directory)
                    || start.is_some_and(|c| change.matches_after(&c.before, Some(&c.before_path)))
                {
                    origins.remove(&key);
                }
            }
            if touched {
                transactions.push((record.id, record.time_ms));
            }
            origins.extend(moves);
        }
        for (to_key, (from, to)) in origins {
            let from_key = entry_path_key(from);
            // Same-key case-only renames live on one Change entry and are
            // already rendered from `before_path -> after_path` in `summarize_snapshot`.
            if from != to
                && from_key != to_key
                && selected.contains_key(&from_key)
                && selected.contains_key(&to_key)
            {
                renames.push((from.clone(), to.clone()));
            }
        }
    }
    SessionSnapshot {
        dir: s.dir.clone(),
        latest: s.latest,
        transactions,
        renames,
        limit: s.limit,
        blob_sizes,
        changes,
        range,
    }
}

pub(super) fn resolve_selected_keys(
    scope: RestoreScope<'_>,
    paths: Option<&[String]>,
) -> Result<Option<BTreeSet<String>>, String> {
    let RestoreScope {
        norm_root,
        canon_root,
        allow_outside_cwd,
        extra_writable_dirs,
    } = scope;
    if paths.is_some_and(|p| p.is_empty() || p.len() > 500 || p.iter().any(|p| p.trim().is_empty()))
    {
        return Err("paths must contain 1-500 file paths".into());
    }
    let Some(paths) = paths else {
        return Ok(None);
    };
    let roots = (!allow_outside_cwd)
        .then(|| collect_writable_roots((norm_root, canon_root), extra_writable_dirs))
        .transpose()?;
    let mut keys = BTreeSet::new();
    for raw in paths {
        let path = resolve_checked_path(raw, norm_root)?;
        if has_windows_ntfs_ads(&path.to_string_lossy()) {
            return Err(format!(
                "Windows NTFS alternate data stream path is not allowed: {raw}"
            ));
        }
        let entry = if let Some(roots) = roots.as_deref() {
            // Only probe parents inside an authorized spelling. A delete/rename
            // checkpoint records a leaf symlink as an entry, never as its referent.
            if is_windows_unc_path(&path.to_string_lossy())
                && !roots.iter().any(|(norm, canon)| {
                    is_path_within_dir(&path, norm) || is_path_within_dir(&path, canon)
                })
            {
                return Err(format!(
                    "Path outside workspace and configured writable directories: {raw}"
                ));
            }
            let entry = canonicalize_link_path(&path);
            if !roots.iter().any(|(norm, canon)| {
                is_within_boundary_root(&path, norm, canon, is_path_within_dir(&entry, canon))
            }) {
                return Err(format!(
                    "Path outside workspace and configured writable directories: {raw}"
                ));
            }
            if !roots.iter().any(|(norm, canon)| {
                let canon_ok = is_path_within_dir(&entry, canon);
                is_within_boundary_root(&path, norm, canon, canon_ok) && canon_ok
            }) {
                return Err(format!(
                    "Checkpoint path resolves outside its authorized directory: {raw}"
                ));
            }
            entry
        } else {
            canonicalize_link_path(&path)
        };
        keys.insert(entry_path_key(&entry));
    }
    Ok(Some(keys))
}

pub(super) fn since_selected(
    s: &Session,
    canon_root: &Path,
    id: u64,
    selected: Option<BTreeSet<String>>,
    force: bool,
    rolling: bool,
) -> Result<(Vec<Change>, Option<RollbackRange>), String> {
    let mut net: BTreeMap<String, Change> = BTreeMap::new();
    let mut touched_tx: BTreeSet<u64> = BTreeSet::new();
    for record in s
        .records
        .iter()
        .filter(|r| r.id > id && r.root == canon_root)
    {
        for change in &record.changes {
            let key = entry_path_key(&change.after_path);
            if selected.as_ref().is_some_and(|p| !p.contains(&key)) {
                continue;
            }
            if rolling && s.pending.lock().contains(&record.id) {
                return Err(format!(
                    "t{:03} is still running inline verify; retry after it finishes",
                    record.id
                ));
            }
            touched_tx.insert(record.id);
            if let Some(previous) = net.get_mut(&key) {
                if rolling
                    && !force
                    && !previous.matches_after(&change.before, Some(&change.before_path))
                {
                    return Err(format!(
                        "Conflict: {} was changed outside this session between transactions. No files restored.",
                        change.before_path.display()
                    ));
                }
                previous.after = change.after.clone();
                previous.after_path = change.after_path.clone();
            } else {
                net.insert(key, change.clone());
            }
        }
    }
    if let Some(sel) = selected
        && let Some(missing) = sel.iter().find(|key| !net.contains_key(*key))
    {
        return Err(format!(
            "Path has no changes since this checkpoint: {missing}"
        ));
    }
    if !rolling {
        // Select rename hints from net differences only. Rollback still needs
        // every touched path for conflict checks and preview binding.
        net.retain(|_, c| !c.matches_after(&c.before, Some(&c.before_path)));
    }
    let range = match (touched_tx.first().copied(), touched_tx.last().copied()) {
        (Some(first_tx), Some(last_tx)) => Some(RollbackRange {
            first_tx,
            last_tx,
            kept_baseline: id,
        }),
        _ => None,
    };
    Ok((net.into_values().collect(), range))
}

pub(super) fn bytes_for_dir(dir: &Path, limit: usize, image: &Image) -> Result<Vec<u8>, String> {
    match image {
        Image::Absent => Ok(Vec::new()),
        Image::Directory => Ok(b"(directory)\n".to_vec()),
        Image::Link(path) => Ok(format!("symlink -> {}\n", path.display()).into_bytes()),
        Image::File(hash) => {
            let (bytes, _) = read_file_bytes_capped(&dir.join(hash), limit as u64)
                .map_err(|_| "Unreadable checkpoint blob".to_owned())?;
            if digest(&bytes).map_err(|e| e.to_string())? != *hash {
                return Err("Checkpoint blob hash mismatch; no files restored".into());
            }
            Ok(bytes)
        }
    }
}

pub(super) fn preview(before: &[u8], after: &[u8], path: &Path, max: usize) -> String {
    // Avoid running a quadratic text diff or decoding megabytes just to generate an inline preview.
    if before.len().max(after.len()) > 128 * 1024 || before.contains(&0) || after.contains(&0) {
        return format!(
            "{}: {} -> {} bytes",
            path.display(),
            before.len(),
            after.len()
        );
    }
    let (Ok(old), Ok(new)) = (std::str::from_utf8(before), std::str::from_utf8(after)) else {
        return format!(
            "{}: {} -> {} bytes",
            path.display(),
            before.len(),
            after.len()
        );
    };
    let d = similar::TextDiff::configure()
        .timeout(std::time::Duration::from_millis(50))
        .diff_lines(old, new);
    let p = path.to_string_lossy();
    let text = d
        .unified_diff()
        .context_radius(2)
        .header(&p, &p)
        .to_string();
    agyrs_core::budget::truncate_with_byte_notice(&text, max)
}

pub(super) fn summarize_snapshot(snapshot: &SessionSnapshot, max: usize) -> Result<String, String> {
    if snapshot.changes.is_empty() {
        return Ok("No changes since checkpoint.".into());
    }
    let mut out = String::from("Changes since checkpoint:");
    for (from, to) in &snapshot.renames {
        if out.len() >= max {
            break;
        }
        out.push_str(&format!("\n{} -> {}", from.display(), to.display()));
    }
    for c in &snapshot.changes {
        let rem = max.saturating_sub(out.len());
        if rem < 80 {
            out.push_str("\n...");
            break;
        }
        out.push('\n');
        if c.before_path != c.after_path
            && !matches!(c.before, Image::Absent)
            && !matches!(c.after, Image::Absent)
        {
            out.push_str(&format!(
                "{} -> {}\n",
                c.before_path.display(),
                c.after_path.display()
            ));
        }
        let diff = preview(
            &bytes_for_dir(&snapshot.dir, snapshot.limit, &c.before)?,
            &bytes_for_dir(&snapshot.dir, snapshot.limit, &c.after)?,
            &c.after_path,
            rem,
        );
        if diff.is_empty() {
            out.push_str(&format!("{}: changed file entry", c.after_path.display()));
        } else {
            out.push_str(&diff);
        }
    }
    Ok(out)
}
