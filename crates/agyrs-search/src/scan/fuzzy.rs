//! Bounded fuzzy ranking of file names across cold disk walks and indexed catalogs.

use super::discover::DIR_DISCOVERY_MAX_FILES;
use super::glob::prepend_scan_banner;
use super::glob_filter::{parse_glob_filter, resolve_unignored_dirs};
use super::matcher::FileTypeMatcher;
use super::walk::{WalkOptions, visit_files, walk_files};
use crate::parse::types::{
    DEFAULT_MAX_LINE_CHARS, GlobKind, QueryBudget, abs_posix_display, display_path_for_file_target,
    relative_prefix,
};
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::paths::resolve_checked_path;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;

pub struct FuzzyFileSearch<'a> {
    pub pattern: &'a str,
    pub path: Option<&'a str>,
    pub include_ignored: bool,
    pub max_depth: Option<usize>,
    pub max_results: usize,
}

struct MatchText {
    folded: String,
    word_starts: Vec<usize>,
    initials: String,
}

impl MatchText {
    fn new(text: &str) -> Self {
        let mut folded = String::with_capacity(text.len());
        let mut word_starts = Vec::new();
        let mut initials = String::new();
        let mut previous = ' ';
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let next = chars.peek().copied();
            let starts_word = ch.is_alphanumeric()
                && (!previous.is_alphanumeric()
                    || (previous.is_lowercase() && ch.is_uppercase())
                    || (previous.is_uppercase()
                        && ch.is_uppercase()
                        && next.is_some_and(char::is_lowercase))
                    || (previous.is_ascii_digit() && ch.is_alphabetic())
                    || (previous.is_alphabetic() && ch.is_ascii_digit()));
            if starts_word {
                word_starts.push(folded.len());
                initials.extend(ch.to_lowercase());
            }
            folded.extend(ch.to_lowercase());
            previous = ch;
        }
        Self {
            folded,
            word_starts,
            initials,
        }
    }

    fn quality(&self, term: &str) -> Option<usize> {
        if self.folded == term {
            Some(6)
        } else if self.folded.starts_with(term) {
            Some(5)
        } else if self
            .word_starts
            .iter()
            .any(|&i| self.folded[i..].starts_with(term))
        {
            Some(4)
        } else if is_subsequence(term, &self.initials) {
            Some(3)
        } else if self.folded.contains(term) {
            Some(2)
        } else {
            is_subsequence(term, &self.folded).then_some(1)
        }
    }
}

fn is_subsequence(term: &str, text: &str) -> bool {
    let mut chars = text.chars();
    term.chars().all(|wanted| chars.any(|ch| ch == wanted))
}

/// Prefer matches inside the basename, then contiguous and word-boundary matches.
/// The heap breaks equal scores by the displayed path's lexical order.
pub(crate) fn rank_fuzzy_path(path: &str, terms: &[String]) -> Option<(usize, usize)> {
    let name = MatchText::new(path.rsplit('/').next().unwrap_or(path));
    let mut full_path = None;
    let mut basename_hits = 0;
    let mut quality = 0;
    for term in terms {
        if let Some(score) = name.quality(term) {
            basename_hits += 1;
            quality += score;
        } else {
            quality += full_path
                .get_or_insert_with(|| MatchText::new(path))
                .quality(term)?;
        }
    }
    Some((basename_hits, quality))
}

#[cfg(test)]
fn rank(path: &str, terms: &[String]) -> Option<(usize, usize)> {
    rank_fuzzy_path(path, terms)
}

pub(crate) fn parse_fuzzy_terms(pattern: &str) -> Result<Vec<String>, String> {
    let terms: Vec<_> = pattern
        .split_whitespace()
        .map(|s| s.replace('\\', "/").to_lowercase())
        .collect();
    if terms.is_empty() {
        return Err("Expected at least one fuzzy file name or path fragment.".into());
    }
    Ok(terms)
}

pub(crate) fn clamp_fuzzy_line(line: &str, max_line_chars: usize) -> String {
    let limit = max_line_chars.max(4);
    if line.chars().count() <= limit {
        return line.to_string();
    }
    let prefix = slice_safe_chars(line, limit - 3);
    format!("{prefix}...")
}

pub(crate) fn format_fuzzy_matches(
    top: BinaryHeap<(Reverse<(usize, usize)>, String)>,
    max_line_chars: usize,
) -> String {
    if top.is_empty() {
        "(no files matched)".to_owned()
    } else {
        top.into_sorted_vec()
            .into_iter()
            .map(|(_, path)| clamp_fuzzy_line(&path, max_line_chars))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(crate) fn push_fuzzy_candidate(
    top: &mut BinaryHeap<(Reverse<(usize, usize)>, String)>,
    display: String,
    terms: &[String],
    max_results: usize,
) {
    if max_results == 0 {
        return;
    }
    if let Some(score) = rank_fuzzy_path(&display, terms) {
        top.push((Reverse(score), display));
        if top.len() > max_results {
            top.pop();
        }
    }
}

pub(crate) struct FuzzyResolveOptions<'a> {
    pub(crate) base_cwd: &'a Path,
    pub(crate) root: &'a Path,
    pub(crate) meta: &'a std::fs::Metadata,
    pub(crate) glob: Option<&'a str>,
    pub(crate) file_type: Option<&'a str>,
    pub(crate) exclude_tests: bool,
    pub(crate) max_line_chars: usize,
    pub(crate) budget: &'a QueryBudget,
}

impl FuzzyFileSearch<'_> {
    pub fn run(&self, cwd: &Path, timeout_secs: u64) -> Result<String, String> {
        self.run_filtered(cwd, None, None, timeout_secs)
    }

    pub fn run_filtered(
        &self,
        cwd: &Path,
        glob: Option<&str>,
        file_type: Option<&str>,
        timeout_secs: u64,
    ) -> Result<String, String> {
        let root = match self.path {
            Some(path) => resolve_checked_path(path, cwd)?,
            None => cwd.to_owned(),
        };
        let meta = root
            .metadata()
            .map_err(|err| format!("Cannot access {}: {err}", root.display()))?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(format!("Expected a file or directory: {}", root.display()));
        }
        let budget = QueryBudget::from_timeout_secs(timeout_secs);
        self.run_with_resolved(&FuzzyResolveOptions {
            base_cwd: cwd,
            root: &root,
            meta: &meta,
            glob,
            file_type,
            exclude_tests: false,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            budget: &budget,
        })
    }

    pub(crate) fn run_with_resolved(
        &self,
        opts: &FuzzyResolveOptions<'_>,
    ) -> Result<String, String> {
        let base_cwd = opts.base_cwd;
        let root = opts.root;
        let meta = opts.meta;
        let glob = opts.glob;
        let file_type = opts.file_type;
        let exclude_tests = opts.exclude_tests;
        let max_line_chars = opts.max_line_chars;
        let budget = opts.budget;
        let terms = parse_fuzzy_terms(self.pattern)?;
        let type_matcher = FileTypeMatcher::build(file_type)?;
        let glob_filter = parse_glob_filter(glob, false)?;
        let no_match = "(no files matched)";

        if meta.is_file() {
            let display = display_path_for_file_target(base_cwd, root);
            let allowed = type_matcher.matches(&display)
                && (!exclude_tests || agyrs_core::lang::test_base(root).is_none())
                && glob_filter.as_ref().is_none_or(|gf| gf.matches(&display));
            return Ok(
                if self.max_results > 0 && allowed && rank_fuzzy_path(&display, &terms).is_some() {
                    clamp_fuzzy_line(&display, max_line_chars)
                } else {
                    no_match.to_owned()
                },
            );
        }
        if !meta.is_dir() {
            return Err(format!("Expected a file or directory: {}", root.display()));
        }

        let include_hidden =
            self.include_ignored || glob_filter.as_ref().is_some_and(|gf| gf.targets_hidden);
        let unignored_dirs = resolve_unignored_dirs(self.include_ignored, &[glob_filter.as_ref()]);
        let exclude_filters = glob_filter
            .iter()
            .filter(|gf| gf.has_negatives())
            .cloned()
            .collect();
        let options = WalkOptions {
            search_root: root,
            base_cwd,
            explicit_path: self.path.is_some(),
            include_ignored: self.include_ignored,
            include_hidden,
            unignored_dirs,
            exclude_filters,
            max_files: DIR_DISCOVERY_MAX_FILES,
            max_depth: self.max_depth,
            budget,
            kind: GlobKind::File,
        };
        let prefix = relative_prefix(base_cwd, root);
        let display_prefix = prefix.as_deref().filter(|s| !s.is_empty());
        let format_display = |rel: &str| match &prefix {
            Some(p) if p.is_empty() => rel.to_string(),
            Some(p) => format!("{p}/{rel}"),
            None => abs_posix_display(&root.join(rel)),
        };

        let mut top = BinaryHeap::new();
        let has_filters = glob_filter.is_some() || file_type.is_some() || exclude_tests;
        let walked = if has_filters {
            let walked = walk_files(&options, |rel, _| {
                if !type_matcher.matches(rel) {
                    return false;
                }
                if exclude_tests && agyrs_core::lang::test_base(&root.join(rel)).is_some() {
                    return false;
                }
                let display_rel = display_prefix.map(|p| format!("{p}/{rel}"));
                glob_filter
                    .as_ref()
                    .is_none_or(|gf| gf.matches_paths(rel, display_rel.as_deref(), false))
            });
            for rel in &walked.files {
                push_fuzzy_candidate(&mut top, format_display(rel), &terms, self.max_results);
            }
            walked
        } else {
            visit_files(&options, |rel| {
                push_fuzzy_candidate(&mut top, format_display(&rel), &terms, self.max_results);
            })
        };
        let body = format_fuzzy_matches(top, max_line_chars);
        let discovery_capped = walked.truncated && !walked.timed_out && !walked.dirs_truncated;
        Ok(prepend_scan_banner(body, &walked, discovery_capped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_acronym_and_digit_word_boundaries() {
        let http = MatchText::new("HTTPServer.rs");
        assert_eq!(http.quality("server"), Some(4));
        assert_eq!(http.quality("hs"), Some(3));

        let iocp = MatchText::new("IOCPReactor.rs");
        assert_eq!(iocp.quality("reactor"), Some(4));
        assert_eq!(iocp.quality("ir"), Some(3));

        let win32 = MatchText::new("win32Api.rs");
        assert_eq!(win32.quality("api"), Some(4));
        assert_eq!(win32.quality("32"), Some(4));

        let sha = MatchText::new("sha256Check.rs");
        assert_eq!(sha.quality("check"), Some(4));
        assert_eq!(sha.quality("256"), Some(4));
    }

    #[test]
    fn preserves_camel_and_snake_case_ranking() {
        let up = MatchText::new("UP.rs");
        let camel = MatchText::new("UserProfile.rs");
        let snake = MatchText::new("user_profile.rs");
        let sub = MatchText::new("makeup.rs");

        assert_eq!(up.quality("up"), Some(5));
        assert_eq!(camel.quality("up"), Some(3));
        assert_eq!(snake.quality("up"), Some(3));
        assert_eq!(camel.quality("profile"), Some(4));
        assert_eq!(snake.quality("profile"), Some(4));
        assert_eq!(sub.quality("up"), Some(2));

        assert!(rank("src/a/UP.rs", &["up".into()]) > rank("src/UserProfile.rs", &["up".into()]));
        assert!(rank("src/UserProfile.rs", &["up".into()]) > rank("src/makeup.rs", &["up".into()]));
    }
}
