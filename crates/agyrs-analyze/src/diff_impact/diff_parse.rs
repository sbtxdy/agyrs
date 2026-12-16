//! Unified diff parser for `diff_impact`.

pub(crate) use agyrs_core::git::{parse_diff_git_header, strip_ab_prefix, unquote_git_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileDiffStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

impl FileDiffStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Modified => "Modified",
            Self::Deleted => "Deleted",
            Self::Renamed => "Renamed",
        }
    }
}

/// 1-based inclusive line range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineRange {
    pub start: usize,
    pub end: usize,
}

impl LineRange {
    pub(crate) fn overlaps(self, start: usize, end: usize) -> bool {
        self.start <= end && start <= self.end
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedFileDiff {
    pub status: FileDiffStatus,
    pub old_path: String,
    pub new_path: String,
    pub old_oid: Option<String>,
    pub new_oid: Option<String>,
    pub old_ranges: Vec<LineRange>,
    pub new_ranges: Vec<LineRange>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub is_binary: bool,
}

fn is_valid_nonzero_oid_hex(hex: &str) -> bool {
    (hex.len() == 40 || hex.len() == 64)
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && hex.bytes().any(|b| b != b'0')
}

fn parse_hunk_side(token: &str) -> Option<(usize, usize)> {
    if let Some((start_s, count_s)) = token.split_once(',') {
        let start = start_s.parse::<usize>().ok()?;
        let count = count_s.parse::<usize>().ok()?;
        Some((start, count))
    } else {
        let start = token.parse::<usize>().ok()?;
        Some((start, 1))
    }
}

/// Parses `@@ -old_start[,old_count] +new_start[,new_count] @@...`
fn parse_hunk_header(line: &str) -> Option<((usize, usize), (usize, usize))> {
    let rest = line.strip_prefix("@@ -")?;
    let end_idx = rest.find(" @@")?;
    let header_body = &rest[..end_idx];
    let (old_tok, new_tok_raw) = header_body.split_once(" +")?;
    let old_side = parse_hunk_side(old_tok.trim())?;
    let new_side = parse_hunk_side(new_tok_raw.trim())?;
    Some((old_side, new_side))
}

/// Parses raw `git diff --unified=0 --no-color --find-renames` output into structured per-file diffs.
pub(crate) fn parse_unified_diff(diff_text: &str) -> Vec<ParsedFileDiff> {
    let mut files: Vec<ParsedFileDiff> = Vec::new();
    let mut current: Option<ParsedFileDiff> = None;
    let mut in_hunk = false;

    for raw_line in diff_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("diff --git ") {
            if let Some(done) = current.take() {
                files.push(done);
            }
            let (old_path, new_path) = parse_diff_git_header(line).unwrap_or_default();
            current = Some(ParsedFileDiff {
                status: FileDiffStatus::Modified,
                old_path,
                new_path,
                old_oid: None,
                new_oid: None,
                old_ranges: Vec::new(),
                new_ranges: Vec::new(),
                added_lines: 0,
                removed_lines: 0,
                is_binary: false,
            });
            in_hunk = false;
            continue;
        }

        let Some(file) = current.as_mut() else {
            continue;
        };

        if line.starts_with("@@ ") {
            in_hunk = true;
            if let Some(((old_start, old_count), (new_start, new_count))) = parse_hunk_header(line)
            {
                if old_count > 0 && old_start > 0 {
                    file.old_ranges.push(LineRange {
                        start: old_start,
                        end: old_start.saturating_add(old_count - 1),
                    });
                }
                if new_count > 0 && new_start > 0 {
                    file.new_ranges.push(LineRange {
                        start: new_start,
                        end: new_start.saturating_add(new_count - 1),
                    });
                }
            }
            continue;
        }

        if in_hunk {
            if line.starts_with('+') {
                file.added_lines += 1;
            } else if line.starts_with('-') {
                file.removed_lines += 1;
            }
            continue;
        }

        if line.starts_with("new file mode ") {
            file.status = FileDiffStatus::Added;
        } else if line.starts_with("deleted file mode ") {
            file.status = FileDiffStatus::Deleted;
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            file.status = FileDiffStatus::Renamed;
            file.old_path = unquote_git_path(rest);
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            file.status = FileDiffStatus::Renamed;
            file.new_path = unquote_git_path(rest);
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let trimmed = rest.trim();
            if trimmed == "/dev/null" {
                file.status = FileDiffStatus::Added;
            } else {
                let p = strip_ab_prefix(trimmed, "a/");
                if !p.is_empty() {
                    file.old_path = p;
                }
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let trimmed = rest.trim();
            if trimmed == "/dev/null" {
                file.status = FileDiffStatus::Deleted;
            } else {
                let p = strip_ab_prefix(trimmed, "b/");
                if !p.is_empty() {
                    file.new_path = p;
                }
            }
        } else if let Some(rest) = line.strip_prefix("index ") {
            let hashes = rest.split_whitespace().next().unwrap_or("");
            if let Some((old_hex, new_hex)) = hashes.split_once("..") {
                if is_valid_nonzero_oid_hex(old_hex) {
                    file.old_oid = Some(old_hex.to_string());
                }
                if is_valid_nonzero_oid_hex(new_hex) {
                    file.new_oid = Some(new_hex.to_string());
                }
            }
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.is_binary = true;
        }
    }

    if let Some(done) = current {
        files.push(done);
    }

    files
}
