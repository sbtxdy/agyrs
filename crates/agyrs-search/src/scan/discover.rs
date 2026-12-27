//! Target file discovery, shared walk setup, and single-file preflight for `text` / `regex` searches.

use super::glob_filter::{
    ParsedGlobFilter, build_bare_dir_glob_hint, build_glob_path_mismatch_hint,
    resolve_unignored_dirs, should_skip_default_noise_file,
};
use super::matcher::FileTypeMatcher;
use super::walk::{WalkOptions, walk_files};
use crate::decode::probe_text_reader;
use crate::parse::types::{
    GlobKind, QueryBudget, SINGLE_FILE_SEARCH_MAX_BYTES, SearchQuery, SortBy, TextSearchResult,
    abs_posix_display, display_path_for_file_target, relative_prefix, sort_by_mtime_desc,
};
use agyrs_core::paths::rel_posix_under;
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) const DIR_DISCOVERY_MAX_FILES: usize = 50_000;

pub(crate) struct TargetFile {
    pub(crate) abs: PathBuf,
    pub(crate) rel: String,
}

pub(crate) struct DiscoveryParams<'a> {
    pub(crate) query: &'a SearchQuery,
    pub(crate) search_root: &'a Path,
    pub(crate) base_cwd: &'a Path,
    pub(crate) type_matcher: &'a FileTypeMatcher,
    pub(crate) glob_filter: Option<&'a ParsedGlobFilter>,
    pub(crate) budget: &'a QueryBudget,
}

pub(crate) struct DiscoveryOutcome {
    pub(crate) target_files: Vec<TargetFile>,
    pub(crate) truncated: bool,
    pub(crate) budget_exceeded: bool,
    pub(crate) cancelled: bool,
    pub(crate) unreachable_dirs: usize,
    pub(crate) unreachable_dir_samples: Vec<String>,
    pub(crate) skipped_errors: usize,
    pub(crate) skipped_samples: Vec<String>,
    pub(crate) external_base: Option<String>,
    pub(crate) empty_hint: Option<String>,
    pub(crate) skipped_default_noise: usize,
}

pub(crate) enum SingleFileDiscovery {
    Ready(DiscoveryOutcome),
    EarlyReturn(TextSearchResult),
}

pub(crate) fn discover_static_targets(
    params: &super::engine::TextSearchParams<'_>,
) -> Result<SingleFileDiscovery, String> {
    let discovery = discover_targets(params)?;
    if params.target_meta.is_file() && matches!(discovery, SingleFileDiscovery::Ready(_)) {
        let file = open_explicit_file(params.search_root)?;
        let text = probe_text_reader(
            file,
            params.target_meta.len() as usize,
            params.query.encoding,
        )
        .map_err(|e| format!("Failed to read {}: {e}", params.search_root.display()))?;
        if text.is_none() {
            return Ok(SingleFileDiscovery::EarlyReturn(binary_single_file()));
        }
    }
    Ok(discovery)
}

pub(super) fn open_explicit_file(path: &Path) -> Result<File, String> {
    File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))
}

pub(super) fn discover_targets(
    params: &super::engine::TextSearchParams<'_>,
) -> Result<SingleFileDiscovery, String> {
    let query = params.query;
    let type_matcher = FileTypeMatcher::build(query.file_type.as_deref())?;
    let glob = super::glob_filter::parse_glob_filter(query.glob.as_deref(), false)?;
    if params.target_meta.is_file() {
        return Ok(prepare_single_file_target(
            query,
            params.search_root,
            params.base_cwd,
            params.target_meta,
            &type_matcher,
            glob.as_ref(),
        ));
    }
    Ok(SingleFileDiscovery::Ready(discover_target_files(
        &DiscoveryParams {
            query,
            search_root: params.search_root,
            base_cwd: params.base_cwd,
            type_matcher: &type_matcher,
            glob_filter: glob.as_ref(),
            budget: params.budget,
        },
    )))
}

pub(crate) fn build_walk_options<'a>(
    query: &SearchQuery,
    search_root: &'a Path,
    base_cwd: &'a Path,
    filters: &[Option<&ParsedGlobFilter>],
    max_files: usize,
    kind: GlobKind,
    budget: &'a QueryBudget,
) -> WalkOptions<'a> {
    let include_hidden = query.include_ignored
        || filters
            .iter()
            .any(|f| f.is_some_and(|gf| gf.targets_hidden));
    let unignored_dirs = resolve_unignored_dirs(query.include_ignored, filters);
    let exclude_filters: Vec<ParsedGlobFilter> = filters
        .iter()
        .flatten()
        .filter(|gf| gf.has_negatives())
        .map(|&gf| gf.clone())
        .collect();
    WalkOptions {
        search_root,
        base_cwd,
        explicit_path: query.path.is_some(),
        include_ignored: query.include_ignored,
        include_hidden,
        unignored_dirs,
        exclude_filters,
        max_files,
        max_depth: query.max_depth,
        budget,
        kind,
    }
}

pub(crate) fn map_walked_display_path(
    search_root: &Path,
    rel_prefix: Option<&str>,
    rel: &str,
) -> (String, PathBuf) {
    let trimmed = rel.trim_end_matches('/');
    let abs = search_root.join(trimmed);
    let display = match rel_prefix {
        Some("") => rel.to_string(),
        Some(prefix) => format!("{prefix}/{rel}"),
        None => {
            let base = rel_posix_under(search_root, &abs)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| trimmed.to_string());
            if rel.ends_with('/') && !base.ends_with('/') {
                format!("{base}/")
            } else {
                base
            }
        }
    };
    (display, abs)
}

pub(super) fn oversized_single_file() -> TextSearchResult {
    TextSearchResult {
        single_file_skip_note: Some("[skipped: file exceeds 50 MiB limit]".to_string()),
        ..TextSearchResult::default()
    }
}

pub(super) fn binary_single_file() -> TextSearchResult {
    TextSearchResult {
        single_file_skip_note: Some("[skipped: binary file]".to_string()),
        ..TextSearchResult::default()
    }
}

fn prepare_single_file_target(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    target_meta: &Metadata,
    type_matcher: &FileTypeMatcher,
    glob_filter: Option<&ParsedGlobFilter>,
) -> SingleFileDiscovery {
    let rel = display_path_for_file_target(base_cwd, search_root);
    let matches_filters =
        type_matcher.matches(&rel) && glob_filter.is_none_or(|gf| gf.matches(&rel));
    if !matches_filters || !query.includes_test_path(&rel) {
        return SingleFileDiscovery::EarlyReturn(TextSearchResult::default());
    }
    if target_meta.len() > SINGLE_FILE_SEARCH_MAX_BYTES as u64 {
        return SingleFileDiscovery::EarlyReturn(oversized_single_file());
    }
    SingleFileDiscovery::Ready(DiscoveryOutcome {
        target_files: vec![TargetFile {
            abs: search_root.to_path_buf(),
            rel,
        }],
        truncated: false,
        budget_exceeded: false,
        cancelled: false,
        unreachable_dirs: 0,
        unreachable_dir_samples: Vec::new(),
        skipped_errors: 0,
        skipped_samples: Vec::new(),
        external_base: None,
        empty_hint: None,
        skipped_default_noise: 0,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextFileMatch {
    Included,
    SkippedDefaultNoise,
    Excluded,
}

pub(crate) fn classify_text_file(
    query: &SearchQuery,
    type_matcher: &FileTypeMatcher,
    glob_filter: Option<&ParsedGlobFilter>,
    display_prefix: Option<&str>,
    rel_posix: &str,
    is_dir: bool,
) -> TextFileMatch {
    if !is_dir && should_skip_default_noise_file(query, rel_posix) {
        return TextFileMatch::SkippedDefaultNoise;
    }
    if !type_matcher.matches(rel_posix) {
        return TextFileMatch::Excluded;
    }
    if glob_filter.is_none() && !query.exclude_tests {
        return TextFileMatch::Included;
    }
    let display_rel = display_prefix.map(|prefix| format!("{prefix}/{rel_posix}"));
    if (is_dir || query.includes_test_path(display_rel.as_deref().unwrap_or(rel_posix)))
        && glob_filter.is_none_or(|gf| gf.matches_paths(rel_posix, display_rel.as_deref(), is_dir))
    {
        TextFileMatch::Included
    } else {
        TextFileMatch::Excluded
    }
}

pub(crate) fn discover_target_files(p: &DiscoveryParams<'_>) -> DiscoveryOutcome {
    let rel_prefix = relative_prefix(p.base_cwd, p.search_root);
    let display_prefix = rel_prefix.as_deref().filter(|s| !s.is_empty());
    let skipped_default_noise = AtomicUsize::new(0);
    let matches_file = |rel_posix: &str, is_dir: bool| match classify_text_file(
        p.query,
        p.type_matcher,
        p.glob_filter,
        display_prefix,
        rel_posix,
        is_dir,
    ) {
        TextFileMatch::Included => true,
        TextFileMatch::SkippedDefaultNoise => {
            skipped_default_noise.fetch_add(1, Ordering::Relaxed);
            false
        }
        TextFileMatch::Excluded => false,
    };

    let walk_opts = build_walk_options(
        p.query,
        p.search_root,
        p.base_cwd,
        &[p.glob_filter],
        DIR_DISCOVERY_MAX_FILES,
        GlobKind::File,
        p.budget,
    );
    let walked = walk_files(&walk_opts, matches_file);
    if walked.cancelled {
        return DiscoveryOutcome {
            target_files: Vec::new(),
            truncated: true,
            budget_exceeded: false,
            cancelled: true,
            unreachable_dirs: walked.unreachable_dirs,
            unreachable_dir_samples: walked.unreachable_dir_samples,
            skipped_errors: walked.skipped_errors,
            skipped_samples: walked.skipped_samples,
            external_base: None,
            empty_hint: None,
            skipped_default_noise: skipped_default_noise.load(Ordering::Relaxed),
        };
    }

    let external_base = rel_prefix
        .is_none()
        .then(|| abs_posix_display(p.search_root));
    let mut target_files: Vec<TargetFile> = walked
        .files
        .into_iter()
        .map(|rel| {
            let (display_rel, abs) =
                map_walked_display_path(p.search_root, rel_prefix.as_deref(), &rel);
            TargetFile {
                abs,
                rel: display_rel,
            }
        })
        .collect();

    if p.query.sort_by == SortBy::Mtime {
        sort_by_mtime_desc(
            &mut target_files,
            |t| t.abs.clone(),
            |t| t.rel.as_str(),
            p.budget.cancel.as_ref(),
        );
    } else {
        target_files.sort_by(|a, b| a.rel.cmp(&b.rel));
    }

    let empty_hint = if !walked.truncated && !walked.timed_out && !walked.dirs_truncated {
        if target_files.is_empty() {
            build_glob_path_mismatch_hint(
                p.base_cwd,
                p.search_root,
                rel_prefix.as_deref(),
                p.query.glob.as_deref(),
                p.glob_filter,
            )
            .or_else(|| {
                build_bare_dir_glob_hint(
                    p.base_cwd,
                    p.search_root,
                    rel_prefix.as_deref(),
                    p.glob_filter,
                )
            })
        } else {
            build_bare_dir_glob_hint(
                p.base_cwd,
                p.search_root,
                rel_prefix.as_deref(),
                p.glob_filter,
            )
        }
    } else {
        None
    };

    DiscoveryOutcome {
        target_files,
        truncated: walked.truncated,
        budget_exceeded: walked.timed_out || walked.dirs_truncated,
        cancelled: walked.cancelled || p.budget.is_cancelled(),
        unreachable_dirs: walked.unreachable_dirs,
        unreachable_dir_samples: walked.unreachable_dir_samples,
        skipped_errors: walked.skipped_errors,
        skipped_samples: walked.skipped_samples,
        external_base,
        empty_hint,
        skipped_default_noise: skipped_default_noise.load(Ordering::Relaxed),
    }
}
