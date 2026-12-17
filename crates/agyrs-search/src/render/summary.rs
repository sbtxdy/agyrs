//! Search aggregates, omitted-directory summaries and scan coverage notes.

use super::format::format_empty_body;
use crate::parse::types::{
    DIR_PER_FILE_CAP, DIR_SEARCH_MAX_FILE_BYTES, FileMatches, GlobKind, MAX_SKIP_SAMPLES,
    OutputMode, SearchQuery, SkipNotesInfo, TextCost, TextSearchResult, measure_cost,
};
use agyrs_core::paths::{extract_common_base_dir, parent_posix};
use std::collections::HashMap;

pub(crate) const SCAN_BUDGET_REACHED_CLAUSE: &str =
    "; scan budget reached — narrow 'path' or 'glob'";

pub struct ResolvedBaseDisplay<'a> {
    pub base_label: Option<String>,
    pub stripped_sub: Option<String>,
    pub display_paths: Vec<&'a str>,
}

pub fn format_base_header(label: Option<&str>) -> String {
    label
        .map(|l| format!("[Base: \"{l}\"]\n"))
        .unwrap_or_default()
}

pub fn resolve_base_display<'a>(
    raw_paths: &[&'a str],
    external_base: Option<&str>,
) -> ResolvedBaseDisplay<'a> {
    match (external_base, extract_common_base_dir(raw_paths)) {
        (Some(ext), Some((sub, rels))) => {
            let combined = if ext.ends_with('/') {
                format!("{ext}{sub}")
            } else {
                format!("{ext}/{sub}")
            };
            ResolvedBaseDisplay {
                base_label: Some(combined),
                stripped_sub: Some(sub),
                display_paths: rels,
            }
        }
        (Some(ext), None) => ResolvedBaseDisplay {
            base_label: Some(ext.to_string()),
            stripped_sub: None,
            display_paths: raw_paths.to_vec(),
        },
        (None, Some((prefix, rels))) => ResolvedBaseDisplay {
            base_label: Some(prefix.clone()),
            stripped_sub: Some(prefix),
            display_paths: rels,
        },
        (None, None) => ResolvedBaseDisplay {
            base_label: None,
            stripped_sub: None,
            display_paths: raw_paths.to_vec(),
        },
    }
}

pub struct OmittedDirsSummary {
    pub label: String,
    pub buckets: Vec<String>,
}

impl OmittedDirsSummary {
    pub fn format_clause(&self) -> String {
        if self.buckets.is_empty() {
            String::new()
        } else {
            format!("; {}: {}", self.label, self.buckets.join(", "))
        }
    }
}

fn dir_segments(path: &str) -> Vec<&str> {
    let dir = path.strip_suffix('/').unwrap_or_else(|| parent_posix(path));
    dir.split('/').filter(|s| !s.is_empty()).collect()
}

fn format_top_counts<K: Ord + std::fmt::Display>(
    entries: impl IntoIterator<Item = (K, usize)>,
    limit: usize,
) -> Vec<String> {
    let mut list: Vec<(K, usize)> = entries.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list.into_iter()
        .take(limit)
        .map(|(label, cnt)| format!("{label} ({cnt})"))
        .collect()
}

fn bucket_dirs_adaptive(paths: &[&str], root_label: &str, max_dirs: usize) -> Vec<String> {
    if paths.is_empty() || max_dirs == 0 {
        return Vec::new();
    }
    let segs_list: Vec<Vec<&str>> = paths.iter().map(|p| dir_segments(p)).collect();
    let max_seg_len = segs_list.iter().map(Vec::len).max().unwrap_or(0);

    let mut depth = 1usize;
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    loop {
        dir_counts.clear();
        for segs in &segs_list {
            let bucket = if segs.is_empty() {
                root_label.to_string()
            } else {
                format!("{}/", segs[..depth.min(segs.len())].join("/"))
            };
            *dir_counts.entry(bucket).or_insert(0) += 1;
        }
        if dir_counts.len() > 1 || depth >= max_seg_len {
            break;
        }
        depth += 1;
    }

    format_top_counts(dir_counts, max_dirs)
}

pub fn summarize_omitted_dirs_for_base(
    omitted_files: &[&str],
    external_base: Option<&str>,
    stripped_sub: Option<&str>,
    max_dirs: usize,
) -> OmittedDirsSummary {
    if omitted_files.is_empty() || max_dirs == 0 {
        return OmittedDirsSummary {
            label: "omitted dirs".to_string(),
            buckets: Vec::new(),
        };
    }

    if let Some(sub) = stripped_sub.filter(|s| !s.is_empty()) {
        let sub_with_slash = format!("{sub}/");
        let stripped: Option<Vec<&str>> = omitted_files
            .iter()
            .map(|p| p.strip_prefix(&sub_with_slash))
            .collect();
        if let Some(stripped) = stripped {
            return OmittedDirsSummary {
                label: "omitted dirs (under Base)".to_string(),
                buckets: bucket_dirs_adaptive(&stripped, "./", max_dirs),
            };
        }
        let label = match external_base {
            None => "omitted dirs (from cwd)".to_string(),
            Some(ext) => format!("omitted dirs (from {ext})"),
        };
        return OmittedDirsSummary {
            label,
            buckets: bucket_dirs_adaptive(omitted_files, "(root)", max_dirs),
        };
    }

    if external_base.is_some() {
        return OmittedDirsSummary {
            label: "omitted dirs (under Base)".to_string(),
            buckets: bucket_dirs_adaptive(omitted_files, "./", max_dirs),
        };
    }

    OmittedDirsSummary {
        label: "omitted dirs".to_string(),
        buckets: bucket_dirs_adaptive(omitted_files, "(root)", max_dirs),
    }
}

pub fn format_per_file_cap_note(per_file_cap_files: &[String]) -> String {
    if per_file_cap_files.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = per_file_cap_files
        .iter()
        .take(MAX_SKIP_SAMPLES)
        .map(String::as_str)
        .collect();
    let more = if per_file_cap_files.len() > MAX_SKIP_SAMPLES {
        format!(" (+{} more)", per_file_cap_files.len() - MAX_SKIP_SAMPLES)
    } else {
        String::new()
    };
    format!(
        "; per-file cap ({DIR_PER_FILE_CAP}) reached in: {}{more}",
        shown.join(", ")
    )
}

pub fn format_incomplete_scan_banner(
    budget_exceeded: bool,
    discovery_truncated: bool,
    skip_notes: &SkipNotesInfo,
) -> Option<String> {
    let mut reasons = Vec::new();
    if budget_exceeded {
        reasons.push("scan budget reached".to_string());
    }
    if discovery_truncated {
        reasons.push("file discovery capped".to_string());
    }
    if skip_notes.unreachable_dirs > 0 {
        let noun = if skip_notes.unreachable_dirs == 1 {
            "dir"
        } else {
            "dirs"
        };
        reasons.push(format!(
            "{} unreachable {noun} (blind spot)",
            skip_notes.unreachable_dirs
        ));
    }
    if skip_notes.oversized_skipped > 0 {
        reasons.push(format!("{} oversized", skip_notes.oversized_skipped));
    }
    if skip_notes.skipped_errors > 0 {
        reasons.push(format!("{} unreadable", skip_notes.skipped_errors));
    }
    if skip_notes.encoding_skipped > 0 {
        reasons.push(format!("{} encoding-skipped", skip_notes.encoding_skipped));
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "[incomplete scan: {}; matches are a lower bound]",
            reasons.join(", ")
        )
    })
}

fn format_skip_samples(samples: &[String], include_samples: bool) -> String {
    if !include_samples || samples.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = samples
        .iter()
        .take(MAX_SKIP_SAMPLES)
        .map(String::as_str)
        .collect();
    format!(": {}", shown.join(", "))
}

pub fn format_skip_notes(info: &SkipNotesInfo, include_samples: bool) -> String {
    fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
        if n == 1 { one } else { many }
    }
    let mut lines = Vec::new();
    if info.unreachable_dirs > 0 {
        let n = info.unreachable_dirs;
        let noun = plural(n, "directory", "directories");
        let sample_part = format_skip_samples(&info.unreachable_dir_samples, include_samples);
        lines.push(format!(
            "[note: {n} unreachable {noun} (not entered — coverage blind spot){sample_part}]"
        ));
    }
    if info.skipped_errors > 0 {
        let n = info.skipped_errors;
        let noun = plural(n, "path", "paths");
        let sample_part = format_skip_samples(&info.skipped_samples, include_samples);
        lines.push(format!(
            "[note: skipped {n} unreadable {noun}{sample_part}]"
        ));
    }
    if info.encoding_skipped > 0 {
        let n = info.encoding_skipped;
        let noun = plural(n, "file", "files");
        let sample_part = format_skip_samples(&info.encoding_skipped_samples, include_samples);
        if let Some(enc) = info.encoding_skipped_for.as_deref() {
            lines.push(format!(
                "[note: skipped {n} undecodable {noun} for encoding \"{enc}\"{sample_part}]"
            ));
        } else {
            lines.push(format!(
                "[note: skipped {n} non-UTF-8 {noun} (pass encoding: \"gb18030\" to search){sample_part}]"
            ));
        }
    }
    if info.oversized_skipped > 0 {
        let n = info.oversized_skipped;
        let noun = plural(n, "file", "files");
        let sample_part = format_skip_samples(&info.oversized_samples, include_samples);
        let mib = DIR_SEARCH_MAX_FILE_BYTES / (1024 * 1024);
        lines.push(format!(
            "[note: skipped {n} oversized {noun} (>{mib} MiB){sample_part} — search directly with path: \"<file>\" (50 MiB cap)]"
        ));
    }
    // Disclose exact reached-binary skips alongside coverage gaps without adding noise to clean scans.
    if info.binary_skipped > 0 && !info.is_empty() {
        let n = info.binary_skipped;
        let noun = plural(n, "file", "files");
        lines.push(format!("[note: skipped {n} reached binary {noun}]"));
    }
    lines.join("\n")
}

pub fn resolve_skip_note_suffix(
    skip_notes: &SkipNotesInfo,
    header_cost: TextCost,
    char_budget: usize,
    byte_budget: usize,
) -> String {
    if skip_notes.is_empty() {
        return String::new();
    }
    for (include_samples, margin) in [(true, 24usize), (false, 16usize)] {
        let text = format_skip_notes(skip_notes, include_samples);
        if text.is_empty() {
            continue;
        }
        let suffix = format!("\n{text}");
        let margin_cost = TextCost {
            chars: margin,
            bytes: margin,
        };
        if (header_cost + measure_cost(&suffix) + margin_cost).fits(char_budget, byte_budget) {
            return suffix;
        }
    }
    String::new()
}

fn file_match_count(fm: &FileMatches) -> usize {
    if fm.count > 0 || fm.lines.is_empty() {
        fm.count
    } else {
        fm.lines.iter().filter(|l| l.is_match).count()
    }
}

pub fn format_summary_mode(query: &SearchQuery, res: &TextSearchResult) -> String {
    let incomplete_banner = format_incomplete_scan_banner(
        res.budget_exceeded,
        res.discovery_truncated,
        &res.skip_notes,
    );
    let skip_notes = format_skip_notes(&res.skip_notes, true);
    let skip_suffix = if skip_notes.is_empty() {
        String::new()
    } else {
        format!("\n{skip_notes}")
    };

    if res.files.is_empty() {
        let empty = format_empty_body(query, res);
        return match incomplete_banner {
            Some(banner) => format!("{banner}\n{empty}{skip_suffix}"),
            None => format!("{empty}{skip_suffix}"),
        };
    }

    let totals_only = query.output_mode == OutputMode::Totals;
    let mut file_counts = Vec::with_capacity(if totals_only { 0 } else { res.files.len() });
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    let mut summed_matches = 0usize;

    for fm in &res.files {
        let count = file_match_count(fm);
        summed_matches += count;
        if totals_only {
            continue;
        }
        file_counts.push((fm.file.as_str(), count));
        let dir = match fm.file.rfind('/') {
            None => "./".to_string(),
            Some(slash) => format!("{}/", &fm.file[..slash]),
        };
        *dir_counts.entry(dir).or_insert(0) += count;
    }

    let total_matches = summed_matches.max(res.total_matches);
    // Keep summary's existing labels stable for clients that parse the line.
    let file_noun = if totals_only && res.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let match_noun = if totals_only && total_matches == 1 {
        "match"
    } else {
        "matches"
    };

    let trunc_tag = if res.truncated { " (truncated)" } else { "" };
    let budget_tag = if res.budget_exceeded {
        " [scan budget reached]"
    } else {
        ""
    };
    let incomplete_tag = if incomplete_banner.is_some() {
        " (incomplete scan; lower bound)"
    } else {
        ""
    };
    let mut lines = Vec::with_capacity(5);
    if let Some(ext) = res.external_base.as_deref() {
        lines.push(format!("[Base: \"{ext}\"]"));
    }
    lines.push(format!(
        "Total: {total_matches} {match_noun} across {} {file_noun}{trunc_tag}{budget_tag}{incomplete_tag}",
        res.files.len()
    ));
    if !totals_only {
        let top_dirs = format_top_counts(dir_counts, 8);
        let top_files = format_top_counts(file_counts, 5);
        lines.push(format!("Top dirs: {}", top_dirs.join(", ")));
        lines.push(format!("Top files: {}", top_files.join(", ")));
    }
    if !skip_notes.is_empty() {
        lines.push(skip_notes);
    }
    lines.join("\n")
}

const MAX_GLOB_SUMMARY_DIRS: usize = 12;
const MAX_GLOB_SUMMARY_EXTS: usize = 12;

pub struct GlobSummaryParams<'a> {
    pub entries: &'a [String],
    pub kind: GlobKind,
    pub rel_prefix: Option<&'a str>,
    pub external_base: Option<&'a str>,
    pub max_results: usize,
    pub truncated: bool,
    pub budget_exceeded: bool,
}

fn glob_entry_display(entry: &str, rel_prefix: Option<&str>) -> String {
    match rel_prefix {
        Some(prefix) if !prefix.is_empty() => format!("{prefix}/{entry}"),
        _ => entry.to_string(),
    }
}

fn glob_entry_dir_bucket(display: &str) -> String {
    let trimmed = display.trim_end_matches('/');
    let parent = parent_posix(trimmed);
    if parent.is_empty() {
        "./".to_string()
    } else {
        format!("{parent}/")
    }
}

fn glob_file_extension(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    if let Some(dot) = base.rfind('.')
        && dot > 0
        && dot + 1 < base.len()
    {
        format!(".{}", base[dot + 1..].to_ascii_lowercase())
    } else {
        "(no ext)".to_string()
    }
}

fn format_glob_total_line(
    kind: GlobKind,
    file_count: usize,
    dir_count: usize,
    unique_dirs: usize,
    truncated: bool,
    budget_exceeded: bool,
) -> String {
    let plural = |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
    let total = file_count + dir_count;
    let plus = if truncated { "+" } else { "" };
    let trunc_tag = if truncated { " (truncated)" } else { "" };
    let budget_tag = if budget_exceeded {
        " [scan budget reached]"
    } else {
        ""
    };
    match kind {
        GlobKind::File => format!(
            "Total: {file_count}{plus} {} across {unique_dirs} {}{trunc_tag}{budget_tag}",
            plural(file_count, "file", "files"),
            plural(unique_dirs, "directory", "directories"),
        ),
        GlobKind::Directory => format!(
            "Total: {dir_count}{plus} {}{trunc_tag}{budget_tag}",
            plural(dir_count, "directory", "directories"),
        ),
        GlobKind::All => format!(
            "Total: {total}{plus} {} ({file_count} {}, {dir_count} {}){trunc_tag}{budget_tag}",
            plural(total, "entry", "entries"),
            plural(file_count, "file", "files"),
            plural(dir_count, "directory", "directories"),
        ),
    }
}

fn collect_glob_buckets(
    entries: &[String],
    rel_prefix: Option<&str>,
    include_extensions: bool,
) -> (usize, usize, HashMap<String, usize>, HashMap<String, usize>) {
    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    let mut ext_counts: HashMap<String, usize> = HashMap::new();

    for entry in entries {
        let display = glob_entry_display(entry, rel_prefix);
        let is_dir = display.ends_with('/');
        if is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
            if include_extensions {
                let ext = glob_file_extension(&display);
                *ext_counts.entry(ext).or_insert(0) += 1;
            }
        }
        let dir = glob_entry_dir_bucket(&display);
        *dir_counts.entry(dir).or_insert(0) += 1;
    }

    (file_count, dir_count, dir_counts, ext_counts)
}

fn format_top_counts_with_overflow<K: Ord + std::fmt::Display>(
    entries: HashMap<K, usize>,
    limit: usize,
) -> String {
    let total_keys = entries.len();
    let mut shown = format_top_counts(entries, limit);
    if total_keys > limit {
        shown.push(format!("+{} more", total_keys - limit));
    }
    shown.join(", ")
}

pub fn format_glob_counts(mode: OutputMode, p: &GlobSummaryParams<'_>) -> (String, bool) {
    let (file_count, dir_count, dir_counts, ext_counts) =
        collect_glob_buckets(p.entries, p.rel_prefix, mode == OutputMode::Summary);
    let unique_dirs = dir_counts.len();
    let mut lines = Vec::with_capacity(4);
    if let Some(ext) = p.external_base {
        lines.push(format!("[Base: \"{ext}\"]"));
    }
    lines.push(format_glob_total_line(
        p.kind,
        file_count,
        dir_count,
        unique_dirs,
        p.truncated,
        p.budget_exceeded,
    ));
    if mode == OutputMode::Count {
        let mut sorted_dirs: Vec<(String, usize)> = dir_counts.into_iter().collect();
        sorted_dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let shown = sorted_dirs.len().min(p.max_results);
        for (dir, cnt) in sorted_dirs.iter().take(shown) {
            lines.push(format!("{dir}: {cnt}"));
        }
        if sorted_dirs.len() > shown {
            lines.push(format!(
                "... [truncated: showing {shown} of {} directories]",
                sorted_dirs.len()
            ));
        }
        return (lines.join("\n"), sorted_dirs.len() > shown);
    }
    if mode == OutputMode::Summary {
        if !dir_counts.is_empty() {
            lines.push(format!(
                "Top dirs: {}",
                format_top_counts_with_overflow(dir_counts, MAX_GLOB_SUMMARY_DIRS)
            ));
        }
        if !ext_counts.is_empty() {
            lines.push(format!(
                "Extensions: {}",
                format_top_counts_with_overflow(ext_counts, MAX_GLOB_SUMMARY_EXTS)
            ));
        }
    }
    (lines.join("\n"), false)
}
