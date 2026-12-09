//! CLI-only, bounded ranking of file names discovered by the regular search walker.

use super::discover::DIR_DISCOVERY_MAX_FILES;
use super::glob::prepend_scan_banner;
use super::walk::{WalkOptions, visit_files};
use crate::parse::types::{
    GlobKind, QueryBudget, abs_posix_display, display_path_for_file_target, relative_prefix,
};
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
fn rank(path: &str, terms: &[String]) -> Option<(usize, usize)> {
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

impl FuzzyFileSearch<'_> {
    pub fn run(&self, cwd: &Path, timeout_secs: u64) -> Result<String, String> {
        let terms: Vec<_> = self
            .pattern
            .split_whitespace()
            .map(|s| s.replace('\\', "/").to_lowercase())
            .collect();
        if terms.is_empty() {
            return Err("Expected at least one fuzzy file name or path fragment.".into());
        }
        let root = match self.path {
            Some(path) => resolve_checked_path(path, cwd)?,
            None => cwd.to_owned(),
        };
        let meta = root
            .metadata()
            .map_err(|err| format!("Cannot access {}: {err}", root.display()))?;
        let no_match = "(no files matched)";
        if meta.is_file() {
            let display = display_path_for_file_target(cwd, &root);
            return Ok(if rank(&display, &terms).is_some() {
                display
            } else {
                no_match.to_owned()
            });
        }
        if !meta.is_dir() {
            return Err(format!("Expected a file or directory: {}", root.display()));
        }

        let budget = QueryBudget::from_timeout_secs(timeout_secs);
        let options = WalkOptions {
            search_root: &root,
            base_cwd: cwd,
            explicit_path: self.path.is_some(),
            include_ignored: self.include_ignored,
            include_hidden: self.include_ignored,
            unignored_dirs: Default::default(),
            exclude_filters: Vec::new(),
            max_files: DIR_DISCOVERY_MAX_FILES,
            max_depth: self.max_depth,
            budget: &budget,
            kind: GlobKind::File,
        };
        let prefix = relative_prefix(cwd, &root);
        let mut top = BinaryHeap::new();
        let walked = visit_files(&options, |rel| {
            let display = match &prefix {
                Some(prefix) if prefix.is_empty() => rel,
                Some(prefix) => format!("{prefix}/{rel}"),
                None => abs_posix_display(&root.join(rel)),
            };
            if let Some(score) = rank(&display, &terms) {
                top.push((Reverse(score), display));
                if top.len() > self.max_results {
                    top.pop();
                }
            }
        });
        let body = if top.is_empty() {
            no_match.to_owned()
        } else {
            top.into_sorted_vec()
                .into_iter()
                .map(|(_, path)| path)
                .collect::<Vec<_>>()
                .join("\n")
        };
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
