//! Recognize Git Bash drive paths in Windows file lookup diagnostics.

use super::ansi::strip_ansi;
use regex::Regex;
use std::sync::LazyLock;

static TAP_SKIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:ok[ \t]+\d+\b|# Subtest:)[^\r\n]*").expect("valid TAP skip regex")
});

/// Keep noncontiguous fragments on separate lines and ignore successful TAP cases.
pub(crate) fn failure_detail(head: &str, tail: Option<&str>) -> String {
    let mut detail = strip_ansi(head);
    if let Some(tail) = tail.filter(|s| !s.is_empty()) {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(&strip_ansi(tail));
    }
    TAP_SKIP_RE.replace_all(&detail, "").into_owned()
}

static DRIVE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s"'=(\[‘“])/([a-zA-Z])/"#).expect("Git Bash drive prefix")
});
static LOOKUP_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:ENOENT|ENOTDIR|No such file or directory|not a directory|",
        r"(?:os error|winerror|errno) [23]|cannot find (?:the )?(?:specified )?(?:path|file)|",
        r"(?:path|file) not found|does not exist|could not find (?:file|a part of the path))\b|",
        r"找不到(?:指定的)?(?:路径|文件)|(?:路径|文件)不存在|没有那个文件或目录",
    ))
    .expect("file lookup diagnostic")
});

/// Called only for failed Bash commands. Keep paths from command output out of the hint.
pub(crate) fn git_bash_path_hint(detail: &str) -> Option<String> {
    detail.lines().find_map(|line| {
        let path = DRIVE_PATH.captures(line)?;
        if !LOOKUP_ERROR.is_match(line) {
            return None;
        }
        let drive = path[1].to_ascii_uppercase();
        Some(format!(
            "For Windows programs in Git Bash, pass {drive}:/... or convert the path with cygpath -m."
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_path_hint_requires_a_drive_and_lookup_error_on_the_same_line() {
        for line in [
            "rg: /d/work/private: 系统找不到指定的路径。 (os error 3)",
            "FileNotFoundError: [Errno 2] No such file or directory: '/D/work/private'",
            "ENOENT: no such file or directory, open '/d/private'",
            "The system cannot find the file specified: /d/private",
        ] {
            let hint = git_bash_path_hint(line).unwrap();
            assert!(hint.contains("D:/...") && hint.contains("cygpath -m"));
            assert!(!hint.contains("private"));
        }
        for detail in [
            "found /d/work",
            "ENOENT: D:/d/work",
            "ENOENT: https://example.org/d/work",
            "ENOENT: /usr/d/work",
            "ENOENT: //d/share",
            "ENOENT: /dev/null",
            "read /d/work\nmissing.txt: No such file or directory",
            "Permission denied: /d/work",
        ] {
            assert_eq!(git_bash_path_hint(detail), None, "{detail}");
        }
    }
}
