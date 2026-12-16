//! Self-navigating omitted-file summary for spilled `batch_search` git diff output.

use agyrs_core::git::{parse_diff_git_header, unquote_git_path};

const MAX_SCAN_BYTES: usize = 256 * 1024;
const MAX_SCAN_LINES: usize = 16_384;
const MAX_NAV_FILES: usize = 8;
const MAX_NAV_BYTES: usize = 512;
const MIN_NAV_BUDGET: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffFileSummary {
    path: String,
    first_omitted_line: usize,
    added: usize,
    removed: usize,
    binary: bool,
}

#[derive(Default)]
struct ActiveDiffFile {
    path: String,
    first_omitted_line: Option<usize>,
    added: usize,
    removed: usize,
    binary: bool,
    in_hunk: bool,
}

impl ActiveDiffFile {
    fn start(path: String, line_no: usize, shown_lines: usize) -> Self {
        Self {
            path,
            first_omitted_line: (line_no > shown_lines).then_some(line_no),
            added: 0,
            removed: 0,
            binary: false,
            in_hunk: false,
        }
    }

    fn observe(&mut self, line: &str, line_no: usize, shown_lines: usize) {
        let omitted = line_no > shown_lines;
        if let Some(target) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            self.path = unquote_git_path(target);
            if omitted {
                self.first_omitted_line.get_or_insert(line_no);
            }
            return;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            self.binary = true;
            if omitted {
                self.first_omitted_line.get_or_insert(line_no);
            }
            return;
        }
        if line.starts_with("@@ -") {
            self.in_hunk = true;
            if omitted {
                self.first_omitted_line.get_or_insert(line_no);
            }
            return;
        }
        if !self.in_hunk || !omitted {
            return;
        }
        if line.starts_with('+') && !line.starts_with("+++ ") {
            self.added += 1;
            self.first_omitted_line.get_or_insert(line_no);
        } else if line.starts_with('-') && !line.starts_with("--- ") {
            self.removed += 1;
            self.first_omitted_line.get_or_insert(line_no);
        } else if line.starts_with(' ') || line.starts_with('\\') {
            self.first_omitted_line.get_or_insert(line_no);
        }
    }

    fn finish(self) -> Option<DiffFileSummary> {
        let first_omitted_line = self.first_omitted_line?;
        Some(DiffFileSummary {
            path: self.path,
            first_omitted_line,
            added: self.added,
            removed: self.removed,
            binary: self.binary,
        })
    }
}

fn format_entry(file: &DiffFileSummary) -> String {
    if file.binary {
        format!("{} (binary) L{}", file.path, file.first_omitted_line)
    } else if file.added == 0 && file.removed == 0 {
        format!("{} L{}", file.path, file.first_omitted_line)
    } else {
        format!(
            "{} +{} -{} L{}",
            file.path, file.added, file.removed, file.first_omitted_line
        )
    }
}

fn collect_omitted_diff_files(full_body: &str, shown_lines: usize) -> Vec<DiffFileSummary> {
    if !full_body.contains("diff --git ") {
        return Vec::new();
    }
    let mut files = Vec::new();
    let mut active: Option<ActiveDiffFile> = None;
    let mut scanned_bytes = 0usize;

    for (idx, line) in full_body.lines().enumerate() {
        if idx >= MAX_SCAN_LINES || scanned_bytes > MAX_SCAN_BYTES {
            break;
        }
        scanned_bytes = scanned_bytes.saturating_add(line.len() + 1);
        let line_no = idx + 1;

        if line.starts_with("## Query ") {
            if let Some(done) = active.take().and_then(ActiveDiffFile::finish) {
                files.push(done);
            }
            continue;
        }

        if let Some((old, new)) = parse_diff_git_header(line) {
            if let Some(done) = active.take().and_then(ActiveDiffFile::finish) {
                files.push(done);
            }
            let path = if new.is_empty() { old } else { new };
            active = Some(ActiveDiffFile::start(path, line_no, shown_lines));
            continue;
        }

        if let Some(cur) = active.as_mut() {
            cur.observe(line, line_no, shown_lines);
        }
    }

    if let Some(done) = active.take().and_then(ActiveDiffFile::finish) {
        files.push(done);
    }
    files
}

/// Build a compact omitted-diff navigation footer pointing at 1-based spill line numbers.
pub(crate) fn format_omitted_diff_nav(
    full_body: &str,
    shown_lines: usize,
    max_bytes: usize,
) -> Option<String> {
    let budget = max_bytes.min(MAX_NAV_BYTES);
    if budget < MIN_NAV_BUDGET {
        return None;
    }
    let files = collect_omitted_diff_files(full_body, shown_lines);
    if files.is_empty() {
        return None;
    }
    let total = files.len();
    let entries: Vec<String> = files.iter().take(MAX_NAV_FILES).map(format_entry).collect();

    for count in (1..=entries.len()).rev() {
        let rest = total.saturating_sub(count);
        let prefix = if total == 1 {
            "\n[omitted diff (1 file): ".to_string()
        } else {
            format!("\n[omitted diff ({total} files): ")
        };
        let suffix = if rest > 0 {
            format!(" (+{rest} more)]")
        } else {
            "]".to_string()
        };
        let candidate = format!("{prefix}{}{suffix}", entries[..count].join("; "));
        if candidate.len() <= budget {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_omitted_files_including_split_hunk_spaces_rename_and_binary() {
        let diff = [
            "## Query 1 [git] diff",
            "diff --git a/src/first.rs b/src/first.rs",
            "index 111..222 100644",
            "--- a/src/first.rs",
            "+++ b/src/first.rs",
            "@@ -1,3 +1,4 @@",
            " line1",
            "+added_shown",
            "+added_omitted",
            "-removed_omitted",
            "diff --git a/dir with space/a.rs b/dir with space/a.rs",
            "@@ -1 +1,2 @@",
            "+second_add",
            "diff --git a/old.rs b/new.rs",
            "similarity index 100%",
            "rename from old.rs",
            "rename to new.rs",
            "diff --git a/icon.png b/icon.png",
            "Binary files a/icon.png and b/icon.png differ",
        ]
        .join("\n");

        // Shown through line 8 (`+added_shown`); line 9 onward is omitted.
        let nav = format_omitted_diff_nav(&diff, 8, 512).expect("diff nav");
        assert!(nav.starts_with("\n[omitted diff (4 files): "), "{nav}");
        assert!(nav.contains("src/first.rs +1 -1 L9"), "{nav}");
        assert!(nav.contains("dir with space/a.rs +1 -0 L11"), "{nav}");
        assert!(nav.contains("new.rs L14"), "{nav}");
        assert!(nav.contains("icon.png (binary) L18"), "{nav}");
    }

    #[test]
    fn returns_none_for_non_diff_output_or_tiny_budget() {
        assert!(format_omitted_diff_nav("plain search output\nline 2", 1, 512).is_none());
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n+x\n";
        assert!(format_omitted_diff_nav(diff, 1, 20).is_none());
    }
}
