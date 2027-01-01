//! Regression tests for regex `\1`..`\9` backreferences (Bug #7) and edit failure
//! diagnostics/disambiguation: EOF trailing newline (12a), start_line-only disambiguation (12b),
//! and original-content multi-hunk notes (12c).

use super::{TestDir, default_cfg};
use crate::run_apply_edits;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn regex_backslash_backreferences_expand_safely_and_preserve_paths() {
    let dir = TestDir::new("regex-backslash-backref");
    let file = dir.path().join("sample.js");
    fs::write(
        &file,
        "var count = 5;\nvar limit = 9;\ndir=docs\nwrap(item)\nno_group_target\n",
    )
    .expect("seed sample.js");

    // 1. \1..\9 expand capture groups; \\1 emits literal \1; \\\1 emits \ + group 1;
    //    Windows paths and non-digit escapes are preserved untouched; no-group regex preserves \1.
    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "sample.js",
                "hunks": [
                    {
                        "target": r"var (\w+) = (\d+);",
                        "replacement": r"let \1 = \2 * 2;",
                        "regex": true,
                        "start_line": 1,
                        "end_line": 1
                    },
                    {
                        "target": r"var (\w+) = (\d+);",
                        "replacement": r"let \\1 = \1 + \2 + \\3;",
                        "regex": true,
                        "start_line": 2,
                        "end_line": 2
                    },
                    {
                        "target": r"dir=(\w+)",
                        "replacement": r"C:\Users\name\foo\bar\\\1|C:\\keep\\path",
                        "regex": true
                    },
                    {
                        "target": r"wrap\((pre_)?(\w+)\)",
                        "replacement": r"[\1|\2]",
                        "regex": true
                    },
                    {
                        "target": r"no_group_target",
                        "replacement": r"C:\1\foo\\2\n",
                        "regex": true
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "regex backref err: {}", out.text);
    assert_eq!(
        fs::read_to_string(&file).expect("read updated"),
        "let count = 5 * 2;\nlet \\1 = limit + 9 + \\\\3;\nC:\\Users\\name\\foo\\bar\\docs|C:\\\\keep\\\\path\n[|item]\nC:\\1\\foo\\\\2\\n\n"
    );

    // 2. Out-of-range backreference (\3 with only 2 groups) fails cleanly without modifying disk.
    let before_err = fs::read_to_string(&file).expect("read before err");
    let oob = run_apply_edits(
        json!({
            "edits": [{
                "path": "sample.js",
                "hunks": [{
                    "target": r"let (\w+) = (\d+)",
                    "replacement": r"const \1 = \3",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(oob.is_error, "out-of-range backref must fail");
    assert!(
        oob.text.contains("out-of-range backreference '\\3'")
            && oob.text.contains("2 capture group(s)")
            && oob.text.contains("$1..$2")
            && oob.text.contains("all backslashes are literal")
            && !oob.text.contains("escape as"),
        "unexpected out-of-range backref error: {}",
        oob.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), before_err);
}

#[tokio::test]
async fn mismatch_window_moves_only_for_a_hidden_difference_or_eof() {
    let dir = TestDir::new("diagnostic-window");
    let file = dir.path().join("block.txt");
    let rows: Vec<_> = (1..=240)
        .map(|n| format!("let k{n:03} = calc({n:03});"))
        .collect();
    let source = rows.join("\n");
    fs::write(&file, &source).unwrap();
    let block = rows[196..230].join("\n");
    for (target, line, snippet) in [
        (
            block.replace("calc(220)", "calc(999)"),
            220,
            "    220: let k220 = calc(220);",
        ),
        (
            block.replace("calc(206)", "calc(999)"),
            206,
            "(lines 195-207)",
        ),
        (
            format!("{}\n", rows[207..].join("\n")),
            240,
            "    240: let k240 = calc(240); <no trailing newline at EOF>",
        ),
    ] {
        let out = run_apply_edits(
            json!({"edits":[{"path":"block.txt","target":target,"replacement":"wrong"}]}),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("[effects: none]"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains(&format!("Diff L{line}:")) && out.text.contains(snippet),
            "{}",
            out.text
        );
        assert!(out.text.lines().filter(|l| l.starts_with("    ")).count() <= 13);
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
    }
}

#[tokio::test]
async fn mismatch_window_stays_inside_the_range_with_two_context_lines() {
    let dir = TestDir::new("bounded-diagnostic");
    let file = dir.path().join("range.txt");
    let rows: Vec<_> = (1..=240)
        .map(|n| format!("let k{n:03} = calc({n:03});"))
        .collect();
    let source = rows.join("\n");
    let block = rows[129..160].join("\n");
    fs::write(&file, &source).unwrap();
    for (start, end, target) in [
        (100, 160, block.replace("calc(160)", "calc(999)")),
        (1, 5, block.replace("let k160", "   let k160")),
    ] {
        let out = run_apply_edits(
            json!({"edits":[{"path":"range.txt","start_line":start,"end_line":end,
                "target":target,"replacement":"wrong"}]}),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("Diff L160:"),
            "{}",
            out.text
        );
        assert!(
            out.text.contains("    160: let k160") && !out.text.contains("    163:"),
            "{}",
            out.text
        );
        if start == 1 {
            let (leading, rest) = out.text.split_once("    137:").expect(&out.text);
            assert!(
                leading.contains("9 earlier lines") && !rest.contains("omitted"),
                "{}",
                out.text
            );
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
    }
}

#[tokio::test]
async fn mismatch_window_keeps_a_late_unicode_character_and_respects_line_budget() {
    let dir = TestDir::new("diagnostic-long-line");
    let file = dir.path().join("wide.txt");
    for (width, range, stale) in [(198, false, false), (198, true, false), (298, false, true)] {
        let line = format!("\t{}新{}", "中".repeat(width), "x".repeat(181));
        let source = format!("first\n{line}\nend\n");
        fs::write(&file, &source).unwrap();
        let mut edit =
            json!({"path":"wide.txt","target":line.replace('新',"旧"),"replacement":"wrong"});
        if range {
            edit["start_line"] = json!(2);
            edit["end_line"] = json!(2);
        }
        if stale {
            edit["expected_rev"] = json!("000000000000");
        }
        let out = run_apply_edits(json!({"edits":[edit]}), dir.path(), default_cfg()).await;
        assert!(
            out.is_error && out.text.contains("Diff L2:") && out.text.contains("{-旧-}{+新+}"),
            "{}",
            out.text
        );
        let header = if stale { "  2 | " } else { "    2: " };
        let shown = out
            .text
            .lines()
            .find_map(|l| l.strip_prefix(header))
            .unwrap();
        assert!(
            shown.starts_with("...") && shown.contains('新'),
            "{}",
            out.text
        );
        assert!(shown.chars().count() <= if stale { 240 } else { 160 });
        assert_eq!(fs::read_to_string(&file).unwrap(), source);
    }
}

#[tokio::test]
async fn eof_missing_trailing_newline_reports_clear_diff_and_hint() {
    let dir = TestDir::new("eof-trailing-nl");
    let no_nl_file = dir.path().join("no_nl.txt");
    let orig_no_nl = "a = 1\nb = 2";
    fs::write(&no_nl_file, orig_no_nl).expect("seed no_nl.txt");

    // 1. Unranged target with trailing `\n` on EOF without `\n` explains the mismatch clearly.
    let miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "no_nl.txt",
                "hunks": [{ "target": "b = 2\n", "replacement": "b = 3\n" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(miss.is_error);
    assert!(
        miss.text.contains("Diff L2: trailing newline mismatch")
            && miss.text.contains("<no trailing newline at EOF>")
            && miss.text.contains(
                "Hint: target has a trailing newline ('\\n') but the file ends without a trailing newline at EOF; omit the trailing '\\n' in target."
            ),
        "expected clear EOF newline diagnostic, got: {}",
        miss.text
    );
    assert_eq!(
        fs::read_to_string(&no_nl_file).expect("unchanged"),
        orig_no_nl
    );

    // 2. Bounded range path (`Nearby lines`) also surfaces the EOF trailing newline diff & hint.
    let ranged_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "no_nl.txt",
                "hunks": [{
                    "target": "b = 2\n",
                    "replacement": "b = 3\n",
                    "start_line": 1,
                    "end_line": 2
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(ranged_miss.is_error);
    assert!(
        ranged_miss
            .text
            .contains("Diff L2: trailing newline mismatch")
            && ranged_miss
                .text
                .contains("Hint: target has a trailing newline ('\\n')"),
        "expected ranged EOF newline diagnostic, got: {}",
        ranged_miss.text
    );

    // 3. Following the hint (omitting trailing `\n`) succeeds and preserves EOF style.
    let fixed = run_apply_edits(
        json!({
            "edits": [{
                "path": "no_nl.txt",
                "hunks": [{ "target": "b = 2", "replacement": "b = 3" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!fixed.is_error, "fixed edit failed: {}", fixed.text);
    assert_eq!(
        fs::read_to_string(&no_nl_file).expect("read"),
        "a = 1\nb = 3"
    );

    // 4. Extra trailing blank newline at EOF (`\n\n` vs `\n`) emits non-empty Diff + Hint.
    let with_nl_file = dir.path().join("with_nl.txt");
    fs::write(&with_nl_file, "a = 1\nb = 2\n").expect("seed with_nl.txt");
    let extra_nl = run_apply_edits(
        json!({
            "edits": [{
                "path": "with_nl.txt",
                "hunks": [{ "target": "b = 2\n\n", "replacement": "b = 3\n" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(extra_nl.is_error);
    assert!(
        extra_nl.text.contains("extra trailing newline")
            && extra_nl.text.contains("Diff L3: {-\\n-}"),
        "expected extra trailing newline diagnostic, got: {}",
        extra_nl.text
    );
}

#[tokio::test]
async fn start_line_only_disambiguates_multiple_matches_without_weakening_bounded_ranges() {
    let dir = TestDir::new("start-line-disambig");
    let file = dir.path().join("dup.py");
    let orig = "def f():\n    x = 1\n    y = 2\ndef g():\n    x = 1\n    return x\n";
    fs::write(&file, orig).expect("seed dup.py");

    // 1. Without start_line, multiple matches still fail.
    let no_line = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{ "target": "    x = 1", "replacement": "    x = 9" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(no_line.is_error);
    assert!(no_line.text.contains("matched 2 times (lines: 2, 5)"));

    // 2. Bounded start_line + end_line covering both matches STILL fails.
    let bounded = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{
                    "target": "    x = 1",
                    "replacement": "    x = 9",
                    "start_line": 1,
                    "end_line": 6
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(bounded.is_error);
    assert!(bounded.text.contains("matched 2 times (lines: 2, 5)"));

    // 3. start_line-only exactly on line 2 disambiguates and edits only line 2.
    let exact_line = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{
                    "target": "    x = 1",
                    "replacement": "    x = 20",
                    "start_line": 2
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !exact_line.is_error,
        "start_line=2 err: {}",
        exact_line.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read after exact"),
        "def f():\n    x = 20\n    y = 2\ndef g():\n    x = 1\n    return x\n"
    );

    // 4. start_line-only before first match picks the first match >= start_line (line 2).
    fs::write(&file, orig).expect("reset dup.py");
    let first_after = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{
                    "target": "    x = 1",
                    "replacement": "    x = 30",
                    "start_line": 1
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !first_after.is_error,
        "start_line=1 err: {}",
        first_after.text
    );
    assert!(
        first_after.text.contains("first match from L1 at L2"),
        "expected note in summary: {}",
        first_after.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read after first_after"),
        "def f():\n    x = 30\n    y = 2\ndef g():\n    x = 1\n    return x\n"
    );

    // 5. Intra-line ambiguity on the chosen start_line still fails cleanly.
    let intra_file = dir.path().join("intra.txt");
    fs::write(&intra_file, "header\nx = 1; x = 1;\nx = 1;\n").expect("seed intra");
    let intra_err = run_apply_edits(
        json!({
            "edits": [{
                "path": "intra.txt",
                "hunks": [{
                    "target": "x = 1",
                    "replacement": "x = 2",
                    "start_line": 2
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        intra_err.is_error,
        "two matches on the same start_line must remain ambiguous: {}",
        intra_err.text
    );

    // 6. regex and ignore_indentation also disambiguate multiple matches with start_line-only.
    fs::write(&file, orig).expect("reset dup.py for regex");
    let re_disambig = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{
                    "target": r"x = (\d+)",
                    "replacement": r"x = ${1}0",
                    "regex": true,
                    "start_line": 2
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !re_disambig.is_error,
        "regex start_line err: {}",
        re_disambig.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read after regex disambig"),
        "def f():\n    x = 10\n    y = 2\ndef g():\n    x = 1\n    return x\n"
    );

    fs::write(&file, orig).expect("reset dup.py for ignore_indentation");
    let indent_disambig = run_apply_edits(
        json!({
            "edits": [{
                "path": "dup.py",
                "hunks": [{
                    "target": "x = 1",
                    "replacement": "x = 55",
                    "ignore_indentation": true,
                    "start_line": 2
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !indent_disambig.is_error,
        "ignore_indentation start_line err: {}",
        indent_disambig.text
    );
    assert_eq!(
        fs::read_to_string(&file).expect("read final dup.py"),
        "def f():\n    x = 55\n    y = 2\ndef g():\n    x = 1\n    return x\n"
    );
}

#[tokio::test]
async fn multi_hunk_diagnostics_explain_original_content_matching_and_merge_advice() {
    let dir = TestDir::new("multi-hunk-orig-note");
    let file = dir.path().join("chain.rs");
    let orig =
        "fn main() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let outside = 99;\n}\n";
    fs::write(&file, orig).expect("seed chain.rs");

    // 1. Hunk #2 targets text introduced by Hunk #1's replacement -> explains non-sequential matching.
    let chained = run_apply_edits(
        json!({
            "edits": [{
                "path": "chain.rs",
                "hunks": [
                    { "target": "let a = 1;", "replacement": "let a = 10;" },
                    { "target": "let a = 10;", "replacement": "let a = 20;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(chained.is_error);
    assert!(
        chained.text.contains(
            "Note: all hunks match against the original file content (not sequentially); merge dependent edits into a single hunk."
        ),
        "expected non-sequential hunk note, got: {}",
        chained.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    // 2. Cross-boundary match spanning Hunk #1 replacement and adjacent original line also triggers note.
    let cross_boundary = run_apply_edits(
        json!({
            "edits": [{
                "path": "chain.rs",
                "hunks": [
                    { "target": "let a = 1;", "replacement": "let a = 10;" },
                    { "target": "    let a = 10;\n    let b = 2;", "replacement": "    let ab = 12;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(cross_boundary.is_error);
    assert!(
        cross_boundary.text.contains(
            "Note: all hunks match against the original file content (not sequentially); merge dependent edits into a single hunk."
        ),
        "expected cross-boundary note, got: {}",
        cross_boundary.text
    );

    // 3. Regex Hunk #2 matching Hunk #1 replacement also triggers note.
    let regex_chain = run_apply_edits(
        json!({
            "edits": [{
                "path": "chain.rs",
                "hunks": [
                    { "target": "let a = 1;", "replacement": "let alpha_new = 10;" },
                    { "target": r"let (alpha_new) = \d+;", "replacement": r"let \1 = 20;", "regex": true }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(regex_chain.is_error);
    assert!(
        regex_chain.text.contains(
            "Note: all hunks match against the original file content (not sequentially); merge dependent edits into a single hunk."
        ),
        "expected regex chain note, got: {}",
        regex_chain.text
    );

    // 4. Unrelated missing target and outside-range original text must NOT falsely trigger the note.
    let unrelated = run_apply_edits(
        json!({
            "edits": [{
                "path": "chain.rs",
                "hunks": [
                    { "target": "let a = 1;", "replacement": "let a = 10;" },
                    { "target": "does_not_exist_anywhere", "replacement": "x" },
                    { "target": "let outside = 99;", "replacement": "let outside = 100;", "start_line": 1, "end_line": 3 }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(unrelated.is_error);
    assert!(
        !unrelated.text.contains("not sequentially"),
        "unrelated miss/outside-range must not emit sequential-hunk note: {}",
        unrelated.text
    );

    // 5. Overlapping hunks include original-content + merge single hunk advice.
    let overlap = run_apply_edits(
        json!({
            "edits": [{
                "path": "chain.rs",
                "hunks": [
                    { "target": "    let a = 1;\n    let b = 2;", "replacement": "    let x = 1;" },
                    { "target": "    let b = 2;", "replacement": "    let y = 2;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(overlap.is_error);
    assert!(
        overlap.text.contains("overlap")
            && overlap.text.contains(
                "Note: all hunks match against the original file content; merge overlapping edits into a single hunk."
            ),
        "expected overlap merge note, got: {}",
        overlap.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);
}

#[tokio::test]
async fn tab_vs_space_and_indentation_mismatch_emits_actionable_diagnostic() {
    let dir = TestDir::new("ws-mismatch-diag");
    let tabs_file = dir.path().join("tabs.go");
    fs::write(
        &tabs_file,
        "func run() {\n\tif ok {\n\t\tdoWork()\n\t}\n}\n",
    )
    .expect("seed tabs.go");

    // 1. Target uses spaces while file uses tabs.
    let space_vs_tab = run_apply_edits(
        json!({
            "edits": [{
                "path": "tabs.go",
                "hunks": [{
                    "target": "    if ok {\n        doWork()\n    }",
                    "replacement": "    if ok {\n        doBetter()\n    }"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(space_vs_tab.is_error);
    assert!(
        space_vs_tab
            .text
            .contains("Whitespace mismatch at L2-L4: target uses spaces while file uses tabs.")
            && space_vs_tab.text.contains("ignore_indentation: true"),
        "expected tab-vs-space diagnostic, got: {}",
        space_vs_tab.text
    );

    // 2. Target uses tabs while file uses spaces.
    let spaces_file = dir.path().join("spaces.rs");
    fs::write(
        &spaces_file,
        "fn run() {\n    if ok {\n        do_work();\n    }\n}\n",
    )
    .expect("seed spaces.rs");
    let tab_vs_space = run_apply_edits(
        json!({
            "edits": [{
                "path": "spaces.rs",
                "hunks": [{
                    "target": "\tif ok {\n\t\tdo_work();\n\t}",
                    "replacement": "\tif ok {\n\t\tdo_new();\n\t}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(tab_vs_space.is_error);
    assert!(
        tab_vs_space
            .text
            .contains("Whitespace mismatch at L2-L4: target uses tabs while file uses spaces.")
            && tab_vs_space.text.contains("ignore_indentation: true"),
        "expected tabs-vs-spaces diagnostic, got: {}",
        tab_vs_space.text
    );

    // 3. Space width mismatch (2 spaces vs 4 spaces).
    let width_mismatch = run_apply_edits(
        json!({
            "edits": [{
                "path": "spaces.rs",
                "hunks": [{
                    "target": "  if ok {\n    do_work();\n  }",
                    "replacement": "  if ok {\n    do_new();\n  }"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(width_mismatch.is_error);
    assert!(
        width_mismatch
            .text
            .contains("Whitespace mismatch at L2-L4:")
            && width_mismatch
                .text
                .contains("indentation differs (target: 2 spaces, file: 4 spaces)")
            && width_mismatch.text.contains("ignore_indentation: true"),
        "expected indentation-width diagnostic, got: {}",
        width_mismatch.text
    );
}

#[tokio::test]
async fn self_overlapping_targets_rejected_consistently_with_start_line_and_trailing_ws() {
    let dir = TestDir::new("self-overlap-consistency");

    // 1. Primary path: multiple lines with "aaa", `start_line: 1` (no `end_line`) must still reject "aa" on L1 as ambiguous.
    let primary = dir.path().join("primary.txt");
    fs::write(&primary, "aaa\naaa\n").expect("seed primary.txt");
    let primary_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "primary.txt",
                "hunks": [{ "target": "aa", "replacement": "XX", "start_line": 1 }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        primary_out.is_error && primary_out.text.contains("matched"),
        "self-overlapping target on start_line must be rejected: {}",
        primary_out.text
    );
    assert_eq!(
        fs::read_to_string(&primary).expect("unchanged"),
        "aaa\naaa\n"
    );

    // 2. Trailing-whitespace fallback path: `start_line: 1` (no `end_line`) must reject self-overlapping target on L1.
    let tw = dir.path().join("trailing.txt");
    fs::write(&tw, "aaa\naaa\n").expect("seed trailing.txt");
    let tw_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "trailing.txt",
                "hunks": [{ "target": "aa ", "replacement": "XX", "start_line": 1 }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        tw_out.is_error,
        "trailing-ws fallback must reject self-overlapping target on start_line: {}",
        tw_out.text
    );
    assert_eq!(fs::read_to_string(&tw).expect("unchanged tw"), "aaa\naaa\n");

    // 3. Multiline self-overlapping target under trailing-ws fallback must also be rejected when ambiguous.
    let tw_multi = dir.path().join("trailing_multi.txt");
    fs::write(&tw_multi, "foo  \nfoo  \nfoo  \n").expect("seed trailing_multi.txt");
    let tw_multi_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "trailing_multi.txt",
                "hunks": [{ "target": "foo\nfoo", "replacement": "bar\nbar" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        tw_multi_out.is_error,
        "multiline self-overlapping target under trailing-ws must be rejected: {}",
        tw_multi_out.text
    );
    assert_eq!(
        fs::read_to_string(&tw_multi).expect("unchanged tw_multi"),
        "foo  \nfoo  \nfoo  \n"
    );
}

#[tokio::test]
async fn out_of_range_whitespace_mismatch_shows_nearby_lines_around_actual_hit() {
    let dir = TestDir::new("ws-outside-range-nearby");
    let file = dir.path().join("code.rs");
    let mut lines = Vec::new();
    for i in 1..=30 {
        if i == 25 {
            lines.push("\tperform_action();".to_string());
        } else {
            lines.push(format!("let filler_{i} = {i};"));
        }
    }
    fs::write(&file, format!("{}\n", lines.join("\n"))).expect("seed code.rs");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "code.rs",
                "hunks": [{
                    "target": "    perform_action();",
                    "replacement": "    finish_action();",
                    "start_line": 1,
                    "end_line": 5
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(out.is_error);
    assert!(
        out.text
            .contains("Whitespace mismatch outside range at L25")
            && out.text.contains("Nearby lines (23-27)")
            && out.text.contains("→perform_action();")
            && !out.text.contains("let filler_1 = 1;"),
        "expected Nearby lines centered on actual L25 hit, not caller's wrong L1-L5 range:\n{}",
        out.text
    );
}

#[tokio::test]
async fn multiline_trailing_ws_fallback_skips_identifier_suffixes() {
    let dir = TestDir::new("tw-multiline-boundary");
    let file = dir.path().join("sample.txt");
    let apply = |target: &str, replace_all: bool| {
        run_apply_edits(
            json!({"edits": [{
                "path": "sample.txt", "target": target, "replacement": "new",
                "replace_all": replace_all
            }]}),
            dir.path(),
            default_cfg(),
        )
    };

    for (source, target) in [
        ("tw_spans\n    .into_iter()\n", "spans\t\n    .into_iter()"),
        ("变量名\nnext\n", "名\nnext "),
    ] {
        fs::write(&file, source).unwrap();
        let out = apply(target, false).await;
        assert!(
            out.is_error && out.text.contains("target text not found"),
            "{}",
            out.text
        );
        assert_eq!(fs::read(&file).unwrap(), source.as_bytes());
    }

    for replace_all in [false, true] {
        fs::write(&file, "header\nr  \n\t\n    neighbor\n").unwrap();
        let out = apply("r\t\n\t", replace_all).await;
        assert!(
            !out.is_error && out.text.contains("trailing-ws normalized"),
            "{}",
            out.text
        );
        assert_eq!(fs::read(&file).unwrap(), b"header\nnew\n    neighbor\n");
    }
}

#[tokio::test]
async fn trailing_ws_fallback_rejects_mid_line_identifier_prefix_match() {
    let dir = TestDir::new("tw-word-boundary");

    // 1. Mid-line identifier prefix (`timeout_ms`) must NEVER match `target: "out "`.
    let mid_file = dir.path().join("mid.rs");
    fs::write(&mid_file, "let timeout_ms = 5000;\n").expect("seed mid.rs");
    let mid_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "mid.rs",
                "hunks": [{ "target": "out ", "replacement": "err " }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        mid_out.is_error,
        "mid-line identifier hit must be rejected: {}",
        mid_out.text
    );
    assert_eq!(
        fs::read_to_string(&mid_file).expect("unchanged mid"),
        "let timeout_ms = 5000;\n"
    );

    // 2. Identifier suffix (`foo_out\n`) must ALSO be rejected for word-initial `target: "out "`.
    let suffix_file = dir.path().join("suffix.rs");
    fs::write(&suffix_file, "let foo_out\n").expect("seed suffix.rs");
    let suffix_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "suffix.rs",
                "hunks": [{ "target": "out ", "replacement": "err" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        suffix_out.is_error,
        "identifier suffix hit must be rejected: {}",
        suffix_out.text
    );
    assert_eq!(
        fs::read_to_string(&suffix_file).expect("unchanged suffix"),
        "let foo_out\n"
    );

    // 3. Multiline target ending in trailing spaces on an empty trailing line must not match non-empty next line.
    let multi_file = dir.path().join("multi.rs");
    fs::write(&multi_file, "foo\nbar\n").expect("seed multi.rs");
    let multi_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "multi.rs",
                "hunks": [{ "target": "foo\n  ", "replacement": "baz\n" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        multi_out.is_error,
        "trailing empty-line ws must not match non-empty line: {}",
        multi_out.text
    );
    assert_eq!(
        fs::read_to_string(&multi_file).expect("unchanged multi"),
        "foo\nbar\n"
    );

    // 4. Genuine line-end trailing-ws match still succeeds even when a mid-line identifier substring precedes it.
    let valid_file = dir.path().join("valid.rs");
    fs::write(&valid_file, "let timeout_ms = 5000;\nlet out\n").expect("seed valid.rs");
    let valid_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "valid.rs",
                "hunks": [{ "target": "out ", "replacement": "err" }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        !valid_out.is_error,
        "valid line-end trailing-ws match failed: {}",
        valid_out.text
    );
    assert_eq!(
        fs::read_to_string(&valid_file).expect("updated valid"),
        "let timeout_ms = 5000;\nlet err\n"
    );
}
