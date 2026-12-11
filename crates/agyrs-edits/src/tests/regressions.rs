use super::{TestDir, default_cfg};
use crate::run_apply_edits;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn end_target_respects_indentation_and_ignores_same_line_or_inline_braces() {
    let dir = TestDir::new("b1-indent-sameline");

    // 1. Top-level `}` must not match inline `{ user }` on line 1 or indented `  }` inside body.
    let card_file = dir.path().join("card.tsx");
    fs::write(
        &card_file,
        "export function UserCard({ user }: Props) {\n  if (user) {\n    return 1;\n  }\n  return 0;\n}\n",
    )
    .expect("write card");

    let card_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "card.tsx",
                "hunks": [{
                    "target": "export function UserCard({ user }: Props) {",
                    "end_target": "}",
                    "replacement": "export function UserCard({ user }: Props) {\n  return user.name;\n}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!card_out.is_error, "card_out err: {}", card_out.text);
    assert_eq!(
        fs::read_to_string(&card_file).expect("read card"),
        "export function UserCard({ user }: Props) {\n  return user.name;\n}\n"
    );

    // 2. Indented `"    }"` must not match deeper `"        }"` or `"    } else {"`.
    let nested_file = dir.path().join("nested.ts");
    fs::write(
        &nested_file,
        "function demo(cond: boolean) {\n    if (cond) {\n        if (inner) {\n            runA();\n        }\n    } else {\n        runB();\n    }\n    after();\n}\n",
    )
    .expect("write nested");

    let nested_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "nested.ts",
                "hunks": [{
                    "target": "    if (cond) {",
                    "end_target": "    }",
                    "replacement": "    if (cond) {\n        runFast();\n    }"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!nested_out.is_error, "nested_out err: {}", nested_out.text);
    assert_eq!(
        fs::read_to_string(&nested_file).expect("read nested"),
        "function demo(cond: boolean) {\n    if (cond) {\n        runFast();\n    }\n    after();\n}\n"
    );

    // 3. Single-line end_target must never match the same line as start target (including locked mode).
    let same_line_file = dir.path().join("single.ts");
    let orig_single = "// MARK\n";
    fs::write(&same_line_file, orig_single).expect("write single");

    let same_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "single.ts",
                "hunks": [{
                    "target": "// MARK",
                    "end_target": "// MARK",
                    "replacement": "// REPLACED"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(same_out.is_error, "same-line end_target must fail");
    assert!(
        same_out.text.contains("end_target not found after line 1"),
        "unexpected same-line err: {}",
        same_out.text
    );

    let locked_same = run_apply_edits(
        json!({
            "edits": [{
                "path": "single.ts",
                "hunks": [{
                    "target": "// MARK",
                    "end_target": "// MARK",
                    "start_line": 1,
                    "end_line": 1,
                    "replacement": "// REPLACED"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(
        locked_same.is_error,
        "locked same-line end_target must fail"
    );
    assert_eq!(
        fs::read_to_string(&same_line_file).expect("read single"),
        orig_single
    );
}

#[tokio::test]
async fn end_target_rejects_ambiguous_matches_until_disambiguated_by_end_line() {
    let dir = TestDir::new("b1-ambiguous");
    let file = dir.path().join("funcs.ts");
    let orig = "function first() {\n  return 1;\n}\nfunction second() {\n  return 2;\n}\n";
    fs::write(&file, orig).expect("write funcs");

    // Without end_line, two top-level `}` lines (3 and 6) must trigger an ambiguity error.
    let ambig = run_apply_edits(
        json!({
            "edits": [{
                "path": "funcs.ts",
                "hunks": [{
                    "target": "function first() {",
                    "end_target": "}",
                    "replacement": "function first() {\n  return 10;\n}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(ambig.is_error, "ambiguous end_target must error");
    assert!(
        ambig.text.contains("end_target matched 2 times")
            && ambig.text.contains("3, 6")
            && ambig.text.contains("end_line"),
        "expected ambiguity diagnostic with candidate lines and end_line hint, got: {}",
        ambig.text
    );
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), orig);

    let outer = run_apply_edits(json!({"dry_run": true, "edits": [{"path": "funcs.ts", "target": "function first() {", "end_target": "}", "end_line": 6, "replacement": "done"}]}), dir.path(), default_cfg()).await;
    assert!(!outer.is_error, "{}", outer.text);
    for flag in [
        json!({"insert":"before"}),
        json!({"regex":true}),
        json!({"replace_all":true}),
    ] {
        let mut invalid =
            json!({"target":"function first() {", "end_target":"}", "replacement":"done"});
        invalid
            .as_object_mut()
            .unwrap()
            .extend(flag.as_object().unwrap().clone());
        let result = run_apply_edits(json!({"best_effort":true,"edits":[{"path":"untouched.txt","create":"must not write"},{"path":"funcs.ts","hunks":[invalid]}]}), dir.path(), default_cfg()).await;
        assert!(
            result.is_error && result.text.contains("'end_target' cannot be combined"),
            "{}",
            result.text
        );
        assert!(!dir.path().join("untouched.txt").exists());
    }

    // Narrowing with end_line: 3 resolves ambiguity cleanly.
    let disambig = run_apply_edits(
        json!({
            "edits": [{
                "path": "funcs.ts",
                "hunks": [{
                    "target": "function first() {",
                    "end_target": "}",
                    "end_line": 3,
                    "replacement": "function first() {\n  return 10;\n}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!disambig.is_error, "disambig err: {}", disambig.text);
    assert_eq!(
        fs::read_to_string(&file).expect("updated"),
        "function first() {\n  return 10;\n}\nfunction second() {\n  return 2;\n}\n"
    );
}

#[tokio::test]
async fn ignore_indentation_single_line_reindents_multiline_expansion_and_inserts() {
    let dir = TestDir::new("b2-single-line");
    let file = dir.path().join("demo.rs");
    fs::write(&file, "fn demo() {\n    let a = 1;\n    let b = 2;\n}\n").expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "hunks": [
                    {
                        "target": "let a = 1;",
                        "replacement": "let a = 10;\nlet a2 = 11;",
                        "ignore_indentation": true
                    },
                    {
                        "target": "let b = 2;",
                        "replacement": "let pre = 0;",
                        "insert": "before",
                        "ignore_indentation": true
                    },
                    {
                        "target": "let b = 2;",
                        "replacement": "let post = 3;\nlet post2 = 4;",
                        "insert": "after",
                        "ignore_indentation": true
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "unexpected err: {}", out.text);
    assert!(out.text.contains("indent-adjusted"));
    assert_eq!(
        fs::read_to_string(&file).expect("read"),
        "fn demo() {\n    let a = 10;\n    let a2 = 11;\n    let pre = 0;\n    let b = 2;\n    let post = 3;\n    let post2 = 4;\n}\n"
    );

    // Inline partial substring still works when whole-line ignore_indentation does not match.
    let inline = run_apply_edits(
        json!({
            "edits": [{
                "path": "demo.rs",
                "hunks": [{
                    "target": "a = 10",
                    "replacement": "a = 100",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!inline.is_error, "inline fallback err: {}", inline.text);
    assert!(
        fs::read_to_string(&file)
            .expect("read")
            .contains("    let a = 100;\n")
    );
}

#[tokio::test]
async fn ignore_indentation_reindents_blocks_spanning_shallower_lines_accurately() {
    let dir = TestDir::new("b2-reindent-min");

    // 1. Python block starting inside `if` and continuing across shallower `else:`.
    let py_file = dir.path().join("flow.py");
    fs::write(
        &py_file,
        "def run(flag):\n    if flag:\n        step_a()\n        step_b()\n    else:\n        step_c()\n",
    )
    .expect("write py");

    let py_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "flow.py",
                "hunks": [{
                    "target": "    step_b()\nelse:\n    step_c()",
                    "replacement": "    step_b_new()\n    step_b2()\nelse:\n    step_c_new()",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!py_out.is_error, "py_out err: {}", py_out.text);
    assert_eq!(
        fs::read_to_string(&py_file).expect("read py"),
        "def run(flag):\n    if flag:\n        step_a()\n        step_b_new()\n        step_b2()\n    else:\n        step_c_new()\n"
    );

    // 2. Rust inner statement + closing brace `}`, plus signed negative delta in replacement.
    let rs_file = dir.path().join("block.rs");
    fs::write(
        &rs_file,
        "fn run(ok: bool) {\n    if ok {\n        let x = 1;\n        let y = 2;\n    }\n}\n",
    )
    .expect("write rs");

    let rs_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "block.rs",
                "hunks": [{
                    "target": "    let y = 2;\n}",
                    "replacement": "    let y = 20;\n    let z = 30;\n}",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!rs_out.is_error, "rs_out err: {}", rs_out.text);
    assert_eq!(
        fs::read_to_string(&rs_file).expect("read rs"),
        "fn run(ok: bool) {\n    if ok {\n        let x = 1;\n        let y = 20;\n        let z = 30;\n    }\n}\n"
    );

    // 3. Replacement introduces a line shallower than target's minimum indent (signed delta).
    let neg_out = run_apply_edits(
        json!({
            "edits": [{
                "path": "block.rs",
                "hunks": [{
                    "target": "    let x = 1;\n    let y = 20;",
                    "replacement": "    let x = 1;\n} else {\n    let y = 20;",
                    "ignore_indentation": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!neg_out.is_error, "neg_out err: {}", neg_out.text);
    assert_eq!(
        fs::read_to_string(&rs_file).expect("read rs neg"),
        "fn run(ok: bool) {\n    if ok {\n        let x = 1;\n    } else {\n        let y = 20;\n        let z = 30;\n    }\n}\n"
    );
}

#[tokio::test]
async fn regex_replacement_preserves_undeclared_braced_and_angled_dollars() {
    let dir = TestDir::new("b3-regex-dollars");
    let file = dir.path().join("templates.ts");
    fs::write(
        &file,
        "const url = getUser(accountKey);\nconst env = getEnv(HOME);\nconst tag = wrap(alpha);\n",
    )
    .expect("write");

    let out = run_apply_edits(
        json!({
            "edits": [{
                "path": "templates.ts",
                "hunks": [
                    {
                        "target": r"getUser\((\w+)\)",
                        "replacement": "`/users/${$1}/${otherVar}`",
                        "regex": true
                    },
                    {
                        "target": r"getEnv\((\w+)\)",
                        "replacement": r#""${HOME}/$1/$$/$foo/$<T>/${9}""#,
                        "regex": true
                    },
                    {
                        "target": r"wrap\((?P<prefix>pre_)?(?P<item>\w+)\)",
                        "replacement": "[$0|${prefix}|$<item>|${2}|${0}]",
                        "regex": true
                    }
                ]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!out.is_error, "regex dollar err: {}", out.text);
    assert_eq!(
        fs::read_to_string(&file).expect("read"),
        "const url = `/users/${accountKey}/${otherVar}`;\nconst env = \"${HOME}/HOME/$/$foo/$<T>/${9}\";\nconst tag = [wrap(alpha)||alpha|alpha|wrap(alpha)];\n"
    );
}

#[tokio::test]
async fn null_hunks_with_other_ops_and_null_rename_to_are_treated_as_omitted() {
    let dir = TestDir::new("u2-null-fields");
    fs::write(dir.path().join("drop.txt"), "bye\n").expect("write drop");
    fs::write(dir.path().join("old.txt"), "move me\n").expect("write old");
    fs::write(dir.path().join("edit.txt"), "hello world\n").expect("write edit");

    // 1. Valid entries with `hunks: null` alongside create/delete/rename_to and `rename_to: null`.
    let ok = run_apply_edits(
        json!({
            "edits": [
                { "path": "created.txt", "create": "fresh\n", "hunks": null, "rename_to": null },
                { "path": "drop.txt", "delete": true, "hunks": null, "rename_to": null },
                { "path": "old.txt", "rename_to": "moved.txt", "hunks": null },
                {
                    "path": "edit.txt",
                    "rename_to": null,
                    "hunks": [{ "target": "world", "replacement": "rust" }]
                }
            ]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!ok.is_error, "nullable fields should succeed: {}", ok.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("created.txt")).expect("created"),
        "fresh\n"
    );
    assert!(!dir.path().join("drop.txt").exists());
    assert!(!dir.path().join("old.txt").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("moved.txt")).expect("moved"),
        "move me\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("edit.txt")).expect("edited"),
        "hello rust\n"
    );

    // 2. Entry with only `path` and `hunks: null` keeps host serialization corruption diagnostic.
    let corr_null = run_apply_edits(
        json!({
            "edits": [{ "path": "edit.txt", "hunks": null }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(corr_null.is_error);
    assert!(
        corr_null
            .text
            .contains("nested argument serialization corruption"),
        "expected corruption diag for bare hunks: null, got: {}",
        corr_null.text
    );

    // 3. Entry with `create` + corrupted boolean `hunks: true` still flags corruption.
    let corr_bool = run_apply_edits(
        json!({
            "edits": [{ "path": "x.txt", "create": "hi\n", "hunks": true }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(corr_bool.is_error);
    assert!(
        corr_bool
            .text
            .contains("nested argument serialization corruption"),
        "expected corruption diag for hunks: true, got: {}",
        corr_bool.text
    );
}

#[tokio::test]
async fn regex_not_found_suggests_multiline_flag_and_shows_nearby_lines() {
    let dir = TestDir::new("u3-regex-hints");
    let file = dir.path().join("module.rs");
    fs::write(
        &file,
        "// header\nconst A: i32 = 1;\nfn target_fn() {\n    let value = 42;\n}\n",
    )
    .expect("write");

    // 1. Default multi_line = false still matches `^` at start of file.
    let start_ok = run_apply_edits(
        json!({
            "dry_run": true,
            "edits": [{
                "path": "module.rs",
                "hunks": [{
                    "target": "^// header",
                    "replacement": "// new header",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(!start_ok.is_error, "start_ok err: {}", start_ok.text);

    // 2. `^` anchor without `m` fails with actionable multiline hint and Nearby lines.
    let caret_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "module.rs",
                "hunks": [{
                    "target": r"^fn target_fn\(\)",
                    "replacement": "pub fn target_fn()",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(caret_miss.is_error);
    assert!(
        caret_miss.text.contains(
            "Hint: pattern uses ^/$ without multiline mode; add regex_flags: \"m\" (would match near line 3)"
        ),
        "expected multiline hint, got: {}",
        caret_miss.text
    );
    assert!(
        caret_miss.text.contains("Nearby lines") && caret_miss.text.contains("3: fn target_fn()"),
        "expected Nearby lines around line 3, got: {}",
        caret_miss.text
    );

    // 3. `$` anchor without `m` also triggers multiline hint on line 4.
    let dollar_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "module.rs",
                "hunks": [{
                    "target": r"let value = 42;$",
                    "replacement": "let value = 99;",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(dollar_miss.is_error);
    assert!(
        dollar_miss.text.contains(
            "Hint: pattern uses ^/$ without multiline mode; add regex_flags: \"m\" (would match near line 4)"
        ),
        "expected $ multiline hint, got: {}",
        dollar_miss.text
    );
    assert!(dollar_miss.text.contains("Nearby lines"));

    // 4. Non-anchor regex miss without start_line/end_line locates closest line by literal token.
    let calc_file = dir.path().join("calc.rs");
    fs::write(
        &calc_file,
        "// 1\n// 2\n// 3\n// 4\n// 5\n// 6\n// 7\nfn compute_invoice_total(amount: i64) -> i64 {\n    amount * 2\n}\n",
    )
    .expect("write calc");

    let tok_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "calc.rs",
                "hunks": [{
                    "target": r"compute_invoice_total\(\s*missing_arg\s*\)",
                    "replacement": "compute_invoice_total(0)",
                    "regex": true
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(tok_miss.is_error);
    assert!(!tok_miss.text.contains("pattern uses ^/$"));
    assert!(
        tok_miss.text.contains("Nearby lines")
            && tok_miss.text.contains("8: fn compute_invoice_total"),
        "expected Nearby lines around line 8, got: {}",
        tok_miss.text
    );

    // 5. Non-anchor regex miss with start_line/end_line shows Nearby lines for the requested range.
    let range_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "calc.rs",
                "hunks": [{
                    "target": "never_matches_anything_999",
                    "replacement": "x",
                    "regex": true,
                    "start_line": 2,
                    "end_line": 4
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(range_miss.is_error);
    assert!(
        range_miss.text.contains("Nearby lines") && range_miss.text.contains("3: // 3"),
        "expected Nearby lines for line range, got: {}",
        range_miss.text
    );
}

#[tokio::test]
async fn end_target_mismatch_emits_indentation_and_nearby_line_diagnostics() {
    let dir = TestDir::new("end-target-diagnostics");

    // 1. Indentation mismatch on short `end_target` (e.g. `}` vs `    }`) surfaces whitespace hint + nearby lines.
    let indent_file = dir.path().join("indent.ts");
    fs::write(
        &indent_file,
        "function demo(cond: boolean) {\n    if (cond) {\n        runA();\n    }\n    afterIf();\n",
    )
    .expect("write indent.ts");

    let indent_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "indent.ts",
                "hunks": [{
                    "target": "    if (cond) {",
                    "end_target": "}",
                    "replacement": "    if (cond) {\n        runB();\n    }"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(indent_miss.is_error);
    assert!(
        indent_miss
            .text
            .contains("end_target not found after line 2")
            && indent_miss.text.contains("Whitespace mismatch at L4")
            && indent_miss.text.contains("ignore_indentation: true")
            && indent_miss.text.contains("Nearby lines")
            && indent_miss.text.contains("4:     }"),
        "expected indentation mismatch + nearby lines for end_target miss, got: {}",
        indent_miss.text
    );

    // 2. Content mismatch on `end_target` surfaces nearby lines and inline diff around the block tail.
    let body_file = dir.path().join("body.rs");
    fs::write(
        &body_file,
        "fn compute() {\n    let a = 1;\n    let b = 2;\n    finish_step();\n}\n",
    )
    .expect("write body.rs");

    let body_miss = run_apply_edits(
        json!({
            "edits": [{
                "path": "body.rs",
                "hunks": [{
                    "target": "fn compute() {",
                    "end_target": "    wrong_step();",
                    "replacement": "fn compute() {\n    done();\n}"
                }]
            }]
        }),
        dir.path(),
        default_cfg(),
    )
    .await;
    assert!(body_miss.is_error);
    assert!(
        body_miss.text.contains("end_target not found after line 1")
            && body_miss.text.contains("Nearby lines")
            && body_miss.text.contains("4:     finish_step();"),
        "expected nearby lines for end_target content miss, got: {}",
        body_miss.text
    );
}
