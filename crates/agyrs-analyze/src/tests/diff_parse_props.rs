//! Property-based tests for Git path unquoting and unified diff header/hunk parsing.

use crate::diff_impact::diff_parse::{parse_diff_git_header, parse_unified_diff, unquote_git_path};
use proptest::prelude::*;

fn arb_path_fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("a/".to_string()),
        Just("b/".to_string()),
        Just(" b/".to_string()),
        Just(" ".to_string()),
        Just("\"".to_string()),
        Just("\\".to_string()),
        Just("\\\"".to_string()),
        Just("\\\\".to_string()),
        Just("\\t".to_string()),
        Just("\\n".to_string()),
        Just("\\040".to_string()),
        Just("\\303\\251".to_string()),
        Just("\\377".to_string()),
        Just("\\7".to_string()),
        Just("\\999".to_string()),
        Just("src".to_string()),
        Just("dir".to_string()),
        Just("file.rs".to_string()),
        Just("中文".to_string()),
        any::<String>(),
    ]
}

fn arb_adversarial_path_str() -> impl Strategy<Value = String> {
    proptest::collection::vec(arb_path_fragment(), 0..10).prop_map(|parts| parts.concat())
}

fn arb_clean_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("src".to_string()),
        Just("my folder".to_string()),
        Just("sub b/nested".to_string()),
        Just("file name.rs".to_string()),
        Just("module.ts".to_string()),
        Just("中文路径".to_string()),
    ]
}

fn arb_hunk_line() -> impl Strategy<Value = String> {
    (
        prop_oneof![
            Just(0usize),
            Just(1usize),
            1usize..10_000usize,
            Just(usize::MAX),
            Just(usize::MAX - 1),
        ],
        prop_oneof![
            Just(None),
            Just(Some(0usize)),
            Just(Some(1usize)),
            (1usize..10_000usize).prop_map(Some),
            Just(Some(usize::MAX)),
        ],
        prop_oneof![
            Just(0usize),
            Just(1usize),
            1usize..10_000usize,
            Just(usize::MAX),
        ],
        prop_oneof![
            Just(None),
            Just(Some(0usize)),
            Just(Some(1usize)),
            (1usize..10_000usize).prop_map(Some),
            Just(Some(usize::MAX)),
        ],
        any::<bool>(),
    )
        .prop_map(|(old_s, old_c, new_s, new_c, trailing)| {
            let old_tok = match old_c {
                Some(c) => format!("{old_s},{c}"),
                None => old_s.to_string(),
            };
            let new_tok = match new_c {
                Some(c) => format!("{new_s},{c}"),
                None => new_s.to_string(),
            };
            if trailing {
                format!("@@ -{old_tok} +{new_tok} @@ fn ctx()")
            } else {
                format!("@@ -{old_tok} +{new_tok} @@")
            }
        })
}

fn arb_diff_line() -> impl Strategy<Value = String> {
    prop_oneof![
        (arb_adversarial_path_str(), arb_adversarial_path_str())
            .prop_map(|(a, b)| format!("diff --git {a} {b}")),
        arb_adversarial_path_str().prop_map(|p| format!("--- {p}")),
        arb_adversarial_path_str().prop_map(|p| format!("+++ {p}")),
        arb_adversarial_path_str().prop_map(|p| format!("rename from {p}")),
        arb_adversarial_path_str().prop_map(|p| format!("rename to {p}")),
        Just("new file mode 100644".to_string()),
        Just("deleted file mode 100644".to_string()),
        arb_hunk_line(),
        Just("@@ malformed header @@".to_string()),
        Just("+added line".to_string()),
        Just("-removed line".to_string()),
        Just(" context".to_string()),
        any::<String>(),
    ]
}

fn git_c_escape_inner(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            0x00..=0x1f | 0x7f..=0xff => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\{:03o}", b);
            }
            _ => out.push(b as char),
        }
    }
    out
}

fn git_c_quote_path(s: &str) -> String {
    format!("\"{}\"", git_c_escape_inner(s))
}

proptest! {
    #[test]
    fn prop_unquote_git_path_never_panics_on_quotes_escapes_or_b_markers(
        raw in arb_adversarial_path_str(),
        clean_utf8 in "[a-zA-Z0-9_ /\\\\\"\\t\\n中文🚀.-]{0,40}",
        clean_no_edge_quotes in "[a-zA-Z0-9_ /\\\\\\t\\n中文🚀.-]{1,32}",
    ) {
        let unquoted_raw = unquote_git_path(&raw);
        let quoted = format!("\"{raw}\"");
        let unquoted_q = unquote_git_path(&quoted);
        let padded = format!("  \"{raw}\"  ");
        prop_assert_eq!(unquote_git_path(&padded), unquoted_q);

        // Plain path without outer quotes or leading/trailing whitespace stays verbatim.
        let trimmed_raw = raw.trim();
        if !(trimmed_raw.starts_with('"') && trimmed_raw.ends_with('"') && trimmed_raw.len() >= 2) {
            prop_assert_eq!(unquoted_raw, trimmed_raw);
        }

        // Exact C-quoted round-trip for arbitrary UTF-8, escapes, and non-ASCII octals.
        let c_quoted = git_c_quote_path(&clean_utf8);
        prop_assert_eq!(unquote_git_path(&c_quoted), clean_utf8);

        let c_quoted_no_edge = git_c_quote_path(&clean_no_edge_quotes);
        let roundtrip_no_edge = unquote_git_path(&c_quoted_no_edge);
        prop_assert_eq!(&roundtrip_no_edge, &clean_no_edge_quotes);
        prop_assert!(!roundtrip_no_edge.starts_with('"') && !roundtrip_no_edge.ends_with('"'));

        // Malformed / non-UTF-8 escapes never panic and strip outer quotes cleanly.
        prop_assert_eq!(unquote_git_path("\"\\7\\999\\377\""), "\\7\\999\u{FFFD}");
    }

    #[test]
    fn prop_unquote_git_path_preserves_unquoted_clean_strings_and_spaces(
        segs in proptest::collection::vec(arb_clean_segment(), 1..5)
    ) {
        let joined = segs.join("/");
        prop_assert_eq!(unquote_git_path(&joined), joined.clone());
        let quoted = format!("\"{joined}\"");
        prop_assert_eq!(unquote_git_path(&quoted), joined);
    }

    #[test]
    fn prop_parse_diff_git_header_never_panics_and_handles_spaces_with_b_slash(
        left in arb_adversarial_path_str(),
        right in arb_adversarial_path_str(),
        segs in proptest::collection::vec(arb_clean_segment(), 1..5),
        other_segs in proptest::collection::vec(
            prop_oneof![
                Just("pkg".to_string()),
                Just("my dir".to_string()),
                Just("old file.rs".to_string()),
            ],
            1..4
        ),
    ) {
        let _ = parse_diff_git_header(&format!("diff --git {left} {right}"));
        let _ = parse_diff_git_header(&format!("diff --git \"a/{left}\" \"b/{right}\""));
        if !left.starts_with("diff --git ") {
            prop_assert_eq!(parse_diff_git_header(&left), None);
        }

        let same_path = segs.join("/");
        let same_header = format!("diff --git a/{same_path} b/{same_path}");
        prop_assert_eq!(
            parse_diff_git_header(&same_header),
            Some((same_path.clone(), same_path.clone()))
        );

        let plain_old = other_segs.join("/");
        let diff_unquoted = format!("diff --git a/{plain_old} b/{same_path}");
        prop_assert_eq!(
            parse_diff_git_header(&diff_unquoted),
            Some((plain_old.clone(), same_path.clone()))
        );

        // Quoted both sides with spaces, `" b/"`, quotes, backslashes, and Unicode.
        let q_left = format!("{same_path}/\"quote\"\\seg");
        let q_right = format!("{plain_old}/\" b/\"/中文.rs");
        let quoted_both = format!(
            "diff --git \"a/{}\" \"b/{}\"",
            git_c_escape_inner(&q_left),
            git_c_escape_inner(&q_right)
        );
        prop_assert_eq!(
            parse_diff_git_header(&quoted_both),
            Some((q_left, q_right.clone()))
        );

        // Mixed quoting: plain old + quoted new containing spaces & `" b/"`.
        let mixed_hdr = format!(
            "diff --git a/{plain_old} \"b/{}\"",
            git_c_escape_inner(&q_right)
        );
        prop_assert_eq!(
            parse_diff_git_header(&mixed_hdr),
            Some((plain_old, q_right))
        );
    }

    #[test]
    fn prop_parse_unified_diff_never_panics_and_all_hunk_ranges_are_valid(
        lines in proptest::collection::vec(arb_diff_line(), 0..32),
        use_crlf in any::<bool>(),
        raw_blob in arb_adversarial_path_str(),
    ) {
        let sep = if use_crlf { "\r\n" } else { "\n" };
        let synthetic = lines.join(sep);
        for text in [synthetic.as_str(), raw_blob.as_str()] {
            let parsed = parse_unified_diff(text);
            for file in &parsed {
                for r in file.old_ranges.iter().chain(file.new_ranges.iter()) {
                    prop_assert!(
                        r.start >= 1 && r.end >= r.start,
                        "invalid range {r:?} in parsed file {file:?}"
                    );
                }
            }
        }
    }
}
