//! Shared bounded workspace walker, file reader, budget helpers, and path validation for `agyrs-analyze`.

use agyrs_core::args::{
    HOST_TOP_LEVEL_EXTRA_KEYS, collect_unknown_key_errors, format_unknown_keys_error,
    path_list_limit_error, with_validation_example,
};
use agyrs_core::budget::enforce_char_and_byte_budget;
use agyrs_core::continuation::Coverage;
use agyrs_core::encoding::{
    BoundedTextRead, BoundedTextReadWithMeta, RequestedEncoding, read_text_file_bounded,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::ignore_rules::build_repo_walk_builder;
use agyrs_core::limits::{DEFAULT_ANALYZE_MIN_MAX_CHARS, compute_default_max_chars};
use agyrs_core::paths::{
    canonicalize_best_effort, find_git_root, has_windows_ntfs_ads, is_windows_drive_relative_path,
    is_windows_reserved_device_path, join_posix, parent_posix, rel_posix_under,
    resolve_checked_path, validate_existing_dir,
};
use agyrs_core::workspace::FileFingerprint;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use ignore::WalkState;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAX_WALK_DEPTH: usize = 32;

#[derive(Debug, Clone)]
pub(crate) struct WalkedFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
}

#[derive(Debug, Default)]
pub(crate) struct RepoWalkResult {
    pub files: Vec<WalkedFile>,
    pub truncated: bool,
}

/// A bounded rendering and the collection/render decisions that produced it.
pub(crate) struct Report {
    pub text: String,
    pub coverage: Coverage,
}

impl Report {
    pub fn complete(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            coverage: Coverage::default(),
        }
    }

    pub fn bounded(text: String, budget: DualBudget, mut coverage: Coverage) -> Self {
        let text = if budget.fits(&text) {
            text
        } else {
            coverage.omit("output_budget");
            enforce_char_and_byte_budget(&text, budget.chars, budget.bytes)
        };
        Self { text, coverage }
    }

    pub fn into_output(self) -> ToolOutput {
        ToolOutput {
            text: self.text,
            is_error: false,
            structured_content: Some(self.coverage.metadata()),
        }
    }
}

/// Simultaneous character + UTF-8 byte ceiling shared by `diff_impact`, `dep_graph`, `affected_tests`, `symbol_refs`, `repo_map`, and `pack_context`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DualBudget {
    pub chars: usize,
    pub bytes: usize,
}

impl DualBudget {
    pub(crate) fn new(chars: usize, bytes: usize) -> Self {
        Self { chars, bytes }
    }

    pub(crate) fn fits(self, s: &str) -> bool {
        s.chars().count() <= self.chars && s.len() <= self.bytes
    }

    pub(crate) fn fits_joined(self, a: &str, b: &str, c: &str) -> bool {
        a.chars().count() + b.chars().count() + c.chars().count() <= self.chars
            && a.len() + b.len() + c.len() <= self.bytes
    }

    pub(crate) fn sub(self, s: &str) -> Self {
        Self {
            chars: self.chars.saturating_sub(s.chars().count()),
            bytes: self.bytes.saturating_sub(s.len()),
        }
    }

    pub(crate) fn secondary_slice(
        self,
        pct: usize,
        floor: usize,
        primary_full: &str,
        sep_len: usize,
    ) -> Self {
        Self {
            chars: ((self.chars * pct) / 100)
                .max(floor)
                .max(
                    self.chars
                        .saturating_sub(primary_full.chars().count() + sep_len),
                )
                .min(self.chars),
            bytes: ((self.bytes * pct) / 100)
                .max(floor)
                .max(self.bytes.saturating_sub(primary_full.len() + sep_len))
                .min(self.bytes),
        }
    }

    /// Renders a two-section (`header` + primary + optional secondary) report, fitting in full
    /// first and otherwise slicing the secondary budget before packing the primary section.
    pub(crate) fn render_two_section(
        self,
        header: &str,
        primary_full: &str,
        secondary: Option<(&str, usize, usize)>,
        render_secondary: impl FnOnce(Self) -> String,
        render_primary: impl FnOnce(Self) -> String,
    ) -> Report {
        let sep = "\n\n";
        let full = match secondary {
            Some((sec, _, _)) => format!("{header}{sep}{primary_full}{sep}{sec}"),
            None => format!("{header}{sep}{primary_full}"),
        };
        if self.fits(&full) {
            return Report::complete(full);
        }

        let avail = self.sub(header).sub(sep);
        let sec_rendered = secondary.map(|(_, pct, floor)| {
            render_secondary(avail.secondary_slice(pct, floor, primary_full, sep.len()))
        });
        let primary_budget = match sec_rendered.as_deref() {
            Some(sec) => avail.sub(sec).sub(sep),
            None => avail,
        };
        let primary = render_primary(primary_budget);
        let combined = match sec_rendered {
            Some(sec) => format!("{header}{sep}{primary}{sep}{sec}"),
            None => format!("{header}{sep}{primary}"),
        };
        let mut coverage = Coverage::default();
        coverage.omit("output_budget");
        Report::bounded(combined, self, coverage)
    }
}

pub(crate) fn regular_file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|meta| FileFingerprint::from_metadata(&meta))
}

/// Reuse catalog text only for the same regular file and within the caller's size limit.
/// The fallback binds the decoded bytes and fingerprint to a single open handle.
pub(crate) fn read_current_text<'a>(
    path: &Path,
    max_bytes: u64,
    cached: Option<(&'a str, FileFingerprint)>,
) -> Option<(std::borrow::Cow<'a, str>, FileFingerprint)> {
    #[cfg(test)]
    cached_read_test_hook::run(path, cached.is_some());
    if let Some((text, fp)) = cached
        && fp.len <= max_bytes
        && regular_file_fingerprint(path) == Some(fp)
    {
        return Some((std::borrow::Cow::Borrowed(text), fp));
    }
    read_bounded_text_with_fp(path, max_bytes).map(|(text, fp)| (std::borrow::Cow::Owned(text), fp))
}

/// Reads a regular text file bounded by `max_bytes` using auto encoding detection.
pub(crate) fn read_bounded_text(path: &Path, max_bytes: u64) -> Option<String> {
    match read_text_file_bounded(path, max_bytes, RequestedEncoding::Auto, false) {
        Ok(BoundedTextRead::Ok(d)) => Some(d.raw_content),
        _ => None,
    }
}

/// Opens `path` once and returns decoded text alongside its handle-bound [`FileFingerprint`].
pub(crate) fn read_bounded_text_with_fp(
    path: &Path,
    max_bytes: u64,
) -> Option<(String, FileFingerprint)> {
    match read_text_file_bounded_auto_gb_with_meta(path, max_bytes, RequestedEncoding::Auto, false)
    {
        Ok(BoundedTextReadWithMeta::Ok(d, meta)) => {
            Some((d.raw_content, FileFingerprint::from_metadata(&meta)))
        }
        _ => None,
    }
}

pub(crate) fn push_unique_str(vec: &mut Vec<String>, item: String) {
    if !item.is_empty() && !vec.contains(&item) {
        vec.push(item);
    }
}

pub(crate) fn is_posix_path_in_dir(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn compact_display<'a>(
    full: &'a str,
    base_compact: Option<&(String, Vec<&'a str>)>,
    idx: usize,
) -> &'a str {
    match base_compact {
        Some((_, shorts)) => shorts[idx],
        None => full,
    }
}

pub(crate) fn append_omitted_footer(
    out: &mut String,
    budget: DualBudget,
    full_footer: &str,
    short_footer: &str,
) {
    let rem = budget.sub(out);
    if rem.fits(full_footer) {
        out.push_str(full_footer);
    } else if rem.fits(short_footer) {
        out.push_str(short_footer);
    }
}

pub(crate) fn reject_unknown_keys(
    obj: &Map<String, Value>,
    allowed_keys: &[&'static str],
    tool_name: &str,
) -> Result<(), ToolOutput> {
    let unknown = collect_unknown_key_errors(obj, allowed_keys, HOST_TOP_LEVEL_EXTRA_KEYS, &[], "");
    if !unknown.is_empty() {
        return Err(ToolOutput::err(format_unknown_keys_error(
            tool_name, &unknown,
        )));
    }
    Ok(())
}

pub(crate) fn compute_analyze_budget(
    config: &ToolRuntimeConfig,
    requested_max_chars: Option<usize>,
) -> (DualBudget, Instant) {
    let max_bytes = config.inline_max_bytes.max(1);
    let (min_chars, default_chars) =
        compute_default_max_chars(max_bytes, DEFAULT_ANALYZE_MIN_MAX_CHARS);
    let max_chars = requested_max_chars.map_or(default_chars, |v| v.clamp(min_chars, max_bytes));
    let deadline = Instant::now() + Duration::from_secs(config.call_timeout_secs.clamp(5, 300));
    (DualBudget::new(max_chars, max_bytes), deadline)
}

/// Check rows use the caller's exact ceiling, even below the CLI working floor.
pub(crate) fn compute_checks_budget(
    config: &ToolRuntimeConfig,
    requested_max_chars: Option<usize>,
) -> (DualBudget, Instant) {
    let (mut budget, deadline) = compute_analyze_budget(config, requested_max_chars);
    if let Some(limit) = requested_max_chars {
        budget.chars = budget.chars.min(limit);
    }
    (budget, deadline)
}

pub(crate) fn resolve_canonical_paths(
    raw_paths: &[String],
    base_cwd: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        out.push(canonicalize_best_effort(&resolve_checked_path(
            raw, base_cwd,
        )?));
    }
    Ok(out)
}

/// Formats up to `limit` items joined by `", "` with an optional ` (+N more)` suffix.
pub(crate) fn format_preview_list<S: AsRef<str>>(items: &[S], limit: usize) -> String {
    let preview: Vec<&str> = items.iter().take(limit).map(AsRef::as_ref).collect();
    if items.len() > limit {
        format!("{} (+{} more)", preview.join(", "), items.len() - limit)
    } else {
        preview.join(", ")
    }
}

/// Appends formatted lines into `out` while reserving room for an omission footer when truncated.
pub(crate) fn pack_lines_with_footer<T>(
    out: &mut String,
    items: &[T],
    total_count: usize,
    budget: DualBudget,
    mut render_item: impl FnMut(&T) -> String,
    mut render_footer: impl FnMut(usize) -> String,
) -> usize {
    let mut shown = 0usize;
    for item in items {
        let line = render_item(item);
        let rem_after = total_count.saturating_sub(shown + 1);
        let reserve = if rem_after > 0 {
            render_footer(rem_after)
        } else {
            String::new()
        };
        if budget.fits_joined(out, &line, &reserve) {
            out.push_str(&line);
            shown += 1;
        } else {
            break;
        }
    }
    let omitted = total_count.saturating_sub(shown);
    if omitted > 0 {
        let footer = render_footer(omitted);
        if budget.sub(out).fits(&footer) {
            out.push_str(&footer);
        }
    }
    shown
}

pub(crate) fn rust_file_name_and_stem(rel: &str) -> (&str, &str) {
    let path = Path::new(rel);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    (name, stem)
}

/// Returns the directory holding direct Rust 2018+ child submodules of `source_rel`.
pub(crate) fn rust_child_module_dir(source_rel: &str) -> Option<String> {
    let parent = parent_posix(source_rel);
    let (file_name, stem) = rust_file_name_and_stem(source_rel);
    if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        Some(parent.to_string())
    } else if !stem.is_empty() {
        Some(join_posix(parent, stem))
    } else {
        None
    }
}

/// Walks files under `walk_root`, returning paths relative to `rel_base` (POSIX-normalized),
/// respecting `.gitignore` and `DEFAULT_IGNORE_DIRS`, bounded by `max_files` and `deadline`.
pub(crate) fn walk_repo_files<F>(
    walk_root: &Path,
    rel_base: &Path,
    max_files: usize,
    deadline: Instant,
    predicate: F,
) -> RepoWalkResult
where
    F: Fn(&Path, &str) -> bool + Sync,
{
    let mut result = RepoWalkResult::default();
    if Instant::now() >= deadline {
        result.truncated = true;
        return result;
    }

    let canon_walk_root = canonicalize_best_effort(walk_root);
    let canon_rel_base = canonicalize_best_effort(rel_base);
    let in_git_repo = find_git_root(&canon_walk_root).is_some();
    let builder = build_repo_walk_builder(&canon_walk_root, MAX_WALK_DEPTH, in_git_repo);

    let collected_batches: Arc<Mutex<Vec<Vec<WalkedFile>>>> = Arc::new(Mutex::new(Vec::new()));
    let truncated = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicUsize::new(0));
    let pred_ref = &predicate;
    let base_ref = &canon_rel_base;

    builder.build_parallel().run(|| {
        let batches = Arc::clone(&collected_batches);
        let trunc = Arc::clone(&truncated);
        let cnt = Arc::clone(&count);
        let local: Vec<WalkedFile> = Vec::new();
        let mut ticks: usize = 0;

        struct LocalFlush {
            local: Vec<WalkedFile>,
            batches: Arc<Mutex<Vec<Vec<WalkedFile>>>>,
        }
        impl Drop for LocalFlush {
            fn drop(&mut self) {
                if !self.local.is_empty() {
                    self.batches.lock().push(std::mem::take(&mut self.local));
                }
            }
        }
        let mut flusher = LocalFlush { local, batches };

        Box::new(move |entry_res| {
            ticks = ticks.wrapping_add(1);
            if (ticks & 63) == 0 && Instant::now() >= deadline {
                trunc.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if trunc.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let abs_path = entry.into_path();
            let Some(rel_path) = rel_posix_under(base_ref, &abs_path) else {
                return WalkState::Continue;
            };
            if rel_path.is_empty() || !pred_ref(&abs_path, &rel_path) {
                return WalkState::Continue;
            }
            let prev = cnt.fetch_add(1, Ordering::Relaxed);
            if prev >= max_files {
                trunc.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            flusher.local.push(WalkedFile { abs_path, rel_path });
            WalkState::Continue
        })
    });

    let batches = collected_batches.lock();
    let total_len: usize = batches.iter().map(Vec::len).sum();
    result.files.reserve(total_len);
    for batch in batches.iter() {
        result.files.extend(batch.iter().cloned());
    }
    drop(batches);

    result.truncated = truncated.load(Ordering::Relaxed);
    result.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    if result.files.len() > max_files {
        result.files.truncate(max_files);
        result.truncated = true;
    }
    result
}

/// Validates `base_cwd` via `resolve_checked_path` (blocking Windows drive-relative paths and
/// embedded control characters) and verifies it points to an existing directory.
pub(crate) fn validate_checked_cwd(base_cwd: &Path) -> Result<PathBuf, ToolOutput> {
    let resolved = if let Some(raw) = base_cwd.to_str() {
        let anchor = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let path = resolve_checked_path(raw, &anchor).map_err(ToolOutput::err)?;
        if path.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            path
        }
    } else {
        base_cwd.to_path_buf()
    };
    validate_existing_dir(&resolved, "cwd")
        .map(|dir| canonicalize_best_effort(&dir))
        .map_err(ToolOutput::err)
}

/// Validates request `paths` shared by `dep_graph`, `diff_impact`, and `affected_tests`.
pub(crate) fn validate_request_paths(
    paths: &[String],
    max_items: usize,
    example_json: &str,
    require_non_empty: bool,
) -> Result<Vec<String>, ToolOutput> {
    if require_non_empty && paths.is_empty() {
        return Err(ToolOutput::err(with_validation_example(
            "Error: provide at least one file or directory path in 'paths'.",
            example_json,
        )));
    }
    validate_named_request_paths("paths", paths, max_items, example_json)
}

pub(crate) fn validate_named_request_paths(
    field: &str,
    paths: &[String],
    max_items: usize,
    example_json: &str,
) -> Result<Vec<String>, ToolOutput> {
    if paths.len() > max_items {
        return Err(ToolOutput::err(path_list_limit_error(field, max_items)));
    }
    paths
        .iter()
        .enumerate()
        .map(|(i, raw)| validate_request_path(raw, format_args!("{field}[{i}]"), example_json))
        .collect()
}

pub(crate) fn validate_request_path(
    raw: &str,
    label: impl std::fmt::Display,
    example_json: &str,
) -> Result<String, ToolOutput> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolOutput::err(with_validation_example(
            &format!("Error: {label} must be a non-empty path string."),
            example_json,
        )));
    }
    if is_windows_drive_relative_path(trimmed) {
        return Err(ToolOutput::err(format!(
            "Error: Windows drive-relative path is not allowed in {label}: {trimmed:?} (use a full drive-letter path like D:/path/to/repo)"
        )));
    }
    if is_windows_reserved_device_path(trimmed) {
        return Err(ToolOutput::err(format!(
            "Error: Windows reserved device path is not allowed in {label}: {trimmed:?}"
        )));
    }
    if has_windows_ntfs_ads(trimmed) {
        return Err(ToolOutput::err(format!(
            "Error: Windows NTFS alternate data stream path is not allowed in {label}: {trimmed:?}"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
pub(crate) mod cached_read_test_hook {
    use super::*;
    use std::collections::HashMap;
    use std::sync::LazyLock;

    static WRITES: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Mutex::default);

    pub(crate) fn register(path: PathBuf, text: String) {
        WRITES.lock().insert(path, text);
    }

    pub(super) fn run(path: &Path, has_cached_text: bool) {
        if let Some(text) = WRITES.lock().remove(path) {
            assert!(
                has_cached_text,
                "regression fixture must exercise RAM reuse"
            );
            std::fs::write(path, text).unwrap();
        }
    }
}
