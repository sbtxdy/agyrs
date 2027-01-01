use super::{TempWorkspace, block_on};
use crate::{parse_read_slices_from_json, run_read_slices};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::{ToolOutput, ToolRuntimeConfig, rev::content_rev};
use serde_json::{Value, json};

fn read(ws: &TempWorkspace, args: Value) -> ToolOutput {
    block_on(run_read_slices(args, &ws.dir, ToolRuntimeConfig::default()))
}

#[test]
fn makefile_reads_the_real_target_after_a_same_named_macro_rule() {
    let ws = TempWorkspace::new("makefile");
    let path = "sub/Makefile";
    ws.write(
        path,
        "define RULE\nbuild: fake\nendef\nbuild: real\n\t@echo done",
    );
    let out = read(&ws, json!({"slices":[{"path":path,"symbol":"build"}]}));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("4:build: real"), "{}", out.text);
    assert!(out.text.contains("5:\t@echo done"), "{}", out.text);
    assert!(!out.text.contains("fake"), "{}", out.text);
}

#[test]
fn dedup_suppresses_only_delivered_ranges_in_the_same_session_and_revision() {
    let ws = TempWorkspace::new("slice-dedup");
    let source = "pub fn old() { first(); }\npub fn new() { second(); }\n";
    ws.write("lib.rs", source);
    let mut args = json!({"session_id":"alpha", "slices":[{"path":"lib.rs","symbol":"old"}]});
    assert!(read(&ws, args.clone()).text.contains("first()"));
    args["dedup"] = json!(true);
    args["slices"] = json!([{"path":"lib.rs","symbols":["old","new"]}]);
    let mixed = read(&ws, args.clone());
    assert!(
        mixed.text.contains("Unchanged")
            && !mixed.text.contains("first()")
            && mixed.text.contains("second()"),
        "{}",
        mixed.text
    );
    let repeated = read(&ws, args.clone());
    assert!(
        !repeated.text.contains("second()") && repeated.text.contains(&content_rev(source)),
        "{}",
        repeated.text
    );
    args["session_id"] = json!("beta");
    assert!(read(&ws, args.clone()).text.contains("first()"));
    args["session_id"] = json!("alpha");
    ws.write("lib.rs", &source.replace("first()", "third()"));
    let changed = read(&ws, args.clone());
    assert!(changed.text.contains("third()") && !changed.text.contains("Unchanged"));
    args["dedup"] = json!(false);
    assert!(read(&ws, args).text.contains("third()"));
}

#[test]
fn dedup_does_not_hide_truncated_content_or_bypass_cursors() {
    let ws = TempWorkspace::new("slice-dedup-partial");
    let source = format!("{}\nlast line\n", "text".repeat(150));
    ws.write("long", &source);
    let args = json!({"dedup":true,"slices":[{"path":"long"}]});
    let mut small = args.clone();
    small["max_chars"] = json!(135);
    let partial = read(&ws, small);
    assert!(!partial.is_error && !partial.text.contains("last line"));
    assert!(read(&ws, args.clone()).text.contains("last line"));
    assert!(read(&ws, args).text.contains("Unchanged"));
    let mut guarded = json!({"dedup":true,"slices":[{"path":"long","start_line":2,"expected_rev":content_rev(&source)}]});
    assert!(read(&ws, guarded.clone()).text.contains("last line"));
    guarded["slices"][0]["expected_rev"] = json!("000000000000");
    assert!(read(&ws, guarded).is_error);
    assert!(
        read(
            &ws,
            json!({"dedup":true,"since_rev":content_rev(&source),"slices":[{"path":"long"}]})
        )
        .is_error
    );
}

#[test]
fn dedup_paging_skips_unchanged_first_window_and_preserves_next_resume() {
    let ws = TempWorkspace::new("slice-dedup-paging");
    let source = format!(
        "pub fn old() {{ keep(); }}\npub fn new() {{ {} }}\n",
        "long_expression(); ".repeat(80)
    );
    ws.write("lib.rs", &source);
    let mut args = json!({"session_id":"alpha","slices":[{"path":"lib.rs","symbol":"old"}]});
    assert!(read(&ws, args.clone()).text.contains("keep()"));
    args["dedup"] = json!(true);
    args["slices"] = json!([{"path":"lib.rs","symbols":["old","new"]}]);
    args["max_chars"] = json!(135);
    let page = read(&ws, args);
    assert!(
        !page.text.contains("Output budget too small"),
        "{}",
        page.text
    );
    assert!(page.text.contains("resume"), "{}", page.text);
}

#[test]
fn dedup_remembers_only_the_finished_sibling_across_cwd_changes() {
    let ws = TempWorkspace::new("dedup-windows");
    let source = format!(
        "fn short() {{ ok(); }}\nfn long() {{ {} }}\n",
        "step(); ".repeat(180)
    );
    ws.write("src/lib.rs", &source);
    for (session, names) in [("first", ["short", "long"]), ("last", ["long", "short"])] {
        let first = read(
            &ws,
            json!({"session_id":session,"max_chars":260,
            "slices":[{"path":"src/lib.rs","symbols":names}]}),
        );
        assert!(first.text.contains("ok();"), "{}", first.text);
        let pending = &first.structured_content.as_ref().unwrap()["cursor"]["arguments"]["slices"];
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!(pending[0]["start_line"], 2);
        let sub = ws.dir.join("src");
        let reread = block_on(run_read_slices(
            json!({"cwd":sub,"session_id":session,"dedup":true,
                "slices":[{"path":"./lib.rs","symbols":["short","long"]}]}),
            &sub,
            ToolRuntimeConfig::default(),
        ));
        assert!(reread.text.contains("Unchanged"), "{}", reread.text);
        assert!(!reread.text.contains("ok();"), "{}", reread.text);
        assert!(reread.text.contains("step();"), "{}", reread.text);
    }
}

#[test]
fn streamed_large_files_dedup_by_path_session_and_rev_without_a_diff_baseline() {
    let ws = TempWorkspace::new("dedup-stream");
    let source = format!("head\n{}\ntail\n", "中".repeat(180_000));
    assert!(source.len() > 512 * 1024);
    ws.write("src/data", &source);
    let mut args = json!({"dedup":true, "session_id":"large", "slices":[
        {"path":"src/data","start_line":1,"end_line":1}
    ]});
    assert!(read(&ws, args.clone()).text.contains("1:head"));
    assert!(read(&ws, args.clone()).text.contains("Unchanged"));
    let sub = ws.dir.join("src");
    let nested = block_on(run_read_slices(
        json!({"session_id":"large", "dedup":true,"slices":[{"path":"data","line":1,"radius":0}]}),
        &sub,
        ToolRuntimeConfig::default(),
    ));
    assert!(nested.text.contains("Unchanged"), "{}", nested.text);
    let delta = read(
        &ws,
        json!({"session_id":"large","since_rev":content_rev(&source),
        "slices":[{"path":"src/data"}]}),
    );
    assert!(
        delta.is_error && delta.text.contains("512 KiB"),
        "{}",
        delta.text
    );
    args["session_id"] = json!("other");
    assert!(read(&ws, args.clone()).text.contains("1:head"));
    args["session_id"] = json!("large");
    ws.write("src/data", &source.replace("tail", "changed"));
    assert!(read(&ws, args).text.contains("1:head"));
}

#[test]
fn since_rev_scopes_snapshots_and_guards_unchanged_and_non_function_edits() {
    let first = TempWorkspace::new("since-a");
    let second = TempWorkspace::new("since-b");
    let source = "pub fn same() -> usize { 1 }\n";
    let rev = content_rev(source);
    first.write("lib.rs", &source.replace('\n', "\r\n"));
    second.write("lib.rs", source);
    let request = json!({"slices":[{"path":"lib.rs"}],"since_rev":rev,"session_id":"alpha"});
    let missing = read(&first, request.clone());
    assert!(missing.is_error && missing.text.contains("baseline unavailable"));
    let initial = read(
        &first,
        json!({"slices":[{"path":"lib.rs","line":1}],"session_id":"alpha"}),
    );
    assert!(!initial.is_error, "{}", initial.text);
    let unchanged = read(&first, request.clone());
    assert!(unchanged.text.contains("Unchanged"), "{}", unchanged.text);
    assert!(read(&second, request.clone()).is_error);
    let mut other = request.clone();
    other["session_id"] = json!("beta");
    assert!(read(&first, other).is_error);
    first.write("lib.rs", &format!("// comment\n{source}"));
    let partial = read(&first, request);
    assert!(
        partial.text.contains("[partial]") && !partial.text.contains("Unchanged"),
        "{}",
        partial.text
    );
    assert_eq!(partial.structured_content.unwrap()["complete"], false);
}

#[test]
fn since_rev_marks_non_function_changes_alongside_function_edits() {
    let ws = TempWorkspace::new("since-mixed");
    let old = "const A: usize = 1;\nfn run() { old(); }\n";
    ws.write("lib.rs", old);
    let slices = json!([{"path":"lib.rs"}]);
    assert!(!read(&ws, json!({"slices":slices})).is_error);
    ws.write("lib.rs", "const A: usize = 2;\nfn run() { new(); }\n");
    let diff = read(&ws, json!({"slices":slices,"since_rev":content_rev(old)}));
    assert!(diff.text.contains("outside functions"), "{}", diff.text);
    assert!(diff.text.contains("+const A: usize = 2;"), "{}", diff.text);
    assert!(diff.text.contains("+fn run() { new(); }"), "{}", diff.text);
}

#[test]
fn since_rev_pages_only_changed_functions_and_rejects_stale_cursors() {
    let ws = TempWorkspace::new("since-diff");
    let source = "pub fn same() {}\npub fn gone() {}\npub fn changed() { old(); }\n";
    ws.write("lib.rs", source);
    let initial = read(
        &ws,
        json!({"slices":[{"path":"lib.rs","symbol":"same"}],"session_id":"alpha"}),
    );
    assert!(!initial.is_error, "{}", initial.text);
    let updated = format!(
        "pub fn added() {{}}\npub fn same() {{}}\npub fn changed() {{ println!(\"{}\"); }}\n",
        "汉🚀".repeat(200)
    );
    ws.write("lib.rs", &updated);
    let query =
        json!({"slices":[{"path":"lib.rs","since_rev":content_rev(source)}],"session_id":"alpha"});
    let full = read(&ws, query.clone());
    assert!(
        full.text.contains("-pub fn gone")
            && full.text.contains("+pub fn added")
            && full.text.contains("-pub fn changed")
            && !full.text.contains("fn same"),
        "{}",
        full.text
    );
    let mut next = query;
    let mut joined = String::new();
    for _ in 0..16 {
        next["max_chars"] = json!(100);
        let page = read(&ws, next.clone());
        assert!(!page.is_error, "{}", page.text);
        joined.push_str(&page.text);
        let metadata = page.structured_content.unwrap();
        if metadata["complete"] == true {
            break;
        }
        next = metadata["cursor"]["arguments"].clone();
        assert_eq!(next["session_id"], "alpha");
        let expected_dir = agyrs_core::paths::strip_windows_verbatim(
            agyrs_core::paths::canonicalize_best_effort(&ws.dir),
        );
        assert_eq!(
            std::path::Path::new(next["cwd"].as_str().unwrap()),
            expected_dir
        );
        assert_eq!(next["slices"][0]["expected_rev"], content_rev(&updated));
    }
    assert_eq!(joined, full.text);
    ws.write("lib.rs", "fn now() {}\n");
    let stale = read(&ws, next);
    assert!(stale.is_error && stale.text.contains("stale cursor"));
    for invalid in [
        json!({"slices":[{"path":"lib.rs","since_rev":"invalid"}]}),
        json!({"slices":[{"path":"lib.rs","since_rev":content_rev(source),"line":1}]}),
        json!({"slices":[{"path":"lib.rs"},{"path":"lib.rs"}],"since_rev":content_rev(source)}),
    ] {
        assert!(parse_read_slices_from_json(&invalid).is_err());
    }
}

#[test]
fn since_rev_null_is_omitted_and_top_level_since_rev_resumes_with_start_char() {
    let ws = TempWorkspace::new("since-null-and-resume");
    let original = "pub fn keep() {}\npub fn target() { old_call(); }\n";
    ws.write("lib.rs", original);

    for args in [
        json!({"slices":[{"path":"lib.rs","start_line":1}],"since_rev":null}),
        json!({"slices":[{"path":"lib.rs","start_line":1,"since_rev":null}]}),
        json!({"slices":[{"path":"lib.rs","start_line":1,"since_rev":null}],"since_rev":null}),
    ] {
        let out = read(&ws, args.clone());
        assert!(
            !out.is_error && out.text.contains("1:pub fn keep() {}"),
            "{args}: {}",
            out.text
        );
    }

    let rev_old = content_rev(original);
    let unseen = read(
        &ws,
        json!({"slices":[{"path":"lib.rs"}],"since_rev":rev_old,"session_id":"unseen-same-rev"}),
    );
    assert!(
        unseen.is_error && unseen.text.contains("baseline unavailable"),
        "{}",
        unseen.text
    );

    let seeded = read(
        &ws,
        json!({"slices":[{"path":"lib.rs","since_rev":null}],"since_rev":null,"session_id":"top-resume"}),
    );
    assert!(!seeded.is_error, "{}", seeded.text);

    let unchanged_top = read(
        &ws,
        json!({"slices":[{"path":"lib.rs","since_rev":null}],"since_rev":rev_old,"session_id":"top-resume"}),
    );
    assert!(
        !unchanged_top.is_error && unchanged_top.text.contains("Unchanged"),
        "{}",
        unchanged_top.text
    );

    let unchanged_nested = read(
        &ws,
        json!({"slices":[{"path":"lib.rs","since_rev":rev_old}],"since_rev":null,"session_id":"top-resume"}),
    );
    assert!(
        !unchanged_nested.is_error && unchanged_nested.text.contains("Unchanged"),
        "{}",
        unchanged_nested.text
    );

    let updated = format!(
        "pub fn keep() {{}}\npub fn target() {{ println!(\"{}\"); }}\n",
        "汉🚀".repeat(120)
    );
    ws.write("lib.rs", &updated);
    let rev_new = content_rev(&updated);

    let full = read(
        &ws,
        json!({"slices":[{"path":"lib.rs"}],"since_rev":rev_old,"session_id":"top-resume"}),
    );
    assert!(!full.is_error, "{}", full.text);

    let first = read(
        &ws,
        json!({"slices":[{"path":"lib.rs"}],"since_rev":rev_old,"session_id":"top-resume","max_chars":100}),
    );
    assert!(!first.is_error, "{}", first.text);
    let first_meta = first.structured_content.as_ref().unwrap();
    assert_eq!(first_meta["complete"], false, "{first_meta}");
    let next_offset = first_meta["cursor"]["arguments"]["slices"][0]["start_char"]
        .as_u64()
        .unwrap();

    let mut joined = first.text;
    let mut offset = next_offset;
    for _ in 0..16 {
        let page = read(
            &ws,
            json!({
                "slices": [{"path": "lib.rs", "expected_rev": rev_new, "start_char": offset}],
                "since_rev": rev_old,
                "session_id": "top-resume",
                "max_chars": 100
            }),
        );
        assert!(!page.is_error, "{}", page.text);
        joined.push_str(&page.text);
        let meta = page.structured_content.unwrap();
        if meta["complete"] == true {
            break;
        }
        offset = meta["cursor"]["arguments"]["slices"][0]["start_char"]
            .as_u64()
            .unwrap();
    }
    assert_eq!(joined, full.text);

    for invalid in [
        json!({"slices":[{"path":"lib.rs","since_rev":null,"expected_rev":rev_new,"start_char":10}]}),
        json!({"slices":[{"path":"lib.rs","start_char":10}],"since_rev":rev_old}),
        json!({"slices":[{"path":"lib.rs","since_rev":rev_old}],"since_rev":rev_old}),
    ] {
        assert!(parse_read_slices_from_json(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn cursor_guards_every_window_and_resumes_clipped_unicode() {
    let ws = TempWorkspace::new("read-continued");
    let long = "😀汉e".repeat(400);
    ws.write("long.txt", &format!("{long}\r\nend\r\n"));
    let mut next = json!({"slices":[{"path":"long.txt"}],"encoding":"utf-8"});
    let mut joined = String::new();
    let mut completed = false;
    for _ in 0..100 {
        next["max_chars"] = json!(350);
        let out = read(&ws, next.clone());
        assert!(!out.is_error, "{}", out.text);
        let metadata = out.structured_content.unwrap();
        if let Some(row) = out.text.lines().find_map(|row| row.strip_prefix("1:")) {
            joined.push_str(row);
        }
        if metadata["complete"] == true {
            assert!(out.text.contains("2:end"));
            assert_eq!(metadata["remaining"], 0);
            assert_eq!(metadata["cursor"], Value::Null);
            completed = true;
            break;
        }
        assert_eq!(metadata["cursor"]["tool"], "read_slices");
        let args = &metadata["cursor"]["arguments"];
        assert_eq!(args["encoding"], "utf-8");
        assert_ne!(args["slices"], next["slices"]);
        next = args.clone();
    }
    assert!(
        completed,
        "cursor pagination did not complete within 100 pages"
    );
    assert_eq!(joined, long);
    ws.write("long.txt", "changed\nchanged\n");
    let stale = read(&ws, next);
    assert!(
        stale.is_error && stale.text.contains("stale cursor"),
        "{}",
        stale.text
    );
}

#[test]
fn small_pages_reassemble_escaped_unicode_and_empty_lines_with_exact_scope() {
    let ws = TempWorkspace::new("read-small-budget");
    let lines = [
        "first".to_owned(),
        "😀中\t\"\\".repeat(140),
        String::new(),
        "end".to_owned(),
    ];
    let normalized = lines.join("\n");
    ws.write("d.txt", &lines.join("\r\n"));
    let rev = content_rev(&normalized);
    for cap in [64, 65, 96, 135, 180, 260, 410, 920] {
        let cfg = ToolRuntimeConfig::with_inline_max_bytes(1024);
        let mut next = json!({"cwd":ws.dir,"encoding":"utf-8","session_id":"reassemble",
            "slices":[{"path":"d.txt"}]});
        let mut rows = Vec::<String>::new();
        for _ in 0..=normalized.chars().count() {
            next["max_chars"] = json!(cap);
            let page = block_on(run_read_slices(next.clone(), &ws.dir, cfg));
            assert!(
                !page.is_error && page.text.chars().count() <= cap,
                "{cap}: {}",
                page.text
            );
            let clamped = agyrs_core::budget::clamp_tool_output_to_wire_bytes(
                page.clone(),
                cfg.inline_max_bytes,
            );
            assert_eq!(clamped, page, "wire fit at cap {cap}");
            for row in page.text.lines() {
                let Some((number, body)) = row.split_once(':') else {
                    continue;
                };
                let Ok(number) = number.parse::<usize>() else {
                    continue;
                };
                if number == rows.len() + 1 {
                    rows.push(String::new());
                }
                assert_eq!(number, rows.len(), "{cap}: {}", page.text);
                rows[number - 1].push_str(body);
            }
            let meta = page.structured_content.unwrap();
            if meta["complete"] == true {
                assert_eq!(meta["cursor"], Value::Null);
                break;
            }
            let args = &meta["cursor"]["arguments"];
            let expected_dir = agyrs_core::paths::strip_windows_verbatim(
                agyrs_core::paths::canonicalize_best_effort(&ws.dir),
            );
            assert_eq!(
                std::path::Path::new(args["cwd"].as_str().unwrap()),
                expected_dir
            );
            assert_eq!(args["session_id"], "reassemble");
            assert_eq!(args["encoding"], "utf-8");
            assert_eq!(args["slices"][0]["expected_rev"], rev);
            assert_ne!(args["slices"], next["slices"], "{cap}: {}", page.text);
            if let Some(start) = args["slices"][0]["start_char"].as_u64() {
                assert_eq!(args["slices"][0]["start_line"], 2);
                assert_eq!(start as usize, rows[1].chars().count());
            }
            if let Some((_, raw)) = page.text.split_once("[resume request: ") {
                let hint: Value = serde_json::from_str(raw.strip_suffix(']').unwrap()).unwrap();
                assert_eq!(hint, *args);
            }
            next = args.clone();
        }
        assert_eq!(rows, lines, "cap {cap}");
    }
}

#[test]
fn empty_first_file_reserves_the_resume_hint_and_only_advances_past_itself() {
    use agyrs_core::budget::{MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, json_string_encoded_len};

    let ws = TempWorkspace::new("read-empty-first");
    let empty = "empty-file-with-a-long-name";
    ws.write(empty, "");
    ws.write("next", "one\ntwo");
    let read_page = |chars: usize, bytes| {
        block_on(crate::run_read_slices_scoped(
            json!({"max_chars":chars,"slices":[{"path":empty},{"path":"next"}]}),
            &ws.dir,
            ToolRuntimeConfig::with_inline_max_bytes(bytes),
            "empty-first".into(),
        ))
    };
    let (page, observed) = read_page(64, 1024);
    let expected = format!("[rev:{}, 0L]\n[resume: cursor.arguments]", content_rev(""));
    assert!(!page.is_error, "{page:?}");
    assert_eq!(page.text, expected);
    assert_eq!(observed.len(), 1);
    assert!(observed[0].0.ends_with(empty));
    let meta = page.structured_content.as_ref().unwrap();
    assert_eq!(meta["complete"], false);
    assert_eq!(meta["remaining"], 2);
    let replay = &meta["cursor"]["arguments"];
    assert_eq!(replay["session_id"], "empty-first");
    assert_eq!(
        replay["slices"],
        json!([{"path":"next","start_line":1,"end_line":2,"expected_rev":content_rev("one\ntwo")}])
    );
    let next = read(&ws, replay.clone());
    assert!(next.text.ends_with("1:one\n2:two"), "{next:?}");
    assert_eq!(next.structured_content.unwrap()["complete"], true);

    let chars = expected.chars().count();
    let bytes = MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES
        + agyrs_core::continuation::overhead(meta)
        + json_string_encoded_len(&expected);
    assert_eq!(read_page(chars, bytes).0, page);
    for (cap, limit) in [(chars - 1, bytes), (chars, bytes - 1)] {
        let (error, observed) = read_page(cap, limit);
        assert!(error.is_error && error.text.contains("budget"), "{error:?}");
        assert!(error.structured_content.is_none() && observed.is_empty());
    }
}

#[test]
fn compact_empty_header_includes_the_full_resume_slice_only_when_needed() {
    let ws = TempWorkspace::new("read-empty-hint");
    let empty = "e".repeat(100);
    ws.write(&empty, "");
    ws.write("next", &"x".repeat(256));
    let page = read(
        &ws,
        json!({"max_chars":120,"slices":[{"path":empty},{"path":"next"}]}),
    );
    let meta = page.structured_content.unwrap();
    assert_eq!(
        parse_resume_slice(&page.text),
        meta["cursor"]["arguments"]["slices"][0]
    );
    let only = read(&ws, json!({"max_chars":120,"slices":[{"path":empty}]}));
    assert_eq!(only.text, format!("[rev:{}, 0L]", content_rev("")));
    assert_eq!(only.structured_content.unwrap()["complete"], true);
}

#[test]
fn oversized_mixed_cursor_retries_the_hard_limit_or_fails_without_observations() {
    let ws = TempWorkspace::new("mixed-cursor-budget");
    let source = "x".repeat(2000);
    ws.write("first", &source);
    let mut slices = vec![json!({"path":"first"})];
    slices.extend((1..=20).map(|i| json!({"path":format!("missing{i}")})));
    let args = json!({"max_chars":64,"slices":slices});
    let (error, observed) = block_on(crate::run_read_slices_scoped(
        args.clone(),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(1024),
        "mixed-budget".into(),
    ));
    assert!(
        error.is_error && error.text.contains("cursor budget"),
        "{error:?}"
    );
    assert!(error.text.contains("fewer slices") && error.text.chars().count() <= 64);
    assert!(!error.text.contains("cursor.arguments") && error.structured_content.is_none());
    assert!(observed.is_empty());

    let (page, observed) = block_on(crate::run_read_slices_with_budget(
        args,
        &ws.dir,
        ToolRuntimeConfig::default(),
        "mixed-budget".into(),
        Some(1024),
    ));
    assert!(!page.is_error && page.text.starts_with("1:x"), "{page:?}");
    let meta = page.structured_content.unwrap();
    let pending = meta["cursor"]["arguments"]["slices"].as_array().unwrap();
    assert_eq!(pending.len(), 21);
    assert!(pending[0]["start_char"].as_u64().unwrap() > 0);
    assert!(
        pending[1..]
            .iter()
            .all(|item| item["error_cursor"].is_string())
    );
    assert_eq!(observed.len(), 1);
    assert!(observed[0].0.ends_with("first"));
    assert_eq!(observed[0].1, content_rev(&source));
}

#[test]
fn mixed_cursor_keeps_error_indices_and_only_the_failing_expanded_symbol() {
    let ws = TempWorkspace::new("read-error-pages");
    let long = format!("fn first() {{ {} }}", "work();".repeat(180));
    let source = format!("{long}\n// gap\nfn last() {{}}\n");
    ws.write("a.rs", &source);
    let missing = format!("unknown_{}", "名".repeat(100));
    let args = json!({"cwd":ws.dir,"session_id":"mixed","slices":[
        {"path":"a.rs","symbols":["first",missing,"last"]},
        {"path":"absent.rs"}, {"path":"a.rs","line":99,"radius":0}
    ]});
    let whole = read(&ws, args.clone());
    assert!(!whole.is_error, "{}", whole.text);
    let mut first = args;
    first["max_chars"] = json!(1100);
    let output = read(&ws, first);
    let meta = output.structured_content.as_ref().unwrap();
    let replay = &meta["cursor"]["arguments"];
    let raw = output.text.split_once("[resume request: ").unwrap().1;
    let hint: Value = serde_json::from_str(raw.strip_suffix(']').unwrap()).unwrap();
    assert_eq!(hint, *replay);
    let items = replay["slices"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[1]["symbol"], missing);
    assert!(items[1].get("symbols").is_none());
    for (i, original) in [(1, 0), (3, 1), (4, 2)] {
        let cursor = items[i]["error_cursor"].as_str().unwrap();
        let (index, rev) = cursor.split_once(':').unwrap();
        assert_eq!(index.parse::<usize>().unwrap(), original);
        assert_eq!(rev.len(), 12);
    }
    let mut text = output
        .text
        .lines()
        .find_map(|line| line.strip_prefix("1:"))
        .unwrap()
        .to_owned();
    let mut next = replay.clone();
    let mut diagnostics = String::new();
    let mut last_count = 0;
    for _ in 0..200 {
        next["max_chars"] = json!(64);
        let part = read(&ws, next.clone());
        assert!(!part.is_error, "{}", part.text);
        let meta = part.structured_content.as_ref().unwrap();
        let body = part
            .text
            .rsplit_once('\n')
            .filter(|(_, note)| note.ends_with("[resume: cursor.arguments]"))
            .map_or(part.text.as_str(), |(body, _)| body);
        if next["slices"][0]["error_cursor"].is_string() {
            diagnostics.push_str(body);
        } else {
            for line in body.lines() {
                if let Some(content) = line.strip_prefix("1:") {
                    text.push_str(content);
                }
                if line == "3:fn last() {}" {
                    last_count += 1;
                }
                assert!(!line.contains("// gap"));
            }
        }
        if meta["complete"] == true {
            break;
        }
        assert_ne!(next["slices"], meta["cursor"]["arguments"]["slices"]);
        next = meta["cursor"]["arguments"].clone();
    }
    assert_eq!(text, long);
    assert_eq!(last_count, 1);
    let expected: Vec<_> = whole
        .text
        .split("\n\n")
        .filter(|part| part.starts_with("[slices["))
        .collect();
    assert_eq!(expected.len(), 3, "{}", whole.text);
    assert_eq!(diagnostics, expected.concat());
    ws.write("absent.rs", "now present");
    let stale = read(&ws, replay.clone());
    assert!(
        stale.is_error && stale.text.contains("stale cursor"),
        "{}",
        stale.text
    );
}

fn parse_resume_slice(text: &str) -> Value {
    let (_, rest) = text
        .rsplit_once("[resume slice: ")
        .unwrap_or_else(|| panic!("expected [resume slice: ...] in:\n{text}"));
    let line = rest.lines().next().unwrap_or(rest).trim_end();
    let raw = line
        .strip_suffix(']')
        .unwrap_or_else(|| panic!("missing closing ']' in:\n{text}"));
    serde_json::from_str(raw)
        .unwrap_or_else(|e| panic!("invalid resume slice JSON ({e}) in:\n{text}"))
}

#[test]
fn adjacent_and_overlapping_continuations_keep_independent_unicode_offsets() {
    let ws = TempWorkspace::new("read-offsets");
    let source = "first\n甲乙丙丁\nlast\n";
    ws.write("a", source);
    let rev = content_rev(source);
    let slice = |offset| {
        json!({"path":"a", "start_line":2, "end_line":2,
        "start_char":offset, "expected_rev":rev})
    };
    let mixed = read(
        &ws,
        json!({"slices":[
            {"path":"a", "start_line":1, "end_line":3}, slice(2), {"path":"a", "start_line":3, "end_line":3}
        ]}),
    );
    assert_eq!(mixed.text.matches("3:last").count(), 1, "{}", mixed.text);
    assert!(mixed.text.contains("2:丙丁"), "{}", mixed.text);
    for end in [1, 3] {
        let first = json!({"path":"a", "start_line":1, "end_line":end});
        let out = read(&ws, json!({"slices":[first, slice(1), slice(3)]}));
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains("2:乙丙丁") && out.text.contains("2:丁"),
            "{}",
            out.text
        );
        let err = read(&ws, json!({"slices":[first, slice(5), slice(1)]}));
        assert!(
            err.is_error && err.text.contains("start_char outside line"),
            "{}",
            err.text
        );
    }
}

#[test]
fn mixed_ranges_merge_gap_lines_and_keep_original_priority() {
    let ws = TempWorkspace::new("read-mixed");
    ws.write(
        "a",
        "one\r\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten",
    );
    ws.write("b", "first\nsecond");
    let out = read(
        &ws,
        json!({"slices":[
        {"path":"a","line":9,"radius":0},{"path":"b","line":2,"radius":0},
        {"path":"./a","start_line":1,"end_line":1},{"path":"a","line":4,"radius":0}]}),
    );
    assert!(!out.is_error, "{}", out.text);
    let expected_rev = content_rev("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten");
    assert!(
        out.text
            .contains(&format!("== a [rev:{expected_rev}, 10L] ==")),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("L1-L4 (L1-L1, around L4)"),
        "{}",
        out.text
    );
    assert!(out.text.contains(" 3 | three\n>4 | four"), "{}", out.text);
    assert!(out.text.find(">9 | nine") < out.text.find(">2 | second"));
    assert!(out.text.find(">2 | second") < out.text.find(" 1 | one"));
}

#[test]
fn revision_is_identical_for_bom_crlf_utf16_and_gb18030() {
    let ws = TempWorkspace::new("read-encoding");
    let body = "你好\r\n終\n";
    for (i, encoding) in [
        DetectedEncoding::Utf8,
        DetectedEncoding::Utf16Le,
        DetectedEncoding::Utf16Be,
        DetectedEncoding::Gb18030,
    ]
    .into_iter()
    .enumerate()
    {
        let path = format!("file{i}.txt");
        ws.write_bytes(
            &path,
            &encode_text_buffer(body, encoding, encoding != DetectedEncoding::Gb18030),
        );
        let out = read(&ws, json!({"slices":[{"path":path,"line":2}]}));
        assert!(
            !out.is_error
                && out.text.contains(&content_rev("你好\n終\n"))
                && out.text.contains(">2 | 終"),
            "{}",
            out.text
        );
    }
}

#[test]
fn path_only_read_and_start_line_resume_preserve_every_numbered_line() {
    let ws = TempWorkspace::new("read-pages");
    let rows: Vec<_> = (1..=75)
        .map(|n| {
            if n % 5 == 0 {
                String::new()
            } else {
                format!("  你好: {n}")
            }
        })
        .collect();
    ws.write("source.txt", &rows.join("\r\n"));
    let mut start = 1;
    loop {
        let mut slice = json!({"path":"source.txt"});
        if start != 1 {
            slice["start_line"] = json!(start);
        }
        let out = read(&ws, json!({"slices":[slice], "max_chars":230}));
        assert!(
            !out.is_error && out.text.chars().count() <= 230,
            "{}",
            out.text
        );
        let mut lines = out.text.lines();
        let header = lines.next().expect("file header");
        assert!(header.contains("source.txt") && header.contains(&content_rev(&rows.join("\n"))));
        let mut next = start;
        for row in lines {
            if row.starts_with('[') {
                let resume = parse_resume_slice(row);
                assert_eq!(
                    resume,
                    json!({"path": "source.txt", "start_line": next, "end_line": rows.len() - 1,
                        "expected_rev":content_rev(&rows.join("\n"))}),
                    "{row}"
                );
                break;
            }
            assert_eq!(row, format!("{next}:{}", rows[next - 1]));
            next += 1;
        }
        assert!(next > start, "{}", out.text);
        if !out.text.contains("[resume slice: ") {
            // A final newline terminates the preceding line, without creating another.
            assert_eq!(next - 1, rows.len() - 1);
            break;
        }
        start = next;
    }
    ws.write("empty", "");
    let empty = read(&ws, json!({"slices":[{"path":"empty"}]}));
    assert_eq!(empty.text, format!("empty [rev:{}, 0L]", content_rev("")));
}

#[test]
fn rust_candidates_include_attached_conditions_and_selectable_ranges() {
    let ws = TempWorkspace::new("read-ambiguous-cfg");
    ws.write("x.rs", "#[inline]\n#[allow(unused)]\n#[cfg(any(\n    windows, target_os = \"linux\"\n))]\nfn main() { }\n\n#[cfg(not(windows))]\nfn main() {}\n");
    let out = read(&ws, json!({"slices":[{"path":"x.rs","symbol":"main"}]}));
    assert!(
        out.is_error
            && out
                .text
                .contains("L1-L6  fn main  #[cfg(any(windows, target_os = \"linux\"))]")
            && out.text.contains("L8-L9  fn main  #[cfg(not(windows))]"),
        "{}",
        out.text
    );
    let selected = read(
        &ws,
        json!({"slices":[{"path":"x.rs","start_line":8,"end_line":9}]}),
    );
    assert!(
        selected
            .text
            .ends_with("8:#[cfg(not(windows))]\n9:fn main() {}"),
        "{}",
        selected.text
    );
}

#[test]
fn all_matching_methods_include_their_enclosing_impl_conditions() {
    let ws = TempWorkspace::new("read-impl-conditions");
    let source: String = (1..=13)
        .map(|n| format!("#[cfg(feature = \"v{n}\")]\nimpl Client {{\n    fn new() {{}}\n}}\n"))
        .collect();
    ws.write("client.rs", &source);
    let out = read(
        &ws,
        json!({"slices":[{"path":"client.rs","symbol":"Client::new"}]}),
    );
    assert!(out.is_error && out.text.contains("13 matches"));
    for n in 1..=13 {
        let line = n * 4 - 1;
        assert!(
            out.text.contains(&format!(
                "L{line}-L{line}  fn Client::new  #[cfg(feature = \"v{n}\")]"
            )),
            "{}",
            out.text
        );
    }
}

#[test]
fn qualified_symbol_selects_body_and_context() {
    let ws = TempWorkspace::new("read-symbol");
    ws.write("x.ts","class A {\n  foo() {\n    return 1;\n  }\n}\nclass B {\n  foo() {\n    return 2;\n  }\n}\n");
    for symbol in ["B::foo", "B.foo"] {
        let out = read(
            &ws,
            json!({"slices":[{"path":"x.ts","symbol":symbol,"context_lines":1}]}),
        );
        assert!(
            !out.is_error
                && out.text.contains("return 2")
                && out.text.contains("class B")
                && !out.text.contains("return 1"),
            "{}",
            out.text
        );
    }
    let out = read(&ws, json!({"slices":[{"path":"x.ts","symbol":"foo"}]}));
    assert!(
        out.is_error
            && out.text.contains("L2-L4  method A::foo")
            && out.text.contains("L7-L9  method B::foo"),
        "{}",
        out.text
    );
}

#[test]
fn cold_stream_validates_entire_file_and_hashes_across_chunk_boundaries() {
    let ws = TempWorkspace::new("read-stream");
    let normalized = format!("{}\n{}\nlast\n", "x".repeat(32767), "字".repeat(750_000));
    let raw = normalized.replacen('\n', "\r\n", 1);
    ws.write("large.txt", &raw);
    let out = read(
        &ws,
        json!({"slices":[{"path":"large.txt","line":3,"radius":0}]}),
    );
    assert!(
        !out.is_error
            && out.text.contains(&content_rev(&normalized))
            && out.text.contains(">3 | last"),
        "{}",
        out.text
    );
    ws.write("large.txt", &format!("{raw}\0"));
    let bad = read(
        &ws,
        json!({"slices":[{"path":"large.txt","start_line":1,"end_line":1}]}),
    );
    assert!(bad.is_error && bad.text.contains("NUL"));
}

#[test]
fn truncation_is_line_aligned_and_matches_resume_position() {
    let ws = TempWorkspace::new("read-limit");
    let source = (1..60)
        .map(|n| format!("abc-你好-{n}\n"))
        .collect::<String>();
    ws.write("long", &source);
    let out = read(
        &ws,
        json!({"slices":[{"path":"long","start_line":1,"end_line":99}],"max_chars":300}),
    );
    assert!(
        !out.is_error && out.text.chars().count() <= 300,
        "{}",
        out.text
    );
    let resume = parse_resume_slice(&out.text);
    assert_eq!(resume["path"], "long");
    assert_eq!(resume["end_line"], 59);
    let next = resume["start_line"].as_u64().expect("start_line") as usize;
    assert!(next > 1 && next < 60);
    assert!(out.text.contains(&format!(":abc-你好-{}\n", next - 1)));
    assert!(!out.text.contains(&format!(":abc-你好-{next}\n")));
}

#[test]
fn oversized_first_line_resumes_at_the_first_unread_unicode_scalar() {
    let ws = TempWorkspace::new("read-long-line");
    let source = format!("{}\nend", "字".repeat(32_000));
    ws.write("min.js", &source);
    // A 400-byte envelope cannot hold the guarded cursor and the first character.
    let too_small = block_on(run_read_slices(
        json!({"slices":[{"path":"min.js","start_line":1,"end_line":2}],"max_chars":1000}),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(400),
    ));
    assert!(
        too_small.is_error && too_small.text.contains("cursor budget"),
        "{too_small:?}"
    );
    assert!(too_small.text.len() <= 400 && !too_small.text.contains("cursor.arguments"));
    for (bytes, chars) in [(1_024, 1_000), (4_000, 180)] {
        let out = block_on(run_read_slices(
            json!({"slices":[{"path":"min.js","start_line":1,"end_line":2}],"max_chars":chars}),
            &ws.dir,
            ToolRuntimeConfig::with_inline_max_bytes(bytes),
        ));
        assert!(!out.is_error && out.text.len() <= bytes && out.text.chars().count() <= chars);
        assert!(
            out.text.contains("1:字") && out.text.contains(&content_rev(&source)),
            "{}",
            out.text
        );
        assert!(out.text.contains("budget"), "{}", out.text);
        let shown = out
            .text
            .lines()
            .find_map(|line| line.strip_prefix("1:"))
            .unwrap()
            .chars()
            .count();
        assert!(shown > 0 && shown < 32_000);
        assert_eq!(
            parse_resume_slice(&out.text),
            json!({"path": "min.js", "start_line": 1, "end_line": 2,
                "expected_rev":content_rev(&source), "start_char":shown}),
            "{}",
            out.text
        );
    }
    let last = read(
        &ws,
        json!({"slices":[{"path":"min.js","line":1,"radius":0}]}),
    );
    assert!(
        last.text.contains(">1 | 字")
            && last.text.contains("budget")
            && parse_resume_slice(&last.text)
                == last.structured_content.as_ref().unwrap()["cursor"]["arguments"]["slices"][0],
        "{}",
        last.text
    );
    let next_slice = parse_resume_slice(&last.text);
    assert_eq!(next_slice["start_line"], 1);
    assert_eq!(next_slice["end_line"], 1);
    assert!(next_slice["start_char"].as_u64().unwrap() > 0);
    let next = read(
        &ws,
        json!({"slices":[{"path":"min.js","start_line":2,"end_line":2}]}),
    );
    assert!(next.text.contains("2:end"), "{}", next.text);
}

#[test]
fn clipped_first_slice_preserves_later_content_and_tiny_budget_avoids_a_retry_loop() {
    let ws = TempWorkspace::new("read-long-first-file");
    ws.write("first", &"x".repeat(32_000));
    ws.write("second", "small");
    let slices = json!([{"path":"first","line":1},{"path":"second","line":1}]);
    let out = read(&ws, json!({"slices":slices,"max_chars":200}));
    assert!(
        out.text.contains("1 | x") && out.text.contains("1 | small"),
        "{}",
        out.text
    );
    let tiny = read(&ws, json!({"slices":slices,"max_chars":20}));
    assert!(
        tiny.is_error
            && tiny.text.contains("budget")
            && !tiny.text.contains("[resume slice:")
            && !tiny.text.contains("start_line")
            && tiny.text.chars().count() <= 20,
        "{}",
        tiny.text
    );
}

#[test]
fn cached_lossy_text_cannot_supply_an_edit_revision() {
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::Arc;
    let ws = TempWorkspace::new("lossy-cache");
    ws.write_bytes("bad.rs", b"abc\xff");
    let path = agyrs_core::paths::canonicalize_best_effort(&ws.dir.join("bad.rs"));
    let engine = WorkspaceEngine::global();
    engine.ast_cache().put_outline_canonical(
        &path,
        FileFingerprint::from_path(&path).expect("fingerprint"),
        Arc::from("abc\u{fffd}"),
        Arc::from([]),
    );
    let cfg = ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..ToolRuntimeConfig::default()
    };
    let out = block_on(run_read_slices(
        json!({"slices":[{"path":"bad.rs","line":1}]}),
        &ws.dir,
        cfg,
    ));
    assert!(out.is_error, "{}", out.text);
}

#[test]
fn invalid_selector_combinations_and_bounds_fail_clearly() {
    assert!(
        parse_read_slices_from_json(
            &json!({"slices":[{"path":"a","symbol":"f","context_lines":200}]})
        )
        .is_ok()
    );
    assert!(
        parse_read_slices_from_json(&json!({"slices":[{"path":"a","line":1,"radius":200}]}))
            .is_ok()
    );
    for (selector, field) in [
        (json!({"path":"a","line":1,"radius":201}), "radius"),
        (
            json!({"path":"a","symbol":"f","context_lines":201}),
            "context_lines",
        ),
    ] {
        let error = parse_read_slices_from_json(&json!({"slices":[selector]}))
            .expect_err("oversized selector");
        for part in ["slices[0]", field, "201", "0..=200", "omit"] {
            assert!(error.text.contains(part), "{}", error.text);
        }
    }
    for item in [
        json!({"line":1,"symbol":"f"}),
        json!({"start_line":0}),
        json!({"end_line":2}),
        json!({"radius":1}),
        json!({"start_line":2,"symbol":"f"}),
        json!({"line":0}),
        json!({"line":2,"context_lines":3}),
        json!({"start_line":2,"end_line":1}),
    ] {
        let mut item = item;
        item["path"] = json!("a");
        let error =
            parse_read_slices_from_json(&json!({"slices":[item]})).expect_err("invalid selector");
        assert!(error.text.contains("slices[0]"), "{}", error.text);
    }
}

#[test]
fn null_optional_fields_are_treated_as_omitted() {
    let ws = TempWorkspace::new("read-null-fields");
    ws.write("a.rs", "fn alpha() {\n    1\n}\nfn beta() {\n    2\n}\n");

    let from_line = read(
        &ws,
        json!({
            "slices": [{
                "path": "a.rs",
                "start_line": 4,
                "end_line": null,
                "line": null,
                "radius": null,
                "symbol": null,
                "context_lines": null
            }],
            "encoding": null,
            "max_chars": null
        }),
    );
    assert!(
        !from_line.is_error
            && from_line.text.contains("4:fn beta() {")
            && from_line.text.contains("6:}")
            && !from_line.text.contains("alpha"),
        "{}",
        from_line.text
    );

    let by_symbol = read(
        &ws,
        json!({
            "slices": [{
                "path": "a.rs",
                "symbol": "alpha",
                "symbols": null,
                "start_line": null,
                "end_line": null,
                "line": null,
                "radius": null,
                "context_lines": null
            }],
            "encoding": null,
            "max_chars": null
        }),
    );
    assert!(
        !by_symbol.is_error
            && by_symbol.text.contains("1:fn alpha() {")
            && !by_symbol.text.contains("beta"),
        "{}",
        by_symbol.text
    );

    let by_symbols = read(
        &ws,
        json!({"slices":[{"path":"a.rs","symbol":null,"symbols":["beta"]}]}),
    );
    assert!(
        !by_symbols.is_error
            && by_symbols.text.contains("4:fn beta() {")
            && !by_symbols.text.contains("alpha"),
        "{}",
        by_symbols.text
    );

    let around = read(
        &ws,
        json!({
            "slices": [{
                "path": "a.rs",
                "line": 2,
                "radius": null,
                "start_line": null,
                "end_line": null,
                "symbol": null,
                "context_lines": null
            }]
        }),
    );
    assert!(
        !around.is_error && around.text.contains(">2 |     1"),
        "{}",
        around.text
    );

    let path_only = read(
        &ws,
        json!({
            "slices": [{
                "path": "a.rs",
                "start_line": null,
                "end_line": null,
                "line": null,
                "radius": null,
                "symbol": null,
                "context_lines": null
            }]
        }),
    );
    assert!(
        !path_only.is_error
            && path_only.text.contains("1:fn alpha() {")
            && path_only.text.contains("6:}"),
        "{}",
        path_only.text
    );

    for invalid in [
        json!({"slices":[{"path":"a.rs"}],"max_chars":"10"}),
        json!({"slices":[{"path":"a.rs"}],"encoding":123}),
        json!({"slices":[{"path":"a.rs","symbol":123}]}),
        json!({"slices":[{"path":"a.rs","symbol":"alpha","symbols":["beta"]}]}),
        json!({"slices":[{"path":"a.rs","symbol":null,"symbols":[]}]}),
        json!({"slices":[{"path":"a.rs","symbol":null,"symbols":[null]}]}),
    ] {
        assert!(parse_read_slices_from_json(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn multi_slice_first_line_overflow_never_prints_l0_or_empty_header() {
    let ws = TempWorkspace::new("read-no-l0");
    ws.write("a.rs", "a1\na2\na3\n");
    let b_body: String = (1..=55).map(|n| format!("line-{n:02}\n")).collect();
    ws.write("b.rs", &b_body);

    let slices_l1 = json!([
        {"path": "a.rs", "start_line": 1, "end_line": 3},
        {"path": "b.rs", "start_line": 1, "end_line": 5}
    ]);
    let out_l1 = read(&ws, json!({"slices": slices_l1, "max_chars": 132}));
    assert!(
        !out_l1.is_error && out_l1.text.chars().count() <= 132,
        "{}",
        out_l1.text
    );
    assert!(
        out_l1.text.contains("3:a3")
            && out_l1.text.contains("[slices[1]: L1-L5]")
            && out_l1.structured_content.as_ref().unwrap()["cursor"]["arguments"]["slices"]
                == json!([{"path":"b.rs","start_line":1,"end_line":5,"expected_rev":content_rev(&b_body)}])
            && !out_l1.text.contains("== b.rs")
            && !out_l1.text.contains("--- L1-L5")
            && !out_l1.text.contains("truncated at L0"),
        "{}",
        out_l1.text
    );

    let slices_l50 = json!([
        {"path": "a.rs", "start_line": 1, "end_line": 3},
        {"path": "b.rs", "start_line": 50, "end_line": 55}
    ]);
    let out_l50 = read(&ws, json!({"slices": slices_l50, "max_chars": 136}));
    assert!(
        !out_l50.is_error && out_l50.text.chars().count() <= 136,
        "{}",
        out_l50.text
    );
    assert!(
        out_l50.text.contains("3:a3")
            && out_l50.text.contains("[slices[1]: L50-L55]")
            && out_l50.structured_content.as_ref().unwrap()["cursor"]["arguments"]["slices"]
                == json!([{"path":"b.rs","start_line":50,"end_line":55,"expected_rev":content_rev(&b_body)}])
            && !out_l50.text.contains("== b.rs")
            && !out_l50.text.contains("--- L50-L55")
            && !out_l50.text.contains("truncated at L49"),
        "{}",
        out_l50.text
    );

    for cap in (80..=210).step_by(5) {
        let res_l1 = read(&ws, json!({"slices": slices_l1, "max_chars": cap}));
        assert!(
            !res_l1.is_error && res_l1.text.chars().count() <= cap,
            "cap={cap}:\n{}",
            res_l1.text
        );
        assert!(
            !res_l1.text.contains("truncated at L0"),
            "cap={cap}:\n{}",
            res_l1.text
        );
        if res_l1.text.contains("== b.rs") {
            assert!(
                res_l1.text.contains("\n1:line-01"),
                "dangling b.rs header at cap={cap}:\n{}",
                res_l1.text
            );
        }

        let res_l50 = read(&ws, json!({"slices": slices_l50, "max_chars": cap}));
        assert!(
            !res_l50.is_error && res_l50.text.chars().count() <= cap,
            "cap={cap}:\n{}",
            res_l50.text
        );
        assert!(
            !res_l50.text.contains("truncated at L49"),
            "cap={cap}:\n{}",
            res_l50.text
        );
        if res_l50.text.contains("== b.rs") {
            assert!(
                res_l50.text.contains("\n50:line-50"),
                "dangling b.rs header at cap={cap}:\n{}",
                res_l50.text
            );
        }
    }
}

#[test]
fn truncated_symbol_returns_a_replayable_slice_for_its_remaining_lines() {
    let ws = TempWorkspace::new("read-symbol-resume");
    let body = (1..=30)
        .map(|n| format!("    work({n});\n"))
        .collect::<String>();
    ws.write(
        "a.rs",
        &format!("fn example() {{\n{body}}}\nfn unrelated() {{}}\n"),
    );
    let first = read(
        &ws,
        json!({"slices":[{"path":"a.rs","symbol":"example"}],"max_chars":220}),
    );
    let (before, hint) = first
        .text
        .split_once("[resume slice: ")
        .expect("resume hint");
    let slice: serde_json::Value =
        serde_json::from_str(hint.trim().strip_suffix(']').unwrap()).unwrap();
    let last_line: usize = before
        .lines()
        .filter_map(|row| {
            row.split_once(':')
                .and_then(|(n, _)| n.parse::<usize>().ok())
        })
        .next_back()
        .expect("last emitted source line");
    assert_eq!(
        slice,
        json!({"path":"a.rs","start_line":last_line + 1,"end_line":32,
            "expected_rev":content_rev(&format!("fn example() {{\n{body}}}\nfn unrelated() {{}}\n"))})
    );
    let rest = read(&ws, json!({"slices":[slice]}));
    assert!(
        !rest.is_error && rest.text.contains("32:}") && !rest.text.contains("unrelated"),
        "{}",
        rest.text
    );
}
#[test]
fn replaying_an_explicit_encoding_preserves_ambiguous_bytes_across_pages() {
    let ws = TempWorkspace::new("encoded-resume");
    // C3 A9 is both UTF-8 é and GB18030 茅.
    let body = "    // é\n".repeat(80);
    ws.write(
        "a.rs",
        &format!("fn example() {{\n{body}}}\nfn unrelated() {{}}\n"),
    );
    for slice in [
        json!({"path":"a.rs","symbol":"example"}),
        json!({"path":"a.rs","start_line":1,"end_line":82}),
    ] {
        let args = json!({"slices":[slice],"encoding":"gb18030"});
        let whole = read(&ws, args.clone());
        let mut paged = args;
        paged["max_chars"] = json!(450);
        let first = read(&ws, paged);
        let (before, hint) = first
            .text
            .split_once("[resume request: ")
            .expect("request hint");
        let request: Value =
            serde_json::from_str(hint.trim_end().strip_suffix(']').unwrap()).unwrap();
        assert_eq!(request["encoding"], "gb18030");
        assert!(std::path::Path::new(request["slices"][0]["path"].as_str().unwrap()).is_absolute());
        let rest = read(&ws, request);
        assert!(
            before.contains('茅') && rest.text.contains('茅'),
            "{before}\n{}",
            rest.text
        );
        let rows = |text: &str| {
            text.lines()
                .filter(|row| {
                    row.split_once(':')
                        .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let mut combined = rows(before);
        combined.extend(rows(&rest.text));
        assert_eq!(combined, rows(&whole.text));
    }
}
#[test]
fn tight_encoded_continuation_keeps_the_window_and_top_level_encoding() {
    let ws = TempWorkspace::new("compact-encoded-resume");
    ws.write("s.txt", &format!("{}\né\nthird", "é".repeat(600)));
    let result = read(
        &ws,
        json!({"slices":[{"path":"s.txt","start_line":1,"end_line":3}],
        "encoding":"gb18030","max_chars":180}),
    );
    let shown = result
        .text
        .lines()
        .find_map(|line| line.strip_prefix("1:"))
        .unwrap()
        .chars()
        .count();
    let metadata = result.structured_content.as_ref().unwrap();
    assert_eq!(
        metadata["cursor"]["arguments"]["slices"][0]["start_char"],
        shown
    );
    assert_eq!(metadata["cursor"]["arguments"]["encoding"], "gb18030");
    assert!(
        result.text.contains(&format!(
            "slices[0]: L1-L3; start_char={shown}; top-level encoding=gb18030"
        )),
        "{}",
        result.text
    );
    assert!(result.text.chars().count() <= 180);
}
#[test]
fn multi_slice_truncation_keeps_short_later_slices_and_exact_resume_hints() {
    let ws = TempWorkspace::new("read-remaining-slices");
    let a_long: String = (1..=30)
        .map(|n| format!("alpha-line-{n:02}-{}\n", "x".repeat(28)))
        .collect();
    ws.write("a.rs", &a_long);
    ws.write("b.rs", "beta-1\nbeta-2\n");
    ws.write("c.rs", "gamma-1\ngamma-2\n");

    let slices = json!([
        {"path": "a.rs", "start_line": 1, "end_line": 30},
        {"path": "b.rs", "start_line": 1, "end_line": 2},
        {"path": "c.rs", "start_line": 1, "end_line": 2}
    ]);
    let read_page = |max_chars: usize| {
        block_on(crate::run_read_slices_scoped(
            json!({"slices":slices,"max_chars":max_chars}),
            &ws.dir,
            ToolRuntimeConfig::default(),
            "default".into(),
        ))
    };
    let (mid, observed) = read_page(270);
    assert_eq!(observed.len(), 3);
    assert!(observed.iter().any(|(path, _)| path.ends_with("a.rs")));
    assert!(
        !mid.is_error && mid.text.chars().count() <= 270,
        "{}",
        mid.text
    );
    assert!(
        parse_resume_slice(&mid.text)
            == json!({"path":"a.rs","start_line":2,"end_line":30,"expected_rev":content_rev(&a_long)})
            && mid.text.contains("1:alpha-line-01-")
            && mid.text.contains("2:beta-2")
            && mid.text.contains("2:gamma-2"),
        "{}",
        mid.text
    );

    let (tight, observed) = read_page(245);
    assert_eq!(observed.len(), 2);
    assert!(observed.iter().any(|(path, _)| path.ends_with("b.rs")));
    assert!(observed.iter().any(|(path, _)| path.ends_with("c.rs")));
    assert!(
        !tight.is_error && tight.text.chars().count() <= 245,
        "{}",
        tight.text
    );
    assert!(
        parse_resume_slice(&tight.text)
            == json!({"path":"a.rs","start_line":1,"end_line":30,"expected_rev":content_rev(&a_long)})
            && tight.text.contains("2:beta-2")
            && tight.text.contains("2:gamma-2"),
        "{}",
        tight.text
    );

    ws.write("a.rs", "a1\na2\n");
    ws.write("b.rs", &format!("{}\n", "b".repeat(40)));
    ws.write("c.rs", "c1\n");
    let omit_mid = read(
        &ws,
        json!({
            "slices": [
                {"path": "a.rs", "start_line": 1, "end_line": 2},
                {"path": "b.rs", "start_line": 1, "end_line": 1},
                {"path": "c.rs", "start_line": 1, "end_line": 1}
            ],
            "max_chars": 155
        }),
    );
    assert!(
        !omit_mid.is_error && omit_mid.text.chars().count() <= 155,
        "{}",
        omit_mid.text
    );
    assert!(
        omit_mid.text.contains("2:a2")
            && omit_mid.text.contains("[slices[1]: L1-L1]")
            && omit_mid.structured_content.as_ref().unwrap()["cursor"]["arguments"]["slices"]
                == json!([{"path":"b.rs","start_line":1,"end_line":1,"expected_rev":content_rev(&format!("{}\n", "b".repeat(40)))}])
            && omit_mid.text.contains("1:c1"),
        "{}",
        omit_mid.text
    );
}

#[test]
fn multi_slice_isolates_per_slice_errors_while_preserving_valid_slices() {
    let ws = TempWorkspace::new("read-error-isolation");
    ws.write("ok1.rs", "fn first() {}\nfn second() {}\n");
    ws.write("ok2.rs", "fn third() {}\n");
    ws.write_bytes("bin.dat", b"abc\0def");

    let mixed = read(
        &ws,
        json!({
            "slices": [
                {"path": "ok1.rs", "start_line": 1, "end_line": 2},
                {"path": "missing.rs", "start_line": 1},
                {"path": "bin.dat", "start_line": 1},
                {"path": "ok2.rs", "start_line": 1, "end_line": 1}
            ]
        }),
    );
    assert!(!mixed.is_error, "{}", mixed.text);
    assert!(
        mixed.text.contains(&format!(
            "== ok1.rs [rev:{}, 2L] ==",
            content_rev("fn first() {}\nfn second() {}\n")
        )) && mixed.text.contains(&format!(
            "== ok2.rs [rev:{}, 1L] ==",
            content_rev("fn third() {}\n")
        )) && mixed.text.contains("== missing.rs ==\nERROR:")
            && mixed
                .text
                .contains("== bin.dat ==\nERROR: binary file contains NUL"),
        "{}",
        mixed.text
    );
    let p_ok1 = mixed.text.find("== ok1.rs").expect("ok1");
    let p_missing = mixed.text.find("== missing.rs ==").expect("missing");
    let p_bin = mixed.text.find("== bin.dat ==").expect("bin");
    let p_ok2 = mixed.text.find("== ok2.rs").expect("ok2");
    assert!(p_ok1 < p_missing && p_missing < p_bin && p_bin < p_ok2);

    ws.write("app.rs", "fn keep() {\n    1\n}\nfn tail() {}\n");
    let same_file = read(
        &ws,
        json!({
            "slices": [
                {"path": "app.rs", "symbol": "gone"},
                {"path": "app.rs", "start_line": 1},
                {"path": "app.rs", "line": 99, "radius": 0}
            ]
        }),
    );
    assert!(!same_file.is_error, "{}", same_file.text);
    assert!(
        same_file
            .text
            .contains("== app.rs ==\nERROR: symbol 'gone' was not found")
            && same_file.text.contains(&format!(
                "== app.rs [rev:{}, 4L] ==",
                content_rev("fn keep() {\n    1\n}\nfn tail() {}\n")
            ))
            && same_file.text.contains("1:fn keep() {")
            && same_file
                .text
                .contains("== app.rs ==\nERROR: line 99 is outside a 4-line file"),
        "{}",
        same_file.text
    );

    let all_failed = read(
        &ws,
        json!({
            "slices": [
                {"path": "missing1.rs", "start_line": 1},
                {"path": "missing2.rs", "start_line": 1}
            ]
        }),
    );
    assert!(
        all_failed.is_error
            && all_failed.text.contains("missing1.rs")
            && all_failed.text.contains("missing2.rs")
            && all_failed.text.contains("Path does not exist:")
            && !all_failed.text.contains("os error"),
        "{}",
        all_failed.text
    );

    let mut error_first = json!({
        "slices": [
            {"path": "missing.rs", "start_line": 1},
            {"path": "ok2.rs", "start_line": 1, "end_line": 1}
        ],
        "max_chars": 25
    });
    let tiny = read(&ws, error_first.clone());
    assert!(tiny.is_error && tiny.text.contains("budget") && tiny.text.chars().count() <= 25);

    error_first["max_chars"] = json!(64);
    let (page, observed) = block_on(crate::run_read_slices_scoped(
        error_first,
        &ws.dir,
        ToolRuntimeConfig::default(),
        "error-first".into(),
    ));
    assert!(
        !page.is_error && page.text.starts_with("[slices[0]]"),
        "{page:?}"
    );
    assert!(observed.is_empty(), "diagnostic-only page: {observed:?}");
    let replay = page.structured_content.unwrap()["cursor"]["arguments"].clone();
    assert_eq!(replay["slices"][1]["path"], "ok2.rs");
    assert!(read(&ws, replay).text.contains("fn third() {}"));
}

#[test]
fn ambiguous_symbol_candidates_show_kind_and_full_ancestor_chain() {
    let ws = TempWorkspace::new("read-ambiguous-kind-ancestors");
    ws.write(
        "cfg.rs",
        "struct Config {\n    x: i32,\n}\n\nimpl Config {\n    fn get(&self) -> i32 { self.x }\n}\n",
    );
    let kind_out = read(&ws, json!({"slices":[{"path":"cfg.rs","symbol":"Config"}]}));
    assert!(
        kind_out.is_error
            && kind_out.text.contains("L1-L3  struct Config")
            && kind_out.text.contains("L5-L7  impl Config"),
        "{}",
        kind_out.text
    );

    ws.write(
        "nested.rs",
        "mod alpha {\n    impl Client {\n        fn run() {}\n    }\n}\n\nmod beta {\n    impl Client {\n        fn run() {}\n    }\n}\n",
    );
    let nested_out = read(
        &ws,
        json!({"slices":[{"path":"nested.rs","symbol":"Client::run"}]}),
    );
    assert!(
        nested_out.is_error
            && nested_out.text.contains("L3-L3  fn alpha::Client::run")
            && nested_out.text.contains("L9-L9  fn beta::Client::run"),
        "{}",
        nested_out.text
    );
}

#[test]
fn out_of_range_around_never_starves_or_bridges_valid_slices_in_same_file() {
    let ws = TempWorkspace::new("read-oob-around-rescan");
    let huge_line = "x".repeat(40_000);
    let mut lines = Vec::new();
    for i in 1..=10 {
        if i == 7 {
            lines.push(huge_line.clone());
        } else {
            lines.push(format!("line_{i}_marker"));
        }
    }
    ws.write("f.txt", &format!("{}\n", lines.join("\n")));

    // 1. Out-of-range around (line 12, radius 5 -> start 7) merges with L10 and hits the 40 KiB
    // line 7 byte cap during pass 1; rescan must still recover L10 cleanly and report L12 error.
    let starved = read(
        &ws,
        json!({
            "slices": [
                {"path": "f.txt", "start_line": 10, "end_line": 10},
                {"path": "f.txt", "line": 12, "radius": 5}
            ]
        }),
    );
    assert!(
        !starved.is_error
            && starved.text.contains("10:line_10_marker")
            && starved
                .text
                .contains("ERROR: line 12 is outside a 10-line file"),
        "{}",
        starved.text
    );

    // 2. Out-of-range around (7..=17) must not bridge non-adjacent valid slices 1..=3 and 10..=10.
    ws.write(
        "gap.txt",
        &(1..=10)
            .map(|i| format!("row_{i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let bridged = read(
        &ws,
        json!({
            "slices": [
                {"path": "gap.txt", "start_line": 1, "end_line": 3},
                {"path": "gap.txt", "line": 12, "radius": 5},
                {"path": "gap.txt", "start_line": 10, "end_line": 10}
            ]
        }),
    );
    assert!(
        !bridged.is_error
            && bridged.text.contains("1:row_1")
            && bridged.text.contains("3:row_3")
            && bridged.text.contains("10:row_10")
            && !bridged.text.contains("5:row_5")
            && !bridged.text.contains("6:row_6")
            && bridged
                .text
                .contains("ERROR: line 12 is outside a 10-line file"),
        "{}",
        bridged.text
    );
}

#[test]
fn stringified_slices_parse_and_corrupted_payloads_advise_cli_fallback() {
    let ws = TempWorkspace::new("read-stringified-corrupted");
    ws.write("demo.rs", "fn first() {}\nfn second() {}\n");

    let stringified = read(
        &ws,
        json!({ "slices": r#"[{"path":"demo.rs","start_line":1,"end_line":1}]"# }),
    );
    assert!(
        !stringified.is_error && stringified.text.contains("1:fn first() {}"),
        "stringified JSON array should parse cleanly:\n{}",
        stringified.text
    );

    for corrupted in [
        json!({ "slices": true }),
        json!({ "slices": "true" }),
        json!({ "slices": null }),
        json!({ "slices": "null" }),
        json!({ "slices": [] }),
        json!({ "slices": "[]" }),
        json!({ "slices": [true] }),
        json!({ "slices": [{"path": "demo.rs"}, null] }),
    ] {
        let err = parse_read_slices_from_json(&corrupted)
            .expect_err(&format!("expected corruption error for {corrupted}"));
        assert!(
            err.is_error
                && err.text.contains("serialization corruption")
                && err.text.contains("Do NOT retry")
                && err.text.contains("agyrs read")
                && !err.text.contains("read_file"),
            "unexpected diagnostic for {corrupted}:\n{}",
            err.text
        );
    }
}

#[test]
fn ambiguous_symbol_hint_mentions_qualified_name_and_truncation_includes_total_lines() {
    let ws = TempWorkspace::new("read-qualified-hint-and-total-lines");
    ws.write(
        "dup.ts",
        "class Alpha {\n  run() {\n    return 1;\n  }\n}\nclass Beta {\n  run() {\n    return 2;\n  }\n}\n",
    );
    let ambig = read(&ws, json!({"slices":[{"path":"dup.ts","symbol":"run"}]}));
    assert!(
        ambig.is_error
            && ambig.text.contains("Parent::name")
            && ambig.text.contains("start_line/end_line")
            && ambig.text.contains("Alpha::run")
            && ambig.text.contains("Beta::run"),
        "{}",
        ambig.text
    );

    let total_lines = 80;
    let body: String = (1..=total_lines)
        .map(|n| format!("line-{n:03}-{}\n", "z".repeat(20)))
        .collect();
    ws.write("many.txt", &body);
    let page = read(
        &ws,
        json!({"slices":[{"path":"many.txt","start_line":1}],"max_chars":325}),
    );
    assert!(
        !page.is_error && page.text.chars().count() <= 325,
        "{}",
        page.text
    );
    let resume = parse_resume_slice(&page.text);
    assert_eq!(resume["path"], "many.txt");
    assert_eq!(resume["end_line"], total_lines);
    let next = resume["start_line"].as_u64().expect("next start_line") as usize;
    let last = next - 1;
    assert_eq!(resume["expected_rev"], content_rev(&body));
    assert!(
        page.text.contains(&format!(
            "[many.txt truncated at L{last}/{total_lines}] [resume slice: {resume}]"
        )),
        "expected total line count and JSON resume hint in truncation notice:\n{}",
        page.text
    );
}

#[test]
fn overlong_single_line_annotates_char_range_and_multi_slice_lists_next_targets() {
    let ws = TempWorkspace::new("read-overlong-and-next");
    let minified = format!(
        "const payload = \"{}\";\nconst second = 2;\n",
        "x".repeat(600)
    );
    let total_line1_chars = minified.lines().next().expect("line 1").chars().count();
    ws.write("bundle.min.js", &minified);

    let clipped = read(
        &ws,
        json!({"slices": [{"path": "bundle.min.js", "start_line": 1, "end_line": 2}], "max_chars": 220}),
    );
    assert!(
        !clipped.is_error && clipped.text.chars().count() <= 220,
        "{}",
        clipped.text
    );
    assert!(
        clipped.text.contains("[L1: chars 1-")
            && clipped.text.contains(&format!(
                " of {total_line1_chars}; clipped to output budget"
            ))
            && parse_resume_slice(&clipped.text)
                == json!({
                    "path":"bundle.min.js", "start_line":1, "end_line":2,
                    "expected_rev":content_rev(&minified),
                    "start_char":clipped.text.lines().find_map(|line| line.strip_prefix("1:")).unwrap().chars().count()
                }),
        "expected L1 char-range annotation and JSON resume hint:\n{}",
        clipped.text
    );

    let resumed = read(
        &ws,
        json!({"slices":[{"path":"bundle.min.js", "start_line":1,"end_line":1,"start_char":225,"expected_rev":content_rev(&minified)}],"max_chars":220}),
    );
    assert!(
        resumed.text.contains("[L1: chars 226-")
            && resumed.text.contains(&format!(" of {total_line1_chars};")),
        "{}",
        resumed.text
    );

    // Later short slices receive enough budget to finish.
    ws.write(
        "first.rs",
        &(1..=20)
            .map(|n| {
                format!(
                    "pub fn realistic_handler_{n:02}(input: &str) -> usize {{ input.len() + {n:02} }}\n"
                )
            })
            .collect::<String>(),
    );
    ws.write("second.rs", "fn beta() {}\n".repeat(15).as_str());
    ws.write("third.rs", "fn gamma() {}\n".repeat(25).as_str());
    let multi = read(
        &ws,
        json!({
            "slices": [
                {"path": "first.rs", "start_line": 1, "end_line": 20},
                {"path": "second.rs", "start_line": 10, "end_line": 15},
                {"path": "third.rs", "start_line": 20, "end_line": 25}
            ],
            "max_chars": 440
        }),
    );
    assert!(
        !multi.is_error && multi.text.chars().count() <= 440,
        "{}",
        multi.text
    );
    assert!(
        multi.text.contains("[resume slice: ")
            && multi.text.contains(r#""path":"first.rs""#)
            && multi.text.contains(r#""end_line":20"#)
            && multi.text.contains("15:fn beta()")
            && multi.text.contains("25:fn gamma()"),
        "expected complete shorter slices with continuation for the long slice:\n{}",
        multi.text
    );
}

#[test]
fn top_level_prefix_disambiguates_shadowed_symbols_in_rust_and_ts() {
    let ws = TempWorkspace::new("read-top-level-disambig");
    ws.write(
        "dup.rs",
        "\
fn foo() -> i32 {
    1
}

struct Bar;

impl Bar {
    fn foo(&self) -> i32 {
        2
    }
}
",
    );
    ws.write(
        "dup.ts",
        "\
function foo() {
  return 10;
}
class Bar {
  foo() {
    return 20;
  }
}
",
    );

    // Rust: ambiguous `foo` lists `::foo` alongside `Bar::foo`.
    let rs_ambig = read(&ws, json!({"slices":[{"path":"dup.rs","symbol":"foo"}]}));
    assert!(
        rs_ambig.is_error
            && rs_ambig.text.contains("or ::foo for top-level")
            && rs_ambig.text.contains("L1-L3  fn ::foo")
            && rs_ambig.text.contains("L8-L10  fn Bar::foo"),
        "{}",
        rs_ambig.text
    );

    let rs_top = read(&ws, json!({"slices":[{"path":"dup.rs","symbol":"::foo"}]}));
    assert!(
        !rs_top.is_error
            && rs_top.text.contains("1:fn foo() -> i32 {")
            && rs_top.text.contains("2:    1")
            && !rs_top.text.contains("impl Bar")
            && !rs_top.text.contains("&self"),
        "{}",
        rs_top.text
    );

    let rs_method = read(
        &ws,
        json!({"slices":[{"path":"dup.rs","symbol":"Bar::foo"}]}),
    );
    assert!(
        !rs_method.is_error
            && rs_method.text.contains("8:    fn foo(&self) -> i32 {")
            && rs_method.text.contains("9:        2")
            && !rs_method.text.contains("1:fn foo"),
        "{}",
        rs_method.text
    );

    // TypeScript: same disambiguation for top-level function vs class method.
    let ts_ambig = read(&ws, json!({"slices":[{"path":"dup.ts","symbol":"foo"}]}));
    assert!(
        ts_ambig.is_error
            && ts_ambig.text.contains("or ::foo for top-level")
            && ts_ambig.text.contains("L1-L3  function ::foo")
            && ts_ambig.text.contains("L5-L7  method Bar::foo"),
        "{}",
        ts_ambig.text
    );

    let ts_top = read(&ws, json!({"slices":[{"path":"dup.ts","symbol":"::foo"}]}));
    assert!(
        !ts_top.is_error
            && ts_top.text.contains("return 10;")
            && !ts_top.text.contains("return 20;"),
        "{}",
        ts_top.text
    );

    let ts_method = read(
        &ws,
        json!({"slices":[{"path":"dup.ts","symbol":"Bar::foo"}]}),
    );
    assert!(
        !ts_method.is_error
            && ts_method.text.contains("return 20;")
            && !ts_method.text.contains("return 10;"),
        "{}",
        ts_method.text
    );
}

#[test]
fn parallel_multi_file_reads_preserve_exact_input_order() {
    let ws = TempWorkspace::new("read-parallel-order");
    for i in 0..8 {
        ws.write(
            &format!("f{i}.rs"),
            &format!("pub fn marker_{i}() -> usize {{\n    {i}\n}}\n"),
        );
    }

    let order = [5usize, 1, 7, 0, 4, 2, 6, 3];
    let mut slices = Vec::new();
    for &idx in &order {
        if idx == 4 {
            slices.push(json!({"path": "missing_mid.rs", "start_line": 1}));
        }
        slices.push(json!({"path": format!("f{idx}.rs"), "symbol": format!("marker_{idx}")}));
    }

    let out = read(&ws, json!({"slices": slices}));
    assert!(!out.is_error, "{}", out.text);

    let mut expected_tokens = Vec::new();
    for &idx in &order {
        if idx == 4 {
            expected_tokens.push("== missing_mid.rs ==\nERROR:".to_string());
        }
        expected_tokens.push(format!("1:pub fn marker_{idx}() -> usize {{"));
    }

    let mut prev_pos = None;
    for token in &expected_tokens {
        let pos = out
            .text
            .find(token.as_str())
            .unwrap_or_else(|| panic!("missing {token:?} in:\n{}", out.text));
        if let Some(prev) = prev_pos {
            assert!(
                prev < pos,
                "out-of-order token {token:?} (prev={prev}, pos={pos}) in:\n{}",
                out.text
            );
        }
        prev_pos = Some(pos);
    }
}

#[test]
fn unknown_top_level_key_uses_formatted_diagnostic() {
    let err = parse_read_slices_from_json(&json!({
        "slices": [{"path": "a.rs", "start_line": 1}],
        "maxChars": 1000
    }))
    .expect_err("unknown top-level key must fail");
    assert!(err.is_error);
    assert!(
        err.text.contains("Error: invalid read_slices arguments:")
            && err.text.contains("Unknown parameter 'maxChars'")
            && err.text.contains("did you mean 'max_chars'?"),
        "{}",
        err.text
    );
}

#[test]
fn escaped_multi_slice_output_survives_mcp_wire_fitting_with_both_pages_intact() {
    use agyrs_core::budget::clamp_tool_output_to_wire_bytes;
    let ws = TempWorkspace::new("read-fair-wire");
    let escaped_line = "\"\\\t".repeat(24);
    ws.write("large.txt", &format!("{escaped_line}\n").repeat(200));
    ws.write("short.txt", "short start\nshort middle\nshort end\n");
    let output = read(
        &ws,
        json!({"slices":[{"path":"large.txt"},{"path":"short.txt"}]}),
    );
    let before_wire = output.text.clone();
    let after =
        clamp_tool_output_to_wire_bytes(output, agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES);
    assert_eq!(before_wire, after.text);
    let resume = parse_resume_slice(&after.text);
    assert_eq!(resume["path"], "large.txt");
    assert_eq!(resume["end_line"], 200);
    assert!(
        resume["start_line"]
            .as_u64()
            .is_some_and(|n| n > 1 && n <= 200),
        "{}",
        after.text
    );
    assert!(after.text.ends_with("3:short end"), "{}", after.text);
}

#[test]
fn fair_budget_completes_short_later_selection_and_symbols_filter_by_kind() {
    let ws = TempWorkspace::new("read-fair-symbols");
    ws.write(
        "large.rs",
        &(1..=250)
            .map(|i| format!("// row {i:03} 中文 中文 中文\n"))
            .collect::<String>(),
    );
    ws.write("defs.ts", "interface Same { x: number }\n\nfunction Same() { return 42 }\n\n\n\n\nfunction Other() { return 64 }\n");
    let payload = json!({"max_chars":400,"slices":[{"path":"large.rs"},{"path":"defs.ts","kind":"fn","symbols":["Same","Other"]}]});
    let out = read(&ws, payload);
    assert!(
        !out.is_error && out.text.chars().count() <= 400,
        "{}",
        out.text
    );
    let resume = parse_resume_slice(&out.text);
    assert_eq!(resume["path"], "large.rs");
    assert_eq!(resume["end_line"], 250);
    assert!(
        out.text.contains("[resume slice: ")
            && out.text.contains("return 42")
            && out.text.contains("return 64"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("interface Same"), "{}", out.text);
    assert!(out.text.find("large.rs") < out.text.find("return 42"));
}

#[test]
fn bounded_range_mid_truncation_preserves_end_line_and_utf8_resume_slice_prefix() {
    let ws = TempWorkspace::new("read-bounded-mid-resume");
    let body: String = (1..=60)
        .map(|n| format!("row-{n:02}-xxxxxxxxxx\n"))
        .collect();
    ws.write("bounded.txt", &body);

    // With the guarded resume hint L1..=L8 fit in 333 chars, L9 would require 354.
    let page = read(
        &ws,
        json!({"slices": [{"path": "bounded.txt", "start_line": 1, "end_line": 30}], "max_chars": 350}),
    );
    assert!(
        !page.is_error && page.text.chars().count() <= 350,
        "{}",
        page.text
    );
    assert!(
        page.text.contains("8:row-08-xxxxxxxxxx")
            && !page.text.contains("9:row-09-xxxxxxxxxx")
            && page.text.contains("[bounded.txt truncated at L8/60] ")
            && page.text.contains("[resume slice: "),
        "expected mid-truncation at L8/60 with [resume slice: ...] prefix:\n{}",
        page.text
    );
    let resume = parse_resume_slice(&page.text);
    assert_eq!(
        resume,
        json!({"path": "bounded.txt", "start_line": 9, "end_line": 30, "expected_rev": content_rev(&body)}),
        "bounded Range(1, 30) mid-truncation must keep end_line=30:\n{}",
        page.text
    );

    let rest = read(&ws, json!({"slices": [resume]}));
    assert!(
        !rest.is_error
            && rest.text.contains("9:row-09-xxxxxxxxxx")
            && rest.text.contains("11:row-11-xxxxxxxxxx")
            && rest.text.contains("30:row-30-xxxxxxxxxx")
            && !rest.text.contains("31:row-31-xxxxxxxxxx"),
        "replaying bounded resume slice must stop at L30:\n{}",
        rest.text
    );

    // Bounded range with explicit non-UTF-8 encoding must preserve both end_line and encoding.
    let gb_body: String = (1..=60)
        .map(|n| format!("行-{n:02}-xxxxxxxxxx\n"))
        .collect();
    ws.write_bytes(
        "bounded_gb.txt",
        &encode_text_buffer(&gb_body, DetectedEncoding::Gb18030, false),
    );
    let gb_page = read(
        &ws,
        json!({
            "slices": [{"path": "bounded_gb.txt", "start_line": 1, "end_line": 30}],
            "encoding": "gb18030",
            "max_chars": 460
        }),
    );
    assert!(
        !gb_page.is_error && gb_page.text.chars().count() <= 460,
        "{}",
        gb_page.text
    );
    let (_, hint) = gb_page
        .text
        .split_once("[resume request: ")
        .unwrap_or_else(|| panic!("missing [resume request: in:\n{}", gb_page.text));
    let request: Value = serde_json::from_str(
        hint.trim_end()
            .strip_suffix(']')
            .expect("closing bracket on resume request"),
    )
    .expect("valid resume request JSON");
    assert_eq!(request["encoding"], "gb18030", "{request}");
    assert_eq!(request["slices"][0]["end_line"], 30, "{request}");
    assert!(
        request["slices"][0]["start_line"]
            .as_u64()
            .is_some_and(|n| n > 1 && n <= 30),
        "{request}"
    );
}
