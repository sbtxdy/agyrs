//! Phase 1 hunk planning, encoding preservation, indentation, anchored range, and lifecycle tests.

use super::{TestDir, default_cfg, run_with_ast};
use crate::{EditServices, run_apply_edits, run_apply_edits_with_services};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use serde_json::json;
use std::fs;

#[tokio::test]
async fn whole_file_diff_uses_the_available_budget_before_previewing() {
    let dir = TestDir::new("diff-whole");
    let rows = (1..=100)
        .map(|n| format!("row {n}\r\n"))
        .collect::<String>();
    fs::write(dir.path().join("old.txt"), &rows).unwrap();
    let out = run_apply_edits(
        json!({"dry_run":true, "show_diff":true, "edits":[
            {"path":"old.txt", "delete":true},
            {"path":"new.txt", "create":rows}
        ]}),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("@@ -1,100 +0,0 @@"));
    assert!(out.text.contains("@@ -0,0 +1,100 @@"));
    for sign in ['-', '+'] {
        let expected = (1..=100)
            .map(|n| format!("\n{sign}row {n}"))
            .collect::<String>();
        assert!(out.text.contains(&expected), "{}", out.text);
    }
    assert!(!out.text.contains("omitted"));
}

#[tokio::test]
async fn diff_preview_keeps_both_ends_and_small_files_within_the_wire_budget() {
    let dir = TestDir::new("diff-preview");
    let rows: Vec<_> = (1..=200)
        .map(|n| format!("行 {n:03} \"{}\"", "\\".repeat(24)))
        .collect();
    let cfg = agyrs_core::ToolRuntimeConfig {
        inline_max_bytes: 2048,
        spill_enabled: false,
        ..default_cfg()
    };
    let out = run_apply_edits_with_services(
        json!({"dry_run":true, "show_diff":true, "edits":[
            {"path":"big.txt", "create":rows.join("\n")},
            {"path":"tiny.txt", "create":"complete\n"}
        ]}),
        dir.path(),
        cfg,
        None,
        EditServices {
            mcp_response: true,
            ..Default::default()
        },
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let wire =
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(out.clone(), cfg.inline_max_bytes);
    assert_eq!(wire, out);
    assert!(out.text.contains("\n+complete"), "{}", out.text);
    let shown: Vec<_> = out
        .text
        .lines()
        .filter_map(|line| line.strip_prefix('+'))
        .filter(|row| row.starts_with("行 "))
        .collect();
    assert!(shown.len() >= 2 && shown.len() < rows.len(), "{}", out.text);
    assert_eq!(shown.first(), Some(&rows[0].as_str()));
    assert_eq!(shown.last(), Some(&rows[199].as_str()));
    assert!(shown.iter().all(|row| rows.iter().any(|full| full == row)));
    let shown_count = shown.len() + 1;
    let notice = format!(
        "[Diff preview: showing {shown_count} of 201 changed lines; {} omitted]",
        201 - shown_count
    );
    assert!(out.text.find(&notice).unwrap() < out.text.find("--- ").unwrap());
}

#[tokio::test]
async fn diff_preview_favors_complete_hunks_over_a_large_middle_change() {
    let dir = TestDir::new("diff-hunks");
    let gap = "unchanged\n".repeat(8);
    fs::write(
        dir.path().join("a.txt"),
        format!("first\n{gap}middle\n{gap}last\n"),
    )
    .unwrap();
    let out = run_apply_edits(
        json!({"dry_run":true, "show_diff":true, "edits":[{"path":"a.txt", "hunks":[
            {"target":"first", "replacement":"FIRST"},
            {"target":"middle", "replacement":"middle-fragment\n".repeat(300)},
            {"target":"last", "replacement":"LAST"}
        ]}]}),
        dir.path(),
        agyrs_core::ToolRuntimeConfig::with_inline_max_bytes(1024),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Diff preview"), "{}", out.text);
    assert!(
        out.text.contains("-first\n+FIRST\n unchanged\n unchanged"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(" unchanged\n unchanged\n-last\n+LAST"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("middle-fragment"), "{}", out.text);
    assert!(out.text.len() <= 1024);
}

#[tokio::test]
async fn literal_replacement_never_interprets_dollar_sequences() {
    let dir = TestDir::new("dollar");
    let file = dir.path().join("template.ts");
    fs::write(&file, "const s = 'OLD_TOKEN';\n").expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "template.ts",
                "hunks": [{
                    "target": "OLD_TOKEN",
                    "replacement": "$& $$ $1 $' $` $<name>"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    let updated = fs::read_to_string(&file).expect("read");
    assert_eq!(updated, "const s = '$& $$ $1 $' $` $<name>';\n");
}

#[tokio::test]
async fn shifted_literal_accepts_exact_boundary_in_both_directions() {
    let dir = TestDir::new("literal-shift");
    let path = dir.path().join("file.txt");
    let text = format!(
        "{}unique first\r\nunique last\r\n{}",
        "pad\r\n".repeat(50),
        "pad\r\n".repeat(50)
    );
    for (start, end, note) in [(1, 2, "L2->L52"), (101, 102, "L101->L51")] {
        fs::write(&path, &text).unwrap();
        let out = run_apply_edits(
            json!({"edits": [{
                "path": "file.txt", "start_line": start, "end_line": end,
                "target": "unique first\nunique last", "replacement": "changed"
            }]}),
            dir.path(),
            default_cfg(),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains(&format!("auto-shifted {note}")),
            "{}",
            out.text
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("unique first\r\nunique last", "changed")
        );
    }
}

#[tokio::test]
async fn shifted_insert_uses_whole_lines_and_obeys_strict_rev() {
    let dir = TestDir::new("shifted-insert");
    let path = dir.path().join("a.txt");
    let source = "pad\r\nprefix unique suffix\r\nend\r\n";
    for (side, expected) in [
        ("before", "pad\r\nadded\r\nprefix unique suffix\r\nend\r\n"),
        ("after", "pad\r\nprefix unique suffix\r\nadded\r\nend\r\n"),
    ] {
        fs::write(&path, source).expect("seed");
        let mut request = json!({"strict_rev":true,"edits":[{
            "path":"a.txt", "target":"unique", "replacement":"added", "insert":side,
            "start_line":1, "end_line":1
        }]});
        let strict = run_apply_edits(request.clone(), dir.path(), default_cfg()).await;
        assert!(strict.is_error, "{}", strict.text);
        assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
        request["strict_rev"] = json!(false);
        let out = run_apply_edits(request, dir.path(), default_cfg()).await;
        assert!(
            !out.is_error && out.text.contains("auto-shifted L1->L2"),
            "{}",
            out.text
        );
        assert_eq!(fs::read_to_string(&path).expect("updated"), expected);
    }
}

#[tokio::test]
async fn shifted_literal_rejects_ambiguous_distant_or_nonliteral_edits() {
    let dir = TestDir::new("literal-shift-rejected");
    let path = dir.path().join("file.txt");
    let text = format!("{}unique\n结束结束结束\nunique_end\n", "pad\n".repeat(51));
    fs::write(&path, &text).unwrap();
    for (target, extra) in [
        ("unique_end", json!({"end_line": 3})), // 51 lines away
        ("结束结束", json!({"end_line": 51})),  // overlapping UTF-8 occurrences
        ("unique", json!({"end_line": 51})),    // two disjoint occurrences
        ("unique_end", json!({"end_line": 51, "regex": true})),
        ("unique_end", json!({"end_line": 51, "replace_all": true})),
        (
            "unique_end",
            json!({"end_line": 51, "ignore_indentation": true}),
        ),
        ("unique_end", json!({"end_line": 3, "insert": "after"})),
        ("unique", json!({"end_line": 51, "insert": "before"})),
        (
            "unique",
            json!({"end_line": 51, "end_target": "unique_end"}),
        ),
        (
            "unique\n结束结束结束",
            json!({"start_line": 51, "end_line": 51}),
        ), // span cannot fit
    ] {
        let mut edit = json!({"path": "file.txt", "target": target, "replacement": "changed"});
        edit.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let out = run_apply_edits(json!({"edits": [edit]}), dir.path(), default_cfg()).await;
        assert!(out.is_error, "{target:?} {extra}: {}", out.text);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[tokio::test]
async fn config_hunks_edit_one_snapshot_with_dialect_and_layout_preserved() {
    let dir = TestDir::new("multi-key-jsonc");
    fs::create_dir(dir.path().join(".vscode")).expect("mkdir");
    let source = "{\r\n  // keep\r\n  \"a/b\": [1, 2,], /* keep */ \"~x\": false,\r\n}\r\n";
    let expected = source
        .replace("[1, 2,]", "[1000, 7,]")
        .replace("false", "true");
    let bytes = |s: &str| encode_text_buffer(s, DetectedEncoding::Utf16Le, true);
    for file in [
        "tsconfig.build.json",
        "jsconfig-test.JSON",
        ".vscode/settings.json",
        "BIOME.json",
        "app.jsonc",
        "app.json",
    ] {
        let path = dir.path().join(file);
        fs::write(&path, bytes(source)).expect("seed");
        let request = json!({"edits":[
            {"path":file,"hunks":[
                {"config_path":"/a~1b/0", "replacement":"1000"},
                {"config_path":"/~0x", "replacement":"true"}
            ]},
            {"path":file, "config_path":"/a~1b/1", "replacement":"7"}
        ]});
        let out = run_apply_edits(request, dir.path(), default_cfg()).await;
        if file == "app.json" {
            assert!(
                out.is_error && out.text.contains("invalid json"),
                "{}",
                out.text
            );
            assert_eq!(fs::read(path).expect("unchanged"), bytes(source));
        } else {
            assert!(!out.is_error, "{file}: {}", out.text);
            assert_eq!(fs::read(path).expect("updated"), bytes(&expected));
        }
    }
}

#[tokio::test]
async fn config_hunks_reject_repeated_nested_and_dependent_edits_atomically() {
    let dir = TestDir::new("config-conflicts");
    for (file, source) in [
        ("a.json", "{\"a\":[1,2]}"),
        ("b.toml", "a = [1,2] # keep\n"),
    ] {
        let path = dir.path().join(file);
        fs::write(&path, source).expect("seed");
        for (left, right, reason) in [
            ("/a/0", "/a/0", "overlap"),
            ("/a", "/a/0", "overlap"),
            ("/a/1", "/a", "overlap"),
            ("/a", "/a/2", "existing value"),
        ] {
            let request = json!({"edits":[
                {"path":file, "hunks":[{"config_path":left, "replacement":"[3,4,5]"}]},
                {"path":file, "hunks":[{"config_path":right, "replacement":"8"}]},
                {"path":"never.txt", "create":"unrelated"}
            ]});
            let out = run_apply_edits(request, dir.path(), default_cfg()).await;
            assert!(
                out.is_error && out.text.contains(reason),
                "{file}: {}",
                out.text
            );
            assert_eq!(fs::read_to_string(&path).expect("unchanged"), source);
            assert!(!dir.path().join("never.txt").exists());
        }
    }
}

#[tokio::test]
async fn overlap_guard_rejects_overlapping_hunks_atomically() {
    let dir = TestDir::new("overlap");
    let file = dir.path().join("code.rs");
    let orig = "fn main() {\n    let a = 1;\n    let b = 2;\n}\n";
    fs::write(&file, orig).expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "code.rs",
                "hunks": [
                    { "target": "    let a = 1;\n    let b = 2;", "replacement": "    let x = 10;" },
                    { "target": "    let b = 2;", "replacement": "    let y = 20;" }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(out.is_error);
    assert!(
        out.text.contains("overlap"),
        "expected overlap msg: {}",
        out.text
    );
    assert_eq!(fs::read_to_string(&file).expect("read"), orig);
}

#[tokio::test]
async fn create_overwrite_delete_and_rename_to_lifecycle() {
    let dir = TestDir::new("lifecycle");

    // 1. Create new file
    let res1 = run_apply_edits(
        json!({
            "edits": [
                { "path": "sub/hello.txt", "create": "hello world\n" },
                { "path": "drop.txt", "create": "to delete\n" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!res1.is_error, "res1: {}", res1.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/hello.txt")).expect("read"),
        "hello world\n"
    );

    // 2. Create without overwrite fails on existing file
    let res_no_ov = run_apply_edits(
        json!({
            "edits": [{ "path": "sub/hello.txt", "create": "replaced\n" }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(res_no_ov.is_error);
    assert!(res_no_ov.text.contains("already exists"));

    // 3. Overwrite + delete + rename_to with hunks in one atomic batch
    let res2 = run_apply_edits(
        json!({
            "show_diff": true,
            "edits": [
                { "path": "drop.txt", "delete": true },
                { "path": "sub/hello.txt", "rename_to": "sub/greet.txt", "hunks": [{ "target": "world", "replacement": "rust" }] },
                { "path": "fresh.txt", "create": "v1\n" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!res2.is_error, "res2: {}", res2.text);
    assert!(!dir.path().join("drop.txt").exists());
    assert!(!dir.path().join("sub/hello.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/greet.txt")).expect("read"),
        "hello rust\n"
    );
    assert!(res2.text.contains("Diff:"));

    // 4. Overwrite existing file succeeds with overwrite: true
    let res3 = run_apply_edits(
        json!({
            "edits": [{ "path": "fresh.txt", "create": "v2\n", "overwrite": true }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!res3.is_error, "res3: {}", res3.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("fresh.txt")).expect("read"),
        "v2\n"
    );

    // 5. Cyclic swap rename_to (a -> b, b -> a)
    fs::write(dir.path().join("swap_a.txt"), "AAA\n").expect("write a");
    fs::write(dir.path().join("swap_b.txt"), "BBB\n").expect("write b");
    let res_swap = run_apply_edits(
        json!({
            "edits": [
                { "path": "swap_a.txt", "rename_to": "swap_b.txt" },
                { "path": "swap_b.txt", "rename_to": "swap_a.txt" }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!res_swap.is_error, "swap: {}", res_swap.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("swap_a.txt")).expect("a"),
        "BBB\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("swap_b.txt")).expect("b"),
        "AAA\n"
    );
}

#[tokio::test]
async fn preserves_utf16le_bom_and_crlf_endings() {
    let dir = TestDir::new("utf16-crlf");
    let file = dir.path().join("win.txt");
    let original_text = "line1 中文\r\nold_val = 1\r\nline3\r\n";
    let encoded = encode_text_buffer(original_text, DetectedEncoding::Utf16Le, true);
    fs::write(&file, &encoded).expect("write utf16le");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "win.txt",
                "hunks": [{
                    "target": "old_val = 1\nline3",
                    "replacement": "new_val = 2\nline3_updated"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);

    let raw_after = fs::read(&file).expect("read raw");
    assert_eq!(&raw_after[..2], &[0xFF, 0xFE], "UTF-16LE BOM lost");
    let expected = encode_text_buffer(
        "line1 中文\r\nnew_val = 2\r\nline3_updated\r\n",
        DetectedEncoding::Utf16Le,
        true,
    );
    assert_eq!(raw_after, expected);
}

#[tokio::test]
async fn ignore_indentation_realigns_replacement_and_trailing_ws_tolerates_unique_match() {
    let dir = TestDir::new("indent-ws");
    let file = dir.path().join("indented.rs");
    fs::write(
        &file,
        "fn demo() {\n    if true {\n        let x = 1;\n        let y = 2;\n    }\n    let trail = 3;   \n}\n",
    )
    .expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "indented.rs",
                "hunks": [
                    {
                        "target": "if true {\n    let x = 1;\n    let y = 2;\n}",
                        "replacement": "if ready {\n    let x = 10;\n    let y = 20;\n}",
                        "ignore_indentation": true
                    },
                    {
                        "target": "    let trail = 3;\n",
                        "replacement": "    let trail = 30;\n"
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("indent-adjusted"));
    assert!(out.text.contains("trailing-ws normalized"));
    let updated = fs::read_to_string(&file).expect("read");
    assert_eq!(
        updated,
        "fn demo() {\n    if ready {\n        let x = 10;\n        let y = 20;\n    }\n    let trail = 30;\n}\n"
    );
}

#[tokio::test]
async fn reindent_preserves_aligned_replacements_and_adjusts_new_nesting_once() {
    let dir = TestDir::new("reindent-safe");
    let file = dir.path().join("demo.rs");
    let before = b"\xef\xbb\xbffn demo() {\r\n    old();\r\n}\r\n";
    for (replacement, expected) in [
        ("    new();", "    new();"),
        (
            "if ok {\n\tlog(r#\"foo\"#);\n} // r#\"",
            "    if ok {\n        log(r#\"foo\"#);\n    } // r#\"",
        ),
    ] {
        fs::write(&file, before).unwrap();
        for dry_run in [true, false] {
            let out = run_with_ast(
                &dir,
                json!({"dry_run":dry_run, "show_diff":true, "edits":[{
                    "path":"demo.rs", "ignore_indentation":true,
                    "target":"old();", "replacement":replacement
                }]}),
            )
            .await;
            assert!(!out.is_error, "{}", out.text);
            let added = expected
                .lines()
                .map(|s| format!("\n+{s}"))
                .collect::<String>();
            assert!(out.text.contains(&added), "{}", out.text);
            let after = format!(
                "\u{feff}fn demo() {{\r\n{}\r\n}}\r\n",
                expected.replace('\n', "\r\n")
            );
            assert_eq!(
                fs::read(&file).unwrap(),
                if dry_run { before } else { after.as_bytes() }
            );
        }
    }
}

const WALK_PY: &str =
    "def walk(xs):\n    for x in xs:\n        if not x:\n            continue\n        emit(x)\n";

#[tokio::test]
async fn reindent_scope_rejects_flattened_python_target() {
    let dir = TestDir::new("reindent-scope");
    let file = dir.path().join("walk.py");
    fs::write(&file, WALK_PY).unwrap();
    for replacement in ["continue\nemit(x)", "continue\nrecord(x)"] {
        let out = run_with_ast(
            &dir,
            json!({"strict_rev":true, "syntax_check":"strict", "edits":[{
                "path":"walk.py", "target":"continue\nemit(x)", "replacement":replacement,
                "ignore_indentation":true
            }]}),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("cannot safely reindent"),
            "{}",
            out.text
        );
        assert_eq!(fs::read(&file).unwrap(), WALK_PY.as_bytes());
    }
}

#[tokio::test]
async fn reindent_scope_rejects_flattened_patch_run() {
    let dir = TestDir::new("reindent-patch-scope");
    let file = dir.path().join("walk.py");
    fs::write(&file, WALK_PY).unwrap();
    let out = run_with_ast(
        &dir,
        json!({"strict_rev":true, "syntax_check":"strict", "edits":[{
            "path":"walk.py", "patch":"@@\n-continue\n-emit(x)\n+continue\n+record(x)\n",
            "ignore_indentation":true
        }]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("cannot safely reindent"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&file).unwrap(), WALK_PY.as_bytes());
}

async fn assert_preserves_python_scope(before: &str, target: &str, supplied: &str) {
    let dir = TestDir::new("reindent-preserve-scope");
    let file = dir.path().join("walk.py");
    for name in ["emit", "record"] {
        let replacement = supplied.replace("emit", name);
        let patch = format!(
            "@@\n-{}\n+{}\n",
            target.replace('\n', "\n-"),
            replacement.replace('\n', "\n+")
        );
        for edit in [
            json!({"path":"walk.py", "ignore_indentation":true, "target":target, "replacement":replacement}),
            json!({"path":"walk.py", "ignore_indentation":true, "patch":patch}),
        ] {
            fs::write(&file, before).unwrap();
            let out = run_with_ast(
                &dir,
                json!({"strict_rev":true, "syntax_check":"strict", "edits":[edit]}),
            )
            .await;
            assert!(!out.is_error, "{}", out.text);
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                before.replace("emit", name),
                "{edit}"
            );
        }
    }
}

#[tokio::test]
async fn reindent_scope_keeps_multiple_existing_levels_without_intermediate_lines() {
    let before = "def f(xs):\n    for x in xs:\n        if x:\n            prep(x)\n            emit(x)\n    done()\n";
    let relative = "        emit(x)\ndone()";
    let common_base = "        emit(x)\n    done()";
    assert_preserves_python_scope(before, relative, relative).await;
    assert_preserves_python_scope(before, common_base, common_base).await;
    assert_preserves_python_scope(before, common_base, "            emit(x)\n    done()").await;
}

#[tokio::test]
async fn reindent_scope_maps_nonuniform_dedents() {
    let before = "def f(a, b, c):\n    if a:\n        if b:\n            if c:\n                prepare()\n                emit()\n        post()\n    done()\n";
    let target = "        emit()\n    post()\ndone()";
    assert_preserves_python_scope(before, target, target).await;
}

#[tokio::test]
async fn reindent_scope_patch_rejects_flattened_context_around_changes() {
    let dir = TestDir::new("reindent-patch-context");
    let file = dir.path().join("walk.py");
    let before = format!("{WALK_PY}        keep(x)\n");
    fs::write(&file, &before).unwrap();
    for patch in [
        "@@\n continue\n+record(x)\n emit(x)\n",
        "@@\n+record(x)\n continue\n emit(x)\n",
        "@@\n continue\n emit(x)\n+record(x)\n",
        "@@\n continue\n-emit(x)\n+record(x)\n",
        "@@\n continue\n-emit(x)\n-keep(x)\n+record(x)\n",
    ] {
        let out = run_with_ast(
            &dir,
            json!({"strict_rev":true, "syntax_check":"strict", "edits":[{
                "path":"walk.py", "patch":patch, "ignore_indentation":true
            }]}),
        )
        .await;
        assert!(
            out.is_error && out.text.contains("target nesting differs from file"),
            "{patch}: {}",
            out.text
        );
        assert_eq!(fs::read(&file).unwrap(), before.as_bytes());
    }
}

#[tokio::test]
async fn reindent_scope_patch_run_must_fit_matched_lines() {
    let dir = TestDir::new("reindent-patch-bounds");
    let file = dir.path().join("walk.py");
    let before = format!("{WALK_PY}        keep(x)\n");
    fs::write(&file, &before).unwrap();
    let patch =
        "@@\n-    continue\n-emit(x)\n-\n\\ No newline at end of file\n+    continue\n+record(x)\n";
    let out = run_with_ast(
        &dir,
        json!({"syntax_check":"strict", "edits":[{
            "path":"walk.py", "patch":patch, "ignore_indentation":true
        }]}),
    )
    .await;
    assert!(out.is_error && out.text.contains("patch"), "{}", out.text);
    assert_eq!(fs::read(&file).unwrap(), before.as_bytes());
}

#[tokio::test]
async fn reindent_scope_preserves_relative_dedent_and_noop() {
    let target = "    continue\nemit(x)";
    assert_preserves_python_scope(WALK_PY, target, target).await;
}

#[tokio::test]
async fn reindent_scope_partial_and_full_anchors_insert_at_the_same_depth() {
    let dir = TestDir::new("reindent-partial-anchor");
    let file = dir.path().join("main.py");
    let before = "if __name__ == '__main__':\n    result = run()\n";
    for target in ["result = run()", "result = r", " run()"] {
        for (mode, expected) in [
            ("after", "    result = run()\n    print(root)"),
            ("before", "    print(root)\n    result = run()"),
        ] {
            fs::write(&file, before).unwrap();
            let out = run_with_ast(
                &dir,
                json!({"strict_rev":true, "syntax_check":"strict", "edits":[{
                    "path":"main.py", "target":target, "replacement":"print(root)",
                    "ignore_indentation":true, "insert":mode
                }]}),
            )
            .await;
            assert!(!out.is_error, "{}", out.text);
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                before.replace("    result = run()", expected)
            );
        }
    }
}

#[tokio::test]
async fn reindent_scope_multiline_infix_inserts_at_the_statement_depth() {
    let dir = TestDir::new("reindent-multiline-infix");
    for (path, header, statement, target, add) in [
        (
            "demo.py",
            "def f():",
            "x = call(\n        a,\n    )",
            " call(\n        a,\n    )",
            "use(x)",
        ),
        (
            "demo.yml",
            "root:",
            "x: [\n        a,\n    ]",
            "[\n        a,\n    ]",
            "y: 1",
        ),
        (
            "demo.gd",
            "func f():",
            "var x = call(\n        a,\n    )",
            "call(\n        a,\n    )",
            "use(x)",
        ),
    ] {
        let file = dir.path().join(path);
        for mode in ["before", "after"] {
            fs::write(&file, format!("{header}\n    {statement}\n")).unwrap();
            let out = run_with_ast(
                &dir,
                json!({"strict_rev":true, "edits":[{
                    "path":path, "target":target, "replacement":add,
                    "ignore_indentation":true, "insert":mode
                }]}),
            )
            .await;
            assert!(!out.is_error, "{path} {mode}: {}", out.text);
            let (first, last) = if mode == "before" {
                (add, statement)
            } else {
                (statement, add)
            };
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                format!("{header}\n    {first}\n    {last}\n")
            );
        }
    }
}

#[tokio::test]
async fn reindent_scope_multiline_infix_can_span_a_dedent() {
    let dir = TestDir::new("reindent-infix-dedent");
    for (path, body, tail, target, add) in [
        (
            "demo.py",
            "def f():\n    if ready:\n        x = call()\n    finish()\n",
            "",
            "call()\n    finish()",
            "log()",
        ),
        (
            "demo.py",
            "def f():\n    if a:\n        x = 1\n    y = 2\n",
            "",
            "x = 1\n    y",
            "z = 3",
        ),
        (
            "demo.js",
            "function f() {\n    if (a) {\n        x = 1\n    }\n    y = 2\n",
            "}\n",
            "x = 1\n    }\n    y",
            "z = 3",
        ),
    ] {
        let file = dir.path().join(path);
        let before = format!("{body}{tail}");
        for (mode, expected) in [
            (
                "before",
                before.replace("x =", &format!("{add}\n        x =")),
            ),
            ("after", format!("{body}    {add}\n{tail}")),
        ] {
            fs::write(&file, &before).unwrap();
            let out = run_with_ast(
                &dir,
                json!({"strict_rev":true, "syntax_check":"strict", "edits":[{
                    "path":path, "target":target, "replacement":add,
                    "ignore_indentation":true, "insert":mode
                }]}),
            )
            .await;
            assert!(!out.is_error, "{path} {mode}: {}", out.text);
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                expected,
                "{path} {mode}"
            );
        }
    }
}

#[tokio::test]
async fn reindent_rejects_ambiguous_offsets_and_literals_opened_by_other_hunks() {
    let dir = TestDir::new("reindent-hunks");
    let file = dir.path().join("demo.js");
    let before = b"function run() {\n    open();\n    old();\n    close();\n}\n";
    fs::write(&file, before).unwrap();
    for hunks in [
        json!([{"target":"old();", "replacement":"      next();", "ignore_indentation":true}]),
        json!([{"target":"        old();", "replacement":"    next();\n        more();", "ignore_indentation":true}]),
        json!([{"target":"open();", "end_target":"close();", "replacement":"  maybe();", "ignore_indentation":true}]),
        json!([
            {"target":"    open();", "replacement":"    const msg = `"},
            {"target":"old();", "replacement":"new", "ignore_indentation":true},
            {"target":"    close();", "replacement":"`;"}
        ]),
    ] {
        let out = run_with_ast(&dir, json!({"edits":[{"path":"demo.js","hunks":hunks}]})).await;
        assert!(
            out.is_error && out.text.contains("reindent"),
            "{}",
            out.text
        );
        assert_eq!(fs::read(&file).unwrap(), before);
    }
}

#[tokio::test]
async fn reindent_cannot_turn_scalar_content_into_a_sibling_key() {
    let dir = TestDir::new("reindent-outdent");
    let file = dir.path().join("data.yml");
    let before = "s: |\n    old\ntail: ok\n";
    fs::write(&file, before).unwrap();
    let out = run_with_ast(
        &dir,
        json!({"edits":[{
            "path":"data.yml", "target":"      old", "ignore_indentation":true,
            "replacement":"  extra: true\n      more"
        }]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("reindent"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&file).unwrap(), before.as_bytes());

    // Both the supplied replacement and its dedented form look like valid
    // mapping keys. Only the original parse still contains this body line.
    let before = "root:\n  script: |\n    echo one\n    old: value\n";
    fs::write(&file, before).unwrap();
    let out = run_with_ast(
        &dir,
        json!({"edits":[{
            "path":"data.yml", "target":"      old: value", "ignore_indentation":true,
            "replacement":"  new:\n      sub: 1"
        }]}),
    )
    .await;
    assert!(
        out.is_error && out.text.contains("reindent"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&file).unwrap(), before.as_bytes());
}

#[tokio::test]
async fn reindent_distinguishes_mixed_columns_and_insertion_from_alignment() {
    let dir = TestDir::new("reindent-columns");
    let file = dir.path().join("demo.rs");
    let block = "\t  if ok {\n\t\t  work();\n\t  }";
    fs::write(&file, "fn f() {\n\t  old();\n}\n").unwrap();
    let out = run_with_ast(
        &dir,
        json!({"edits":[{
            "path":"demo.rs","target":"old();","replacement":block,"ignore_indentation":true
        }]}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let expected = format!("fn f() {{\n{block}\n}}\n");
    assert_eq!(fs::read(&file).unwrap(), expected.as_bytes());
    let insert = run_with_ast(
        &dir,
        json!({"edits":[{
            "path":"demo.rs","target":"if ok {","insert":"after",
            "replacement":"\t  added();","ignore_indentation":true
        }]}),
    )
    .await;
    assert!(
        insert.is_error && insert.text.contains("ambiguous"),
        "{}",
        insert.text
    );
    assert_eq!(fs::read(&file).unwrap(), expected.as_bytes());

    let yaml = dir.path().join("good.yml");
    let before = "meta:\n  title: \"demo\"\n  nested:\n    old: 1\n    keep: 2\n";
    fs::write(&yaml, before).unwrap();
    let out = run_with_ast(
        &dir,
        json!({"edits":[{
            "path":"good.yml","target":"old: 1","replacement":"new: 1","ignore_indentation":true
        }]}),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        fs::read(&yaml).unwrap(),
        before.replace("old:", "new:").as_bytes()
    );
}

#[tokio::test]
async fn reindent_checks_literal_delimiters_outside_the_edit_range() {
    let dir = TestDir::new("reindent-context");
    for (name, before) in [
        (
            "demo.rs",
            "const S: &str = r##\"\n    old\n    tail\n\"##;\n",
        ),
        ("demo.py", "s = '''\n    old\n    tail\n'''\n"),
        ("demo.js", "const s = `\n    old\n    tail\n`;\n"),
        ("demo.yaml", "s: >-\n    old\n    tail\nnext: ok\n"),
        ("demo.go", "package p\nconst s = `\n    old\n    tail\n`\n"),
        ("demo.toml", "s = \"\"\"\n    old\n    tail\n\"\"\"\n"),
        (
            "demo.cs",
            "class C {\nstring s = @\"\n    old\n    tail\n\";\n}\n",
        ),
        (
            "Demo.java",
            "class Demo {\nString s = \"\"\"\n    old\n    tail\n    \"\"\";\n}\n",
        ),
        (
            "demo.cpp",
            "const char* s = R\"(\n    old\n    tail\n)\";\n",
        ),
        ("demo.sh", "cat <<'EOF'\n    old\n    tail\nEOF\n"),
        ("demo.ps1", "$s = @'\n    old\n    tail\n'@\n"),
        (
            "demo.php",
            "<?php\n$s = <<<'EOD'\n    old\n    tail\nEOD;\n",
        ),
        ("demo.rb", "s = <<~'EOF'\n    old\n    tail\n  EOF\n"),
    ] {
        let file = dir.path().join(name);
        fs::write(&file, before).unwrap();
        for mut edit in [
            json!({"target":"old","replacement":"new"}),
            json!({"target":"old","end_target":"tail","replacement":"new\ntail"}),
        ] {
            edit["path"] = name.into();
            edit["ignore_indentation"] = true.into();
            let out = run_with_ast(&dir, json!({"edits":[edit]})).await;
            assert!(
                out.is_error
                    && out.text.contains(name)
                    && out.text.contains("hunk #1")
                    && out.text.contains("reindent")
                    && out.text.contains("ignore_indentation"),
                "{name}: {}",
                out.text
            );
            assert_eq!(fs::read(&file).unwrap(), before.as_bytes());
        }
    }
}

#[tokio::test]
async fn end_target_and_insert_before_after_and_regex_work_accurately() {
    let dir = TestDir::new("anchored-insert");
    let file = dir.path().join("app.ts");
    fs::write(
        &file,
        "import { a } from './a';\n// BEGIN\nconst old1 = 1;\nconst old2 = 2;\n// END\n// OTHER\n// END\nexport const tail = 9;",
    )
    .expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "hunks": [
                    {
                        "target": "import { a } from './a';",
                        "replacement": "// file header",
                        "insert": "before"
                    },
                    {
                        "target": "// BEGIN",
                        "end_target": "// END",
                        "end_line": 5,
                        "replacement": "// BEGIN\nconst fresh = 42;\n// END"
                    },
                    {
                        "target": "export const tail = 9;",
                        "replacement": "export const footer = 10;",
                        "insert": "after"
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    let updated = fs::read_to_string(&file).expect("read");
    assert_eq!(
        updated,
        "// file header\nimport { a } from './a';\n// BEGIN\nconst fresh = 42;\n// END\n// OTHER\n// END\nexport const tail = 9;\nexport const footer = 10;"
    );

    // Regex with capture expansion and flags
    let re_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "app.ts",
                "hunks": [{
                    "target": "const (FRESH) = (\\d+);",
                    "replacement": "const $1_V2 = $2;",
                    "regex": true,
                    "regex_flags": "i"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!re_out.is_error, "regex err: {}", re_out.text);
    assert!(
        fs::read_to_string(&file)
            .expect("read")
            .contains("const fresh_V2 = 42;")
    );
}

#[tokio::test]
async fn ignore_indentation_keeps_four_space_step_despite_two_space_continuation() {
    let dir = TestDir::new("indent-mode-vote");
    let py = dir.path().join("worker.py");
    fs::write(
        &py,
        "def demo(flag):\n    header = call(\n      arg_one,\n    )\n    if flag:\n        old_a()\n        if nested:\n            old_b()\n    return header\n",
    )
    .expect("seed worker.py");

    // 1. Replacing a 4-space nested block must keep 4-space steps rather than shrinking to 2-space.
    let keep_four = run_apply_edits(
        json!({
            "edits": [{
                "path": "worker.py",
                "hunks": [{
                    "target": "if flag:\n    old_a()\n    if nested:\n        old_b()",
                    "replacement": "if flag:\n    new_a()\n    if nested:\n        new_b()",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!keep_four.is_error, "keep_four err: {}", keep_four.text);
    assert_eq!(
        fs::read_to_string(&py).expect("read keep_four"),
        "def demo(flag):\n    header = call(\n      arg_one,\n    )\n    if flag:\n        new_a()\n        if nested:\n            new_b()\n    return header\n"
    );

    // 2. Supplying a 2-space replacement scales up cleanly to the file's 4-space step.
    let scale_up = run_apply_edits(
        json!({
            "edits": [{
                "path": "worker.py",
                "hunks": [{
                    "target": "if flag:\n  new_a()\n  if nested:\n    new_b()",
                    "replacement": "if flag:\n  final_a()\n  if nested:\n    final_b()",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!scale_up.is_error, "scale_up err: {}", scale_up.text);
    assert_eq!(
        fs::read_to_string(&py).expect("read scale_up"),
        "def demo(flag):\n    header = call(\n      arg_one,\n    )\n    if flag:\n        final_a()\n        if nested:\n            final_b()\n    return header\n"
    );
}
