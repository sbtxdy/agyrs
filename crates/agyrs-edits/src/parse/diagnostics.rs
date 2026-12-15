//! Strict unknown-key rejection with `did you mean` suggestions for `apply_edits` parsing.

use agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS;
pub(crate) use agyrs_core::args::collect_unknown_key_errors;
use serde_json::{Map, Value};

pub const TOP_LEVEL_KEYS: &[&str] = &[
    "cwd",
    "edits",
    "dry_run",
    "plan_id",
    "preview_format",
    "auto_mark",
    "best_effort",
    "show_diff",
    "format",
    "syntax_check",
    "rollback_on_verify_fail",
    "strict_rev",
    "verify",
    "verify_cwd",
    "verify_shell",
    "verify_record",
    "verify_foreground_wait_ms",
    "verify_timeout_ms",
    "max_verify_chars",
    "session_id",
];

// Host-injected metadata allowed silently on top-level MCP tool calls.
pub(crate) const TOP_LEVEL_EXTRA_ALLOWED: &[&str] = HOST_TOP_LEVEL_EXTRA_KEYS;

pub(crate) const TOP_LEVEL_FOLDED_HINTS: &[(&str, &str)] =
    &[("verifytimeoutsec", "verify_timeout_ms")];

pub const VERIFY_SPEC_KEYS: &[&str] = &["command", "cwd", "timeout_ms"];

pub const AST_EDIT_KEYS: &[&str] = &[
    "language",
    "pattern",
    "replacement",
    "match_id",
    "expected_matches",
];

pub(crate) const VERIFY_SPEC_FOLDED_HINTS: &[(&str, &str)] = &[("timeoutsec", "timeout_ms")];

macro_rules! with_hunk_keys {
    ($($key:literal),* $(,)?) => {
        &[
            $($key,)*
            "target",
            "replacement",
            "end_target",
            "symbol",
            "insert",
            "start_line",
            "end_line",
            "replace_all",
            "ignore_indentation",
            "regex",
            "regex_flags",
        ]
    };
}

pub const HUNK_KEYS: &[&str] = with_hunk_keys!("config_path");
pub const EDIT_ENTRY_KEYS: &[&str] = with_hunk_keys!(
    "path",
    "expected_rev",
    "ast",
    "patch",
    "hunks",
    "create",
    "overwrite",
    "allow_truncation",
    "delete",
    "rename_to",
    "replace_symbol",
    "insert_symbol",
    "delete_symbol",
    "symbol_edits",
    "config_path",
);

macro_rules! with_hunk_aliases {
    ($($hint:expr),* $(,)?) => {
        &[
            $($hint,)*
            ("oldstr", "target"),
            ("oldtext", "target"),
            ("oldstring", "target"),
            ("newstr", "replacement"),
            ("newtext", "replacement"),
            ("newstring", "replacement"),
        ]
    };
}

const HUNK_ALIAS_FOLDED_HINTS: &[(&str, &str)] = with_hunk_aliases!();
const ENTRY_ALIAS_FOLDED_HINTS: &[(&str, &str)] = with_hunk_aliases!(
    ("filepath", "path"),
    ("rev", "expected_rev"),
    ("revision", "expected_rev"),
);

pub(crate) fn is_flat_hunk_key(key: &str) -> bool {
    key != "config_path" && HUNK_KEYS.contains(&key)
}

pub(crate) fn collect_unknown_edit_entry_key_errors(obj: &Map<String, Value>) -> Vec<String> {
    collect_unknown_key_errors(obj, EDIT_ENTRY_KEYS, &[], ENTRY_ALIAS_FOLDED_HINTS, "")
}

pub(crate) fn collect_unknown_hunk_key_errors(obj: &Map<String, Value>) -> Vec<String> {
    collect_unknown_key_errors(obj, HUNK_KEYS, &[], HUNK_ALIAS_FOLDED_HINTS, "")
}
