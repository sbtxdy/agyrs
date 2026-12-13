//! `type: "glob"` file and directory (`kind`) discovery execution with syntax hints, sorting, and `with_stats`.

use super::discover::{DIR_DISCOVERY_MAX_FILES, build_walk_options, map_walked_display_path};
use super::fused::{BatchWalkCache, filter_shared_walk_for_glob, shared_walk_key_for_glob};
use super::glob_filter::{
    build_bare_dir_glob_hint, build_glob_path_mismatch_hint, parse_glob_filter_for_kind,
};
use super::matcher::FileTypeMatcher;
use super::stats::{StatItem, annotate_items_with_stats};
use super::walk::{WalkResult, walk_files};
use crate::parse::types::{
    GlobKind, OutputMode, QueryBudget, SearchBody, SearchQuery, SkipNotesInfo, SortBy,
    abs_posix_display, display_path_for_file_target, relative_prefix, sort_by_mtime_desc,
};
use crate::render::summary::{
    GlobSummaryParams, SCAN_BUDGET_REACHED_CLAUSE, format_base_header, format_glob_count_mode,
    format_glob_summary_mode, format_incomplete_scan_banner, resolve_base_display,
    summarize_omitted_dirs_for_base,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn glob_empty_message(pattern: &str, is_single_positive: bool, noun: &str) -> String {
    if is_single_positive && !pattern.contains('{') && pattern.contains('|') {
        return format!("(no {noun} matched; hint: glob uses * and {{a,b}}, not regex |)");
    }
    if is_single_positive
        && !pattern.is_empty()
        && pattern
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return format!(
            "(no {noun} matched; hint: glob matches full names/paths — try \"*{pattern}*\" for substring matches)"
        );
    }
    format!("(no {noun} matched)")
}

pub(super) fn prepend_scan_banner(
    body: String,
    walked: &WalkResult,
    discovery_capped: bool,
    omitted: bool,
) -> SearchBody {
    let mut result = SearchBody::new(body);
    let budget_exceeded = walked.timed_out || walked.dirs_truncated;
    if omitted {
        result.coverage.omit("max_results");
    }
    if walked.truncated || discovery_capped {
        result.coverage.scan_gap("discovery_limit");
    }
    if budget_exceeded {
        result.coverage.scan_gap("scan_budget");
    }
    if walked.unreachable_dirs != 0 || walked.skipped_errors != 0 {
        result.coverage.scan_gap("skipped_files");
    }
    if !budget_exceeded
        && !discovery_capped
        && walked.unreachable_dirs == 0
        && walked.skipped_errors == 0
    {
        return result;
    }
    let info = SkipNotesInfo {
        unreachable_dirs: walked.unreachable_dirs,
        unreachable_dir_samples: walked.unreachable_dir_samples.clone(),
        skipped_errors: walked.skipped_errors,
        skipped_samples: walked.skipped_samples.clone(),
        ..SkipNotesInfo::default()
    };
    if let Some(banner) = format_incomplete_scan_banner(budget_exceeded, discovery_capped, &info) {
        result.text = format!("{banner}\n{}", result.text);
    }
    result
}

pub(crate) fn glob_scan_limit(query: &SearchQuery) -> usize {
    match query.output_mode {
        OutputMode::Count | OutputMode::Summary => DIR_DISCOVERY_MAX_FILES,
        OutputMode::Content | OutputMode::FilesWithMatches => (query.max_results + 1).max(2_000),
    }
}

fn format_glob_walk_result(
    walked: &WalkResult,
    search_root: &Path,
    rel_prefix: Option<&str>,
    query: &SearchQuery,
    budget: &QueryBudget,
    pre_mtimes: Option<&HashMap<String, i128>>,
) -> SearchBody {
    let external_base = rel_prefix.is_none().then(|| abs_posix_display(search_root));
    if matches!(query.output_mode, OutputMode::Count | OutputMode::Summary) {
        let params = GlobSummaryParams {
            entries: &walked.files,
            kind: query.kind,
            rel_prefix: rel_prefix.filter(|p| !p.is_empty()),
            external_base: external_base.as_deref(),
            max_results: query.max_results,
            truncated: walked.truncated,
            budget_exceeded: walked.timed_out || walked.dirs_truncated,
        };
        let (body, omitted) = if query.output_mode == OutputMode::Count {
            format_glob_count_mode(&params)
        } else {
            (format_glob_summary_mode(&params), false)
        };
        return prepend_scan_banner(body, walked, false, omitted);
    }
    let mut sorted_files = walked.files.clone();
    if query.sort_by == SortBy::Mtime {
        if let Some(mtimes) = pre_mtimes {
            let mut keyed: Vec<(String, i128)> = sorted_files
                .into_iter()
                .map(|f| {
                    let m = mtimes.get(&f).copied().unwrap_or(0);
                    (f, m)
                })
                .collect();
            keyed.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            sorted_files = keyed.into_iter().map(|(f, _)| f).collect();
        } else {
            sorted_files.sort();
            sort_by_mtime_desc(
                &mut sorted_files,
                |f| search_root.join(f.trim_end_matches('/')),
                String::as_str,
                budget.cancel.as_ref(),
            );
        }
    } else {
        sorted_files.sort();
    }

    let shown_count = sorted_files.len().min(query.max_results);
    let full_displays: Vec<(String, PathBuf)> = sorted_files[..shown_count]
        .iter()
        .map(|f| map_walked_display_path(search_root, rel_prefix, f))
        .collect();

    let display_refs: Vec<&str> = full_displays.iter().map(|(d, _)| d.as_str()).collect();
    let resolved = resolve_base_display(&display_refs, external_base.as_deref());
    let base_line = format_base_header(resolved.base_label.as_deref());
    let stripped_sub = resolved.stripped_sub;
    let short_displays: Vec<String> = resolved
        .display_paths
        .into_iter()
        .map(str::to_string)
        .collect();

    let raw_items: Vec<StatItem> = full_displays
        .into_iter()
        .zip(short_displays)
        .map(|((_, abs), display)| StatItem { display, abs })
        .collect();

    let items = if query.with_stats {
        annotate_items_with_stats(&raw_items, budget)
    } else {
        raw_items.into_iter().map(|it| it.display).collect()
    };

    let truncated = walked.truncated || sorted_files.len() > query.max_results;
    if !truncated {
        return prepend_scan_banner(
            format!("{base_line}{}", items.join("\n")),
            walked,
            false,
            false,
        );
    }

    let omitted_displays: Vec<String> = sorted_files[shown_count..]
        .iter()
        .map(|f| match rel_prefix {
            Some("") | None => f.clone(),
            Some(prefix) => format!("{prefix}/{f}"),
        })
        .collect();
    let omitted_refs: Vec<&str> = omitted_displays.iter().map(String::as_str).collect();
    let dir_summary = summarize_omitted_dirs_for_base(
        &omitted_refs,
        external_base.as_deref(),
        stripped_sub.as_deref(),
        6,
    )
    .format_clause();
    let total_label = if walked.truncated {
        format!("{}+", walked.files.len())
    } else {
        walked.files.len().to_string()
    };
    let mtime_note = if query.sort_by == SortBy::Mtime && walked.truncated {
        "; mtime ordering is partial — newer files outside the scan cap may be omitted"
    } else {
        ""
    };
    let budget_note = if walked.timed_out || walked.dirs_truncated {
        SCAN_BUDGET_REACHED_CLAUSE
    } else {
        ""
    };
    let unit = match query.kind {
        GlobKind::File => "files",
        GlobKind::Directory => "directories",
        GlobKind::All => "entries",
    };
    let suffix = format!(
        "\n... [truncated at {shown_count} of {total_label} {unit}{dir_summary}{mtime_note}{budget_note}]"
    );
    prepend_scan_banner(
        format!("{base_line}{}{suffix}", items.join("\n")),
        walked,
        false,
        sorted_files.len() > shown_count,
    )
}

pub(crate) struct GlobFinalizeParams<'a> {
    pub(crate) query: &'a SearchQuery,
    pub(crate) pattern: &'a str,
    pub(crate) pattern_filter: &'a super::glob_filter::ParsedGlobFilter,
    pub(crate) extra_glob_filter: Option<&'a super::glob_filter::ParsedGlobFilter>,
    pub(crate) search_root: &'a Path,
    pub(crate) base_cwd: &'a Path,
    pub(crate) rel_prefix: Option<&'a str>,
    pub(crate) budget: &'a QueryBudget,
    pub(crate) pre_mtimes: Option<&'a HashMap<String, i128>>,
}

pub(crate) fn finalize_glob_walk_output(
    walked: &WalkResult,
    params: &GlobFinalizeParams<'_>,
) -> SearchBody {
    let GlobFinalizeParams {
        query,
        pattern,
        pattern_filter,
        extra_glob_filter,
        search_root,
        base_cwd,
        rel_prefix,
        budget,
        pre_mtimes,
    } = *params;
    let is_single_positive =
        pattern_filter.positives.len() == 1 && pattern_filter.negatives.is_empty();
    let empty_noun = if query.kind == GlobKind::Directory {
        "directories"
    } else {
        "files"
    };

    if !walked.files.is_empty() {
        let fallback = rel_prefix
            .is_none()
            .then(|| relative_prefix(base_cwd, search_root))
            .flatten();
        return format_glob_walk_result(
            walked,
            search_root,
            rel_prefix.or(fallback.as_deref()),
            query,
            budget,
            pre_mtimes,
        );
    }

    if walked.timed_out || walked.dirs_truncated {
        return prepend_scan_banner(
            format!(
                "(no {empty_noun} matched before scan budget reached — narrow 'path' or 'glob')"
            ),
            walked,
            false,
            false,
        );
    }

    let mismatch_hint = build_glob_path_mismatch_hint(
        base_cwd,
        search_root,
        rel_prefix,
        Some(pattern),
        Some(pattern_filter),
    )
    .or_else(|| {
        build_glob_path_mismatch_hint(
            base_cwd,
            search_root,
            rel_prefix,
            query.glob.as_deref(),
            extra_glob_filter,
        )
    });
    let bare_dir_hint = if mismatch_hint.is_none() && query.kind == GlobKind::File {
        build_bare_dir_glob_hint(base_cwd, search_root, rel_prefix, Some(pattern_filter)).or_else(
            || build_bare_dir_glob_hint(base_cwd, search_root, rel_prefix, extra_glob_filter),
        )
    } else {
        None
    };
    let empty_hint = mismatch_hint.or(bare_dir_hint);
    let base_empty = if empty_hint.is_some() {
        format!("(no {empty_noun} matched)")
    } else {
        glob_empty_message(pattern, is_single_positive, empty_noun)
    };
    let body = match empty_hint {
        Some(hint) => format!("{base_empty}\n{hint}"),
        None if !query.include_ignored && !base_empty.contains("hint:") => {
            format!(
                "{base_empty}\nHint: set include_ignored: true to include gitignored/build paths."
            )
        }
        None => base_empty,
    };
    prepend_scan_banner(body, walked, false, false)
}

pub(crate) fn run_glob_query(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    is_file_target: bool,
    budget: &QueryBudget,
    walk_cache: Option<&BatchWalkCache>,
) -> Result<SearchBody, String> {
    if budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let trimmed_pattern = query.pattern.trim();
    let pattern = if trimmed_pattern.is_empty() {
        "**/*"
    } else {
        trimmed_pattern
    };
    let type_matcher = FileTypeMatcher::build(query.file_type.as_deref())?;
    let pattern_filter =
        parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind)?
            .ok_or_else(|| format!("Invalid glob pattern '{pattern}'"))?;
    let extra_glob_filter =
        parse_glob_filter_for_kind(query.glob.as_deref(), query.case_sensitive, query.kind)?;
    let is_single_positive =
        pattern_filter.positives.len() == 1 && pattern_filter.negatives.is_empty();

    let rel_prefix = (!is_file_target)
        .then(|| relative_prefix(base_cwd, search_root).filter(|p| !p.is_empty()))
        .flatten();

    let matches_entry = |rel_posix: &str, is_dir: bool| {
        let display_rel = rel_prefix
            .as_deref()
            .map(|prefix| format!("{prefix}/{rel_posix}"));
        let test_path = display_rel.as_deref().unwrap_or(rel_posix);
        (is_dir || (type_matcher.matches(rel_posix) && query.includes_test_path(test_path)))
            && pattern_filter.matches_paths(rel_posix, display_rel.as_deref(), is_dir)
            && extra_glob_filter
                .as_ref()
                .is_none_or(|extra| extra.matches_paths(rel_posix, display_rel.as_deref(), is_dir))
    };

    if is_file_target {
        if query.kind == GlobKind::Directory {
            return Ok(SearchBody::new("(no directories matched)".to_string()));
        }
        let rel = display_path_for_file_target(base_cwd, search_root);
        if matches_entry(&rel, false) {
            if matches!(query.output_mode, OutputMode::Count | OutputMode::Summary) {
                let single = [rel];
                let params = GlobSummaryParams {
                    entries: &single,
                    kind: query.kind,
                    rel_prefix: None,
                    external_base: None,
                    max_results: query.max_results,
                    truncated: false,
                    budget_exceeded: false,
                };
                return Ok(SearchBody::new(if query.output_mode == OutputMode::Count {
                    format_glob_count_mode(&params).0
                } else {
                    format_glob_summary_mode(&params)
                }));
            }
            if query.with_stats {
                return Ok(SearchBody::new(
                    annotate_items_with_stats(
                        &[StatItem {
                            display: rel.clone(),
                            abs: search_root.to_path_buf(),
                        }],
                        budget,
                    )
                    .into_iter()
                    .next()
                    .unwrap_or(rel),
                ));
            }
            return Ok(SearchBody::new(rel));
        }
        return Ok(SearchBody::new(glob_empty_message(
            pattern,
            is_single_positive,
            "files",
        )));
    }

    let scan_limit = glob_scan_limit(query);
    let walked = if let Some(cache) = walk_cache
        && let Some(key) = shared_walk_key_for_glob(
            query,
            search_root,
            base_cwd,
            &[Some(&pattern_filter), extra_glob_filter.as_ref()],
        )
        && let Some(shared_cell) = cache.get_or_walk_if_registered(&key, scan_limit, budget)
        && let Some(shared) = shared_cell.get()
        && !shared.truncated
    {
        filter_shared_walk_for_glob(shared, scan_limit, matches_entry)
    } else {
        let walk_opts = build_walk_options(
            query,
            search_root,
            base_cwd,
            &[Some(&pattern_filter), extra_glob_filter.as_ref()],
            scan_limit,
            query.kind,
            budget,
        );
        walk_files(&walk_opts, matches_entry)
    };

    if walked.cancelled || budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let output = finalize_glob_walk_output(
        &walked,
        &GlobFinalizeParams {
            query,
            pattern,
            pattern_filter: &pattern_filter,
            extra_glob_filter: extra_glob_filter.as_ref(),
            search_root,
            base_cwd,
            rel_prefix: rel_prefix.as_deref(),
            budget,
            pre_mtimes: None,
        },
    );
    if budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    Ok(output)
}
