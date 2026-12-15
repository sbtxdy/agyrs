//! Fast pure-Rust Git ODB reader (`gix-odb`) with automatic `git cat-file --batch` fallback.

pub(super) mod evidence;

use super::git::{
    GIT_SHOW_TIMEOUT_MS, MAX_AST_FILE_BYTES, fetch_git_blob, hardened_git_command,
    map_decoded_text, remaining_timeout_ms,
};
use crate::workspace_io::regular_file_fingerprint;
use agyrs_core::encoding::{
    BoundedTextRead, RequestedEncoding, TextEncodingError, decode_text_buffer, decode_text_vec,
    read_text_file_bounded,
};
use agyrs_core::git::resolve_git_dirs_from_entry;
use agyrs_core::paths::{canonicalize_best_effort, find_git_root};
use agyrs_core::workspace::{FileFingerprint, RepoHandle};
use gix_object::Find as _;
use rayon::prelude::*;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub(super) struct GitDirs {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub objects_dir: PathBuf,
}

pub(super) struct BlobFetchRequest {
    pub spec: String,
    pub oid_hex: Option<String>,
}

fn has_custom_git_env() -> bool {
    const VARS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
    ];
    VARS.iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

fn read_small_text_file(path: &Path, max_bytes: usize) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

pub(super) fn resolve_git_dirs(repo_root: &Path) -> Option<GitDirs> {
    if has_custom_git_env() {
        return None;
    }
    let resolved = resolve_git_dirs_from_entry(&repo_root.join(".git"))?;
    let objects_dir = resolved.common_dir.join("objects");
    objects_dir.is_dir().then_some(GitDirs {
        git_dir: resolved.git_dir,
        common_dir: resolved.common_dir,
        objects_dir,
    })
}

/// Fast pure-Rust repository root lookup avoiding `git rev-parse --show-toplevel` on normal repos.
pub(super) fn try_fast_repo_root(cwd: &Path) -> Option<PathBuf> {
    if has_custom_git_env() {
        return None;
    }
    let canon = canonicalize_best_effort(cwd);
    if canon
        .components()
        .any(|c| matches!(c, Component::Normal(s) if s == ".git"))
    {
        return None;
    }
    let root = find_git_root(&canon)?;
    let dirs = resolve_git_dirs(&root)?;
    if !dirs.git_dir.join("HEAD").is_file() {
        return None;
    }
    Some(canonicalize_best_effort(&root))
}

/// Fast pure-Rust check confirming whether `HEAD` points to an existing commit.
/// Returns `None` if uncertain (e.g. unborn branch or reftable) so callers fall back to `git`.
pub(super) fn try_fast_has_head(repo_root: &Path) -> Option<bool> {
    let dirs = resolve_git_dirs(repo_root)?;
    let head_raw = read_small_text_file(&dirs.git_dir.join("HEAD"), 8 * 1024)?;
    let trimmed = head_raw.trim();
    if is_full_hex_oid(trimmed) {
        return Some(true);
    }
    let ref_name = trimmed.strip_prefix("ref:")?.trim();
    if ref_name.is_empty() {
        return None;
    }
    if dirs.git_dir.join(ref_name).is_file() || dirs.common_dir.join(ref_name).is_file() {
        return Some(true);
    }
    let packed = read_small_text_file(&dirs.common_dir.join("packed-refs"), 4 * 1024 * 1024)?;
    lookup_packed_ref_oid(Some(&packed), ref_name).map(|_| true)
}

fn is_full_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn lookup_packed_ref_oid(packed_refs: Option<&str>, ref_name: &str) -> Option<String> {
    let packed = packed_refs?;
    let needle = format!(" {ref_name}");
    packed
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .find(|l| !l.starts_with('#') && !l.starts_with('^') && l.ends_with(&needle))
        .and_then(|l| l.split_whitespace().next())
        .filter(|oid| is_full_hex_oid(oid))
        .map(str::to_string)
}

fn resolve_ref_file_oid(
    dirs: &GitDirs,
    packed_refs: Option<&str>,
    ref_path: &str,
    depth: u8,
) -> Option<String> {
    if depth > 4 || ref_path.is_empty() || ref_path.contains("..") {
        return None;
    }
    if let Some(raw) = read_small_text_file(&dirs.git_dir.join(ref_path), 256)
        .or_else(|| read_small_text_file(&dirs.common_dir.join(ref_path), 256))
    {
        let trimmed = raw.trim();
        if is_full_hex_oid(trimmed) {
            return Some(trimmed.to_string());
        }
        if let Some(target) = trimmed.strip_prefix("ref:").map(str::trim) {
            return resolve_ref_file_oid(dirs, packed_refs, target, depth + 1);
        }
        return None;
    }
    lookup_packed_ref_oid(packed_refs, ref_path)
}

fn resolve_named_ref_oid(dirs: &GitDirs, packed_refs: Option<&str>, name: &str) -> Option<String> {
    let candidates = [
        name.to_string(),
        format!("refs/{name}"),
        format!("refs/tags/{name}"),
        format!("refs/heads/{name}"),
        format!("refs/remotes/{name}"),
        format!("refs/remotes/{name}/HEAD"),
    ];
    for cand in &candidates {
        if let Some(oid) = resolve_ref_file_oid(dirs, packed_refs, cand, 0) {
            return Some(oid);
        }
    }
    None
}

fn resolve_single_ref_fingerprint(
    dirs: &GitDirs,
    head_oid: &str,
    packed_refs: Option<&str>,
    spec: &str,
) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "WORKTREE" {
        return Some(trimmed.to_string());
    }
    if is_full_hex_oid(trimmed) {
        return Some(trimmed.to_string());
    }
    // Conservatively skip caching on reflog/path/peel expressions (`@{...}`, `:`, `^{...}`).
    if trimmed.contains("@{") || trimmed.contains(':') || trimmed.contains('{') {
        return None;
    }
    let base_end = trimmed.find(['~', '^']).unwrap_or(trimmed.len());
    let base_ref = &trimmed[..base_end];
    let suffix = &trimmed[base_end..];
    if base_ref.is_empty() {
        return None;
    }
    let base_oid = if base_ref == "HEAD" {
        head_oid.to_string()
    } else {
        resolve_named_ref_oid(dirs, packed_refs, base_ref)?
    };
    Some(format!("{base_oid}{suffix}"))
}

/// Native Git applies replacement objects during revision and blob lookup.
fn may_have_replacements(dirs: &GitDirs) -> bool {
    if std::env::var_os("GIT_REPLACE_REF_BASE").is_some() {
        return true;
    }
    match std::fs::read_dir(dirs.common_dir.join("refs/replace")) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return true;
            }
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return true,
        _ => {}
    }
    let packed = dirs.common_dir.join("packed-refs");
    match packed.try_exists() {
        Ok(false) => false,
        Ok(true) => read_small_text_file(&packed, 4 * 1024 * 1024)
            .is_none_or(|refs| refs.lines().any(|line| line.contains(" refs/replace/"))),
        Err(_) => true,
    }
}

/// Fast pure-Rust Git state fingerprint combining HEAD target OID, `.git/index` metadata,
/// `.git/packed-refs` metadata, `MERGE_HEAD` presence, and resolved OIDs for any explicit
/// `extra_refs` (branches/tags referenced by `request.base`, including linked worktrees).
/// Returns `None` if any explicit ref cannot be resolved deterministically in pure Rust.
pub(super) fn try_git_state_fingerprint(repo_root: &Path, extra_refs: &[&str]) -> Option<String> {
    let dirs = resolve_git_dirs(repo_root)?;
    if may_have_replacements(&dirs) {
        return None;
    }
    let head_raw = read_small_text_file(&dirs.git_dir.join("HEAD"), 8 * 1024)?;
    let head_trim = head_raw.trim();
    let packed_refs_cell: std::cell::OnceCell<Option<String>> = std::cell::OnceCell::new();
    let get_packed = || -> Option<&str> {
        packed_refs_cell
            .get_or_init(|| {
                read_small_text_file(&dirs.common_dir.join("packed-refs"), 4 * 1024 * 1024)
            })
            .as_deref()
    };

    let head_oid = if is_full_hex_oid(head_trim) {
        head_trim.to_string()
    } else {
        let ref_name = head_trim.strip_prefix("ref:").map(str::trim)?;
        if let Some(val) = read_small_text_file(&dirs.git_dir.join(ref_name), 256)
            .or_else(|| read_small_text_file(&dirs.common_dir.join(ref_name), 256))
        {
            val.trim().to_string()
        } else if let Some(oid) = lookup_packed_ref_oid(get_packed(), ref_name) {
            oid
        } else {
            "unborn".to_string()
        }
    };

    let mut resolved_refs = String::new();
    for &spec in extra_refs {
        let packed = get_packed();
        let resolved = resolve_single_ref_fingerprint(&dirs, &head_oid, packed, spec)?;
        resolved_refs.push('|');
        resolved_refs.push_str(spec);
        resolved_refs.push('=');
        resolved_refs.push_str(&resolved);
    }

    let fp_str = |p: PathBuf| -> String {
        match agyrs_core::workspace::FileFingerprint::from_path(&p) {
            Some(fp) => format!("{}:{}", fp.len, fp.mtime_ns),
            None => "none".to_string(),
        }
    };
    let index_fp = fp_str(dirs.git_dir.join("index"));
    let packed_fp = fp_str(dirs.common_dir.join("packed-refs"));
    let merge_head = dirs.git_dir.join("MERGE_HEAD").exists();

    Some(format!(
        "{head_trim}|{head_oid}|{index_fp}|{packed_fp}|{merge_head}{resolved_refs}"
    ))
}

fn try_load_blobs_via_odb(
    repo_root: &Path,
    requests: &[BlobFetchRequest],
    deadline: Instant,
) -> Vec<Option<Result<Option<String>, String>>> {
    let mut out: Vec<Option<Result<Option<String>, String>>> = vec![None; requests.len()];
    if Instant::now() >= deadline {
        return out;
    }
    let Some(first_oid) = requests.iter().find_map(|r| r.oid_hex.as_deref()) else {
        return out;
    };
    let hash_kind = match first_oid.len() {
        40 => gix_hash::Kind::Sha1,
        64 => gix_hash::Kind::Sha256,
        _ => return out,
    };
    let Some(dirs) = resolve_git_dirs(repo_root) else {
        return out;
    };
    if may_have_replacements(&dirs) {
        return out;
    }
    let Ok(store) = gix_odb::Store::at_opts(
        dirs.objects_dir,
        hash_kind,
        &mut std::iter::empty(),
        gix_odb::store::init::Options::default(),
    ) else {
        return out;
    };
    let store = Arc::new(store);

    out = requests
        .par_iter()
        .map_init(
            || (store.to_cache_arc(), Vec::<u8>::with_capacity(64 * 1024)),
            |(handle, buf), req| {
                if Instant::now() >= deadline {
                    return None;
                }
                let oid_hex = req.oid_hex.as_deref()?;
                let oid = gix_hash::ObjectId::from_hex(oid_hex.as_bytes()).ok()?;
                buf.clear();
                let obj = handle.try_find(&oid, buf).ok()??;
                if obj.kind != gix_object::Kind::Blob {
                    return None;
                }
                if obj.data.len() > MAX_AST_FILE_BYTES {
                    return Some(Err("exceeds 2 MiB limit".to_string()));
                }
                Some(map_decoded_text(decode_text_buffer(
                    obj.data,
                    &req.spec,
                    RequestedEncoding::Auto,
                    false,
                )))
            },
        )
        .collect();

    // Explicitly drop Store before returning so Windows packfile memory maps are released immediately.
    drop(store);
    out
}

async fn drain_exact<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    mut remaining: u64,
) -> std::io::Result<()> {
    let mut discard = [0u8; 8192];
    while remaining > 0 {
        let want = (remaining as usize).min(discard.len());
        let n = reader.read(&mut discard[..want]).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF draining git cat-file --batch stream",
            ));
        }
        remaining -= n as u64;
    }
    Ok(())
}

pub(super) async fn batch_cat_file(
    repo_root: &Path,
    specs: &[&str],
    deadline: Instant,
    max_blob_bytes: usize,
    retain_text: impl FnMut(usize, &str) -> bool,
) -> Vec<Option<Result<Option<String>, String>>> {
    if specs.is_empty() || Instant::now() >= deadline {
        return vec![None; specs.len()];
    }
    let cmd = hardened_git_command(repo_root, &["cat-file", "--batch"]);
    let timeout_ms = remaining_timeout_ms(deadline, GIT_SHOW_TIMEOUT_MS.saturating_mul(2));
    run_batch_cat_file_cmd(cmd, specs, timeout_ms, max_blob_bytes, retain_text).await
}

async fn run_batch_cat_file_cmd(
    mut cmd: tokio::process::Command,
    specs: &[&str],
    timeout_ms: u64,
    max_blob_bytes: usize,
    mut retain_text: impl FnMut(usize, &str) -> bool,
) -> Vec<Option<Result<Option<String>, String>>> {
    let mut out: Vec<Option<Result<Option<String>, String>>> = vec![None; specs.len()];
    if specs.is_empty() {
        return out;
    }

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return out;
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
        return out;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
        return out;
    };

    let mut input_bytes = Vec::with_capacity(specs.iter().map(|s| s.len() + 1).sum());
    for spec in specs {
        input_bytes.extend_from_slice(spec.as_bytes());
        input_bytes.push(b'\n');
    }

    let mut writer_task = tokio::spawn(async move {
        let _ = stdin.write_all(&input_bytes).await;
        let _ = stdin.shutdown().await;
    });

    let read_res = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        let mut reader = BufReader::with_capacity(64 * 1024, stdout);
        let mut header_line = String::new();
        let mut completed_all = true;
        for (idx, &spec) in specs.iter().enumerate() {
            header_line.clear();
            let n = reader.read_line(&mut header_line).await?;
            if n == 0 {
                completed_all = false;
                break;
            }
            let trimmed = header_line.trim_end_matches(['\r', '\n']);
            let parts: Vec<&str> = trimmed.split(' ').collect();
            if parts.len() != 3 {
                // `<spec> missing`, `<spec> ambiguous`, etc. -> leave None for exact fallback.
                continue;
            }
            let obj_type = parts[1];
            let Ok(size) = parts[2].parse::<u64>() else {
                continue;
            };
            if obj_type != "blob" {
                drain_exact(&mut reader, size.saturating_add(1)).await?;
                continue;
            }
            if size > max_blob_bytes as u64 {
                drain_exact(&mut reader, size.saturating_add(1)).await?;
                out[idx] = Some(Err(format!(
                    "exceeds {} MiB limit",
                    max_blob_bytes / (1024 * 1024)
                )));
                continue;
            }
            let mut blob = vec![0u8; size as usize];
            reader.read_exact(&mut blob).await?;
            let mut nl = [0u8; 1];
            reader.read_exact(&mut nl).await?;
            let decoded =
                map_decoded_text(decode_text_vec(blob, spec, RequestedEncoding::Auto, false));
            out[idx] = Some(decoded.map(|text| text.filter(|value| retain_text(idx, value))));
        }
        Ok::<bool, std::io::Error>(completed_all)
    })
    .await;

    if matches!(read_res, Ok(Ok(true))) {
        if tokio::time::timeout(Duration::from_millis(500), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
            let _ = child.start_kill();
        }
        if tokio::time::timeout(Duration::from_millis(500), child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
        }
    } else {
        // Kill & reap the child BEFORE awaiting `writer_task` so the OS closes child's stdin
        // pipe and `writer_task` cannot deadlock on a full pipe buffer.
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        if tokio::time::timeout(Duration::from_millis(500), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    }
    out
}

/// Loads all requested git blobs using parallel pure-Rust `gix-odb` first,
/// falling back automatically to a single `git cat-file --batch` subprocess for any unresolved
/// entries (and `git show` only for individual missing/error diagnostics).
pub(super) async fn batch_load_git_blobs(
    repo_root: &Path,
    requests: Vec<BlobFetchRequest>,
    deadline: Instant,
) -> Vec<Result<Option<String>, String>> {
    if requests.is_empty() {
        return Vec::new();
    }
    if Instant::now() >= deadline {
        return vec![
            Err("git blob lookup skipped: diff_impact deadline exceeded".into());
            requests.len()
        ];
    }

    let root_owned = repo_root.to_path_buf();
    let reqs_arc = Arc::new(requests);
    let reqs_for_odb = Arc::clone(&reqs_arc);
    let read = tokio::task::spawn_blocking(move || {
        try_load_blobs_via_odb(&root_owned, &reqs_for_odb, deadline)
    });
    let mut resolved = match tokio::time::timeout_at(deadline.into(), read).await {
        Ok(Ok(results)) => results,
        _ => vec![None; reqs_arc.len()],
    };

    let unresolved_indices: Vec<usize> = resolved
        .iter()
        .enumerate()
        .filter_map(|(idx, slot)| slot.is_none().then_some(idx))
        .collect();

    if !unresolved_indices.is_empty() {
        let specs: Vec<&str> = unresolved_indices
            .iter()
            .map(|&idx| reqs_arc[idx].spec.as_str())
            .collect();
        let batch_out =
            batch_cat_file(repo_root, &specs, deadline, MAX_AST_FILE_BYTES, |_, _| true).await;
        for (slot_pos, &orig_idx) in unresolved_indices.iter().enumerate() {
            if let Some(res) = batch_out[slot_pos].clone() {
                resolved[orig_idx] = Some(res);
            }
        }
    }

    let mut final_out = Vec::with_capacity(reqs_arc.len());
    for (idx, slot) in resolved.into_iter().enumerate() {
        match slot {
            Some(res) => final_out.push(res),
            None => {
                // Preserve exact `git show` diagnostic for any missing/invalid object.
                final_out.push(fetch_git_blob(repo_root, &reqs_arc[idx].spec, deadline).await);
            }
        }
    }
    final_out
}

/// Compare the complete bounded set of Git-reported paths, including absent old names,
/// with the catalog. Do filesystem I/O only after releasing its read lock.
pub(super) fn worktree_cache_inputs(
    repo: &RepoHandle,
    paths: &std::collections::BTreeSet<String>,
) -> (bool, u64) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let expected: Vec<_> = {
        let state = repo.read_state();
        paths
            .iter()
            .map(|path| {
                state
                    .path_to_idx
                    .get(path)
                    .map(|&idx| state.files[idx].fingerprint)
            })
            .collect()
    };
    let mut hash = DefaultHasher::new();
    let mut current = true;
    for (rel, catalog_fp) in paths.iter().zip(expected) {
        let live_fp = regular_file_fingerprint(&repo.root().join(rel));
        current &= live_fp == catalog_fp;
        rel.hash(&mut hash);
        live_fp.hash(&mut hash);
    }
    (current, hash.finish())
}

pub(super) struct WorktreeBatchLoad {
    pub files: Vec<Result<Option<String>, String>>,
    pub stale_ram_detected: bool,
}

enum RamWorktreeCandidate {
    TooLarge(FileFingerprint),
    Text {
        fingerprint: FileFingerprint,
        text: Arc<str>,
    },
    CatalogOnly(FileFingerprint),
    NoCatalogEntry,
}

/// Reads multiple worktree files in parallel via Rayon with bounded size checks, reusing
/// `WorkspaceEngine` RAM text only after verifying the disk [`FileFingerprint`] outside
/// the repository read lock.
pub(super) fn batch_load_worktree_files(
    repo_root: &Path,
    rel_paths: &[String],
    synced_repo: Option<&RepoHandle>,
) -> WorktreeBatchLoad {
    let mut ram_candidates: Vec<Option<RamWorktreeCandidate>> = Vec::new();
    ram_candidates.resize_with(rel_paths.len(), || None);
    if let Some(repo) = synced_repo {
        let state = repo.read_state();
        if state.initialized && !state.catalog_truncated {
            for (i, rel) in rel_paths.iter().enumerate() {
                if !state.has_symlinks_in_scope(rel)
                    && let Some(&idx) = state.path_to_idx.get(rel.as_str())
                {
                    let f = &state.files[idx];
                    if f.fingerprint.len > MAX_AST_FILE_BYTES as u64 {
                        ram_candidates[i] = Some(RamWorktreeCandidate::TooLarge(f.fingerprint));
                    } else if let Some(ref text) = f.text {
                        ram_candidates[i] = Some(RamWorktreeCandidate::Text {
                            fingerprint: f.fingerprint,
                            text: Arc::clone(text),
                        });
                    } else {
                        ram_candidates[i] = Some(RamWorktreeCandidate::CatalogOnly(f.fingerprint));
                    }
                } else {
                    ram_candidates[i] = Some(RamWorktreeCandidate::NoCatalogEntry);
                }
            }
        }
    }

    let stale_ram_detected = AtomicBool::new(false);
    let files = rel_paths
        .par_iter()
        .zip(ram_candidates.into_par_iter())
        .map(|(rel, candidate)| {
            if rel.is_empty() {
                return Ok(None);
            }
            let abs = repo_root.join(rel);
            match candidate {
                Some(RamWorktreeCandidate::TooLarge(cached_fp)) => {
                    if regular_file_fingerprint(&abs) == Some(cached_fp) {
                        return Err("exceeds 2 MiB limit".to_string());
                    }
                    stale_ram_detected.store(true, Ordering::Relaxed);
                }
                Some(RamWorktreeCandidate::Text { fingerprint, text }) => {
                    if regular_file_fingerprint(&abs) == Some(fingerprint) {
                        return Ok(Some(text.to_string()));
                    }
                    stale_ram_detected.store(true, Ordering::Relaxed);
                }
                Some(RamWorktreeCandidate::CatalogOnly(cached_fp))
                    if regular_file_fingerprint(&abs) != Some(cached_fp) =>
                {
                    stale_ram_detected.store(true, Ordering::Relaxed);
                }
                Some(RamWorktreeCandidate::NoCatalogEntry) => {
                    if regular_file_fingerprint(&abs).is_some() {
                        stale_ram_detected.store(true, Ordering::Relaxed);
                    }
                }
                Some(RamWorktreeCandidate::CatalogOnly(_)) | None => {}
            }
            match read_text_file_bounded(
                &abs,
                MAX_AST_FILE_BYTES as u64,
                RequestedEncoding::Auto,
                false,
            ) {
                Ok(BoundedTextRead::Ok(decoded)) => Ok(Some(decoded.raw_content)),
                Ok(BoundedTextRead::NotRegularFile) => Ok(None),
                Ok(BoundedTextRead::TooLarge(_)) => Err("exceeds 2 MiB limit".to_string()),
                Err(TextEncodingError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    Ok(None)
                }
                Err(TextEncodingError::BinaryFile(_)) => Err("binary file".to_string()),
                Err(e) => Err(e.to_string()),
            }
        })
        .collect();

    WorktreeBatchLoad {
        files,
        stale_ram_detected: stale_ram_detected.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_temp_git_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agy-odb-fp-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        fs::create_dir_all(dir.join(".git/objects")).unwrap();
        dir
    }

    #[test]
    fn git_state_fingerprint_tracks_branch_updates_and_rejects_complex_refs() {
        let repo = make_temp_git_dir("branch-ref");
        let oid_a = "1111111111111111111111111111111111111111";
        let oid_b = "2222222222222222222222222222222222222222";
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/topic\n").unwrap();
        fs::write(repo.join(".git/refs/heads/topic"), format!("{oid_a}\n")).unwrap();
        fs::write(repo.join(".git/refs/heads/main"), format!("{oid_a}\n")).unwrap();

        let fp1 = try_git_state_fingerprint(&repo, &["main"]).expect("resolve main");
        // Updating non-HEAD `main` without touching HEAD/index must invalidate the fingerprint!
        fs::write(repo.join(".git/refs/heads/main"), format!("{oid_b}\n")).unwrap();
        let fp2 = try_git_state_fingerprint(&repo, &["main"]).expect("resolve updated main");
        assert_ne!(
            fp1, fp2,
            "updating loose branch ref must change fingerprint"
        );

        // Linked worktree pointing at `.git` common dir must also see `main` ref updates.
        let wt = make_temp_git_dir("worktree");
        fs::remove_dir_all(wt.join(".git")).unwrap();
        let wt_gitdir = repo.join(".git/worktrees/wt1");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(wt_gitdir.join("HEAD"), format!("{oid_a}\n")).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let wt_fp1 = try_git_state_fingerprint(&wt, &["main"]).expect("worktree resolves main");
        fs::write(repo.join(".git/refs/heads/main"), format!("{oid_a}\n")).unwrap();
        let wt_fp2 = try_git_state_fingerprint(&wt, &["main"]).expect("worktree sees updated main");
        assert_ne!(wt_fp1, wt_fp2);

        // Complex / unresolvable ref specs must conservatively skip cache (`None`).
        assert!(try_git_state_fingerprint(&repo, &["@{u}"]).is_none());
        assert!(try_git_state_fingerprint(&repo, &["nonexistent_branch"]).is_none());
        // HEAD ancestry resolves cleanly via HEAD OID.
        assert!(try_git_state_fingerprint(&repo, &["HEAD~3", "HEAD"]).is_some());

        let _ = fs::remove_dir_all(&wt);
        let _ = fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn blob_lookup_honors_loose_and_packed_replacement_refs() {
        use crate::tests::{TempDirGuard, run_git_sync};
        let dir = TempDirGuard::new("blob-replacements");
        dir.write("original.txt", "original contents\n");
        dir.write("substitute.txt", "replacement contents\n");
        run_git_sync(dir.path(), &["init", "-q"]);
        run_git_sync(dir.path(), &["add", "."]);
        run_git_sync(dir.path(), &["commit", "-qm", "initial blobs"]);
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD:original.txt"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        let oid = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        let expired = batch_load_git_blobs(
            dir.path(),
            vec![BlobFetchRequest {
                spec: "HEAD:original.txt".into(),
                oid_hex: Some(oid.clone()),
            }],
            Instant::now(),
        )
        .await;
        assert!(matches!(&expired[0], Err(message) if message.contains("deadline")));
        run_git_sync(
            dir.path(),
            &["replace", "HEAD:original.txt", "HEAD:substitute.txt"],
        );
        for packed in [false, true] {
            if packed {
                run_git_sync(dir.path(), &["pack-refs", "--all", "--prune"]);
            }
            assert!(try_git_state_fingerprint(dir.path(), &[]).is_none());
            let blobs = batch_load_git_blobs(
                dir.path(),
                vec![BlobFetchRequest {
                    spec: "HEAD:original.txt".into(),
                    oid_hex: Some(oid.clone()),
                }],
                Instant::now() + Duration::from_secs(10),
            )
            .await;
            assert_eq!(
                blobs[0].as_ref().unwrap().as_deref(),
                Some("replacement contents\n")
            );
        }
    }
    #[tokio::test]
    async fn expired_batch_does_not_issue_per_object_git_show() {
        let requests = (0..64)
            .map(|i| BlobFetchRequest {
                spec: format!("HEAD:unavailable-{i}"),
                oid_hex: None,
            })
            .collect();
        let blobs = batch_load_git_blobs(Path::new("."), requests, Instant::now()).await;
        assert_eq!(blobs.len(), 64);
        assert!(
            blobs
                .iter()
                .all(|result| matches!(result, Err(msg) if msg.contains("deadline")))
        );
    }

    #[tokio::test]
    async fn batch_cat_file_kills_stalled_child_without_stdin_pipe_deadlock() {
        let specs_owned: Vec<String> = (0..2500)
            .map(|i| format!("HEAD:src/module_{i:04}/some_long_path_entry.rs"))
            .collect();
        let specs: Vec<&str> = specs_owned.iter().map(String::as_str).collect();

        // Child holds stdin open without reading while sleeping much longer than the timeout.
        let mut stalled_cmd = {
            let mut c = tokio::process::Command::new("cmd.exe");
            c.args(["/d", "/c", "ping -n 11 127.0.0.1 >NUL"]);
            c
        };
        stalled_cmd.kill_on_drop(true);

        let started = Instant::now();
        let out =
            run_batch_cat_file_cmd(stalled_cmd, &specs, 120, MAX_AST_FILE_BYTES, |_, _| true).await;
        assert_eq!(out.len(), specs.len());
        assert!(out.iter().all(Option::is_none));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stalled child with >100 KiB unread stdin deadlocked writer_task: elapsed={:?}",
            started.elapsed()
        );
    }

    #[test]
    fn batch_load_worktree_files_validates_disk_fingerprint_and_flags_stale_ram() {
        let repo_dir = make_temp_git_dir("worktree-fp");
        let big = vec![b'x'; MAX_AST_FILE_BYTES + 16];
        fs::write(repo_dir.join("a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(repo_dir.join("b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        fs::write(repo_dir.join("c.rs"), "pub fn c() -> i32 { 3 }\n").unwrap();
        fs::write(repo_dir.join("d.rs"), "pub fn d() -> i32 { 4 }\n").unwrap();
        fs::write(repo_dir.join("e.rs"), &big).unwrap();

        let engine = agyrs_core::workspace::WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&repo_dir);
        repo.sync_if_needed(true);

        let paths: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let fresh = batch_load_worktree_files(repo.root(), &paths, Some(repo.as_ref()));
        assert!(!fresh.stale_ram_detected);
        assert_eq!(
            fresh.files[0],
            Ok(Some("pub fn a() -> i32 { 1 }\n".to_string()))
        );
        assert_eq!(fresh.files[4], Err("exceeds 2 MiB limit".to_string()));

        // Mutate disk directly without syncing RAM: edit a.rs, delete b.rs, grow c.rs > 2 MiB,
        // keep d.rs unchanged, and shrink e.rs back under the limit.
        fs::write(repo_dir.join("a.rs"), "pub fn a(x: i32) -> i32 { x + 2 }\n").unwrap();
        fs::remove_file(repo_dir.join("b.rs")).unwrap();
        fs::write(repo_dir.join("c.rs"), &big).unwrap();
        fs::write(repo_dir.join("e.rs"), "pub fn e() -> i32 { 5 }\n").unwrap();

        let stale = batch_load_worktree_files(repo.root(), &paths, Some(repo.as_ref()));
        assert!(stale.stale_ram_detected);
        assert_eq!(
            stale.files[0],
            Ok(Some("pub fn a(x: i32) -> i32 { x + 2 }\n".to_string()))
        );
        assert_eq!(stale.files[1], Ok(None));
        assert_eq!(stale.files[2], Err("exceeds 2 MiB limit".to_string()));
        assert_eq!(
            stale.files[3],
            Ok(Some("pub fn d() -> i32 { 4 }\n".to_string()))
        );
        assert_eq!(
            stale.files[4],
            Ok(Some("pub fn e() -> i32 { 5 }\n".to_string()))
        );

        let _ = fs::remove_dir_all(&repo_dir);
    }
}
