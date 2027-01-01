use crate::run_batch_search;
use crate::tests::TempWorkspace;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;

async fn search(ws: &TempWorkspace, args: Value, indexed: bool) -> ToolOutput {
    run_batch_search(
        args,
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(indexed.then(WorkspaceEngine::global)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

fn next(page: &ToolOutput, offset: usize) -> Value {
    assert!(!page.is_error, "{}", page.text);
    let state = page.structured_content.as_ref().expect("coverage");
    assert_eq!(state["scan_complete"], true, "{state}");
    assert_eq!(state["reasons"], json!(["max_results"]), "{state}");
    let args = &state["cursor"]["arguments"];
    assert_eq!(args["result_offset"], offset, "{state}");
    args.clone()
}

#[tokio::test]
async fn definition_body_reaches_late_files_before_forty_refs_on_all_routes() {
    let ws = TempWorkspace::new("late-definition");
    for index in 0..70 {
        ws.write_file(&format!("a{index:02}.rs"), "fn caller() { lookup(); }\n");
    }
    ws.write_file(
        "b.rs",
        "#[cfg(test)]\nmod checks {\n fn lookup() { test_only(); }\n}\n",
    );
    let source = "pub fn lookup() {\r\n    production();\r\n}\r\n";
    ws.write_file("z.rs", source);
    let rev = agyrs_core::rev::content_rev(&source.replace("\r\n", "\n"));
    let text = json!({"type":"text","pattern":"lookup","definition_body":true});
    let regex = json!({"type":"regex","pattern":"look(up)","definition_body":true,"max_results":1,"exclude_comments":true});
    let args = json!({"queries":[text]});
    let cold = search(&ws, args.clone(), false).await;
    assert!(cold.text.contains("(2 def, 38 ref)"), "{}", cold.text);
    assert!(
        cold.text.contains(&format!(
            "[rev:{rev}]\npub fn lookup() {{\n    production();"
        )),
        "{}",
        cold.text
    );
    let next_args = next(&cold, 40);
    let indexed = search(&ws, args, true).await;
    assert_eq!(indexed.text, cold.text);
    assert_eq!(next(&indexed, 40), next_args);
    let last = search(&ws, next_args, true).await;
    assert!(last.text.contains("(0 def, 32 ref)"), "{}", last.text);
    assert!(
        last.text.contains("a38.rs") && last.text.contains("a69.rs"),
        "{}",
        last.text
    );
    assert!(!last.text.contains("production();") && !last.text.contains("test_only();"));
    assert_eq!(
        last.structured_content.expect("last page")["complete"],
        true
    );

    let batch = json!({"queries":[regex, {"type":"text","pattern":"lookup","max_results":1}]});
    let fused = search(&ws, batch.clone(), false).await;
    let warm = search(&ws, batch, true).await;
    assert_eq!(fused.text, warm.text);
    let (first, second) = fused.text.split_once("## Query 2 ").expect("both sections");
    assert!(
        first.contains("(1 def, 0 ref)") && first.contains("production();"),
        "{first}"
    );
    assert!(!first.contains("test_only();"));
    assert!(
        second.contains("a00.rs") && !second.contains("production();"),
        "{second}"
    );
}

#[tokio::test]
async fn automatic_short_definitions_preserve_the_search_and_allow_opt_out() {
    let ws = TempWorkspace::new("short-definitions");
    let src = "fn call() { compute(); }\r\nfn compute() {\r\n    apply(\"中文\");\r\n}\r\n";
    ws.write_file("src/a.rs", src);
    ws.write_file("src/b.rs", "fn other() {\n    finish();\n}\n");
    let rev = agyrs_core::rev::content_rev(&src.replace("\r\n", "\n"));
    let lookup = json!({"type":"text","pattern":"compute","enclosing":true});
    let query = json!({"queries":[
        lookup,
        {"type":"regex","pattern":"fn (compute|other)","enclosing_role":"def"},
        {"type":"text","pattern":"compute","enclosing":true,"definition_body":false},
        {"type":"text","pattern":"compute","enclosing_role":"ref"},
        {"type":"text","pattern":"compute","enclosing_role":"def","output_mode":"count"},
        {"type":"text","pattern":"compute","enclosing_role":"def","definition_body":false},
        {"type":"text","pattern":"compute"}
    ]});
    let cold = search(&ws, query.clone(), false).await;
    let hot = search(&ws, query, true).await;
    assert_eq!(cold.text, hot.text);
    assert!(!hot.is_error, "{}", hot.text);
    let parts: Vec<_> = hot.text.split("## Query ").skip(1).collect();
    assert_eq!(parts.len(), 7);
    let preview = format!("[rev:{rev}]\nfn compute() {{\n    apply(\"中文\");\n}}");
    assert!(parts[0].contains(&preview), "{}", hot.text);
    assert!(parts[0].find("[ref in fn call").unwrap() < parts[0].find("[def fn compute").unwrap());
    assert!(
        parts[1].contains(&preview) && parts[1].contains("finish();"),
        "{}",
        hot.text
    );
    for part in &parts[2..] {
        assert!(
            !part.contains("[rev:") && !part.contains("apply("),
            "{part}"
        );
    }

    let one = search(&ws, json!({"queries":[lookup]}), false).await;
    assert!(one.text.contains(&preview), "{}", one.text);
    ws.write_file("src/b.rs", "fn compute() {\n    another();\n}\n");
    let ambiguous = search(&ws, json!({"queries":[lookup]}), true).await;
    assert!(
        ambiguous.text.contains("(2 def, 1 ref)") && !ambiguous.text.contains("[rev:"),
        "{}",
        ambiguous.text
    );
}

#[tokio::test]
async fn literal_fn_prefix_accepts_one_name_but_not_broader_patterns() {
    let ws = TempWorkspace::new("fn-prefix");
    ws.write_file("input.rs", "pub fn settle() {\n    pay();\n}\n");
    let args = json!({"queries":[
        {"type":"text","pattern":"fn settle","enclosing":true},
        {"type":"regex","pattern":"fn settle","enclosing":true},
        {"type":"text","pattern":"fn settle","enclosing":true,"definition_body":false},
        {"type":"regex","pattern":"fn (settle)","enclosing":true},
        {"type":"text","pattern":"fn sett","enclosing":true},
        {"type":"text","pattern":"fn settle(","enclosing":true}
    ]});
    let cold = search(&ws, args.clone(), false).await;
    let hot = search(&ws, args, true).await;
    assert_eq!(cold.text, hot.text);
    let parts: Vec<_> = hot.text.split("## Query ").skip(1).collect();
    assert_eq!(parts.len(), 6);
    for (index, part) in parts.iter().enumerate() {
        assert!(part.contains("fn settle()"), "{part}");
        assert_eq!(part.contains("pay();"), index < 2, "{part}");
        assert_eq!(part.contains("[rev:"), index < 2, "{part}");
    }
}

#[tokio::test]
async fn repeated_methods_share_scope_rows_without_replacing_hits_or_cursors() {
    let ws = TempWorkspace::new("method-scope");
    let source = "impl Writer {\n    fn send(&self) {}\n    fn retry(&self) {\n        self.send();\n    }\n}\n";
    ws.write_file("writer.rs", &source.replace('\n', "\r\n"));
    ws.write_file("other.rs", "impl Reader {\n    fn send(&self) {}\n}\n");
    ws.write_file("calls.rs", "fn call(out: &Writer) {\n    out.send();\n    out.send();\n}\nfn read(\n    input: &Reader,\n) {\n    input.send();\n}\nfn maybe(ctx: &Context) {\n    let inner = &ctx.reader;\n    inner.send();\n}\n");
    let q = json!({"type":"regex","pattern":"send(_all)?","enclosing":true});
    let args = json!({"queries":[q,q]});
    let cold = search(&ws, args.clone(), false).await;
    let hot = search(&ws, args.clone(), true).await;
    assert_eq!(cold.text, hot.text);
    assert_eq!(
        hot.text.matches("(2 def, 5 ref)").count(),
        2,
        "{}",
        hot.text
    );
    for row in [
        "[scope L1] impl Writer {",
        "[scope L1] impl Reader {",
        "[scope L1] fn call(out: &Writer) {",
        "[scope L6] input: &Reader,",
        "[scope L11] let inner = &ctx.reader;",
    ] {
        assert_eq!(hot.text.matches(row).count(), 1, "{}", hot.text);
    }
    assert_eq!(hot.text.matches("[scope ").count(), 5);
    let rev = agyrs_core::rev::content_rev(source);
    assert_eq!(hot.text.matches("[rev:").count(), 3);
    assert!(hot.text.contains(&format!("writer.rs [rev:{rev}]")));
    let mut plain = q.clone();
    plain["definition_body"] = json!(false);
    let bare = search(&ws, json!({"queries":[plain,plain]}), true).await;
    let stripped = hot
        .text
        .lines()
        .filter(|s| !s.contains("[scope "))
        .map(|s| s.split_once(" [rev:").map_or(s, |(path, _)| path))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(stripped, bare.text.trim_end());
    let tight = search(
        &ws,
        json!({"queries":[q,q],"max_chars":bare.text.chars().count()}),
        true,
    )
    .await;
    assert_eq!(tight.text, bare.text);
    assert_eq!(tight.structured_content, bare.structured_content);
    ws.write_file("writer.rs", &source.replace("Writer", "Sender"));
    let changed = search(&ws, args, true).await;
    assert!(changed.text.contains("impl Sender {") && !changed.text.contains("impl Writer {"));
    let new_rev = agyrs_core::rev::content_rev(&source.replace("Writer", "Sender"));
    assert!(changed.text.contains(&format!("writer.rs [rev:{new_rev}]")));
    assert!(!changed.text.contains(&rev));
    let mut limited = q.clone();
    limited["max_results"] = json!(6);
    let page = search(&ws, json!({"queries":[limited]}), true).await;
    assert!(!page.text.contains("[scope "));
    let last = search(&ws, next(&page, 6), true).await;
    assert!(!last.text.contains("[scope "));
}

#[tokio::test]
async fn method_scope_rejects_mixed_names_shadowing_and_explicit_context() {
    let ws = TempWorkspace::new("scope-boundaries");
    ws.write_file("api.rs", "impl One {\n    fn act(&self) {}\n}\nimpl Two {\n    fn act(&self) {}\n    fn other(&self) {}\n}\n");
    ws.write_file("use.rs", "fn a(item: &One) {\n    let item = &ctx.alt;\n    item.act();\n}\nfn b(inner: &Ctx) {\n    inner.child.act();\n    // inner.act();\n    log(\"inner.act()\");\n}\nfn c(item: &One) {\n    if let Some(item) = other {\n        item.act();\n    }\n}\n");
    let result = search(
        &ws,
        json!({"queries":[
            {"type":"text","pattern":"act","enclosing":true},
            {"type":"regex","pattern":"act|other","enclosing":true},
            {"type":"text","pattern":"act","enclosing":true,"context_lines":1},
            {"type":"text","pattern":"act","enclosing":true,"definition_body":true},
            {"type":"text","pattern":"act","enclosing":true,"exclude_comments":true}
        ]}),
        false,
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    let parts: Vec<_> = result.text.split("## Query ").skip(1).collect();
    assert_eq!(parts.len(), 5);
    assert_eq!(parts[0].matches("[scope ").count(), 2, "{}", parts[0]);
    assert!(parts[0].contains("impl One {") && parts[0].contains("impl Two {"));
    assert!(parts[1..].iter().all(|part| !part.contains("[scope ")));
}

#[tokio::test]
async fn forwarders_share_only_the_unique_sibling_signature_when_it_fits() {
    let ws = TempWorkspace::new("forwarded-methods");
    let source = "impl Queue {\n    fn post(&self, id: u8) {\n        self.push(id, false);\n    }\n    fn flush(&self, id: u8) {\n        self.push(id, true);\n    }\n    fn push(&self, id: u8, drain: bool) {\n        process(id, drain);\n    }\n}\n";
    ws.write_file("lib.rs", &source.replace('\n', "\r\n"));
    let queries = json!([
        {"type":"text","path":"lib.rs","pattern":"fn post","definition_body":true},
        {"type":"text","path":"lib.rs","pattern":"flush","enclosing":true},
        {"type":"regex","path":"lib.rs","pattern":"fn (post|flush)","definition_body":true}
    ]);
    let args = json!({"queries":queries});
    let cold = search(&ws, args.clone(), false).await;
    let hot = search(&ws, args.clone(), true).await;
    assert_eq!(cold.text, hot.text);
    let sig = "\n  [same impl L8] fn push(&self, id: u8, drain: bool) {";
    assert_eq!(hot.text.matches(sig).count(), 1, "{}", hot.text);
    assert!(!hot.text.contains("process("));
    assert!(
        hot.text.contains("self.push(id, false);") && hot.text.contains("self.push(id, true);")
    );
    let plain = hot.text.replace(sig, "");
    assert!(plain.chars().count() >= agyrs_core::limits::DEFAULT_SEARCH_MIN_MAX_CHARS);
    let tight = search(
        &ws,
        json!({"queries":queries,"max_chars":plain.chars().count()}),
        false,
    )
    .await;
    assert_eq!(tight.text, plain);
    assert_eq!(tight.structured_content, hot.structured_content);
    let auto = search(&ws, json!({"queries":[queries[1]]}), true).await;
    assert!(auto.text.contains(sig), "{}", auto.text);
    ws.write_file("lib.rs", &source.replace("drain: bool", "retry: bool"));
    let changed = search(&ws, args, true).await;
    assert!(changed.text.contains("retry: bool") && !changed.text.contains("drain: bool"));
}

#[tokio::test]
async fn forwarding_does_not_guess_ambiguous_external_or_complex_calls() {
    let ws = TempWorkspace::new("forwarding-ambiguity");
    let target = "fn run(&self, flag: bool) {\n    work(flag);\n}";
    let query = json!({"queries":[{"type":"text","pattern":"fn wrap","definition_body":true}]});
    for (call, methods) in [
        ("self.run(true);", format!("{target}\n{target}")),
        ("self.run(true);", format!("}}\nimpl Other {{\n{target}")),
        ("self.run(true);", target.replace("&self, flag", "selfish")),
        ("other.run(false);", target.to_owned()),
        ("self.run(check());", target.to_owned()),
        ("self.wrap();", target.to_owned()),
        ("// self.run(true);", target.to_owned()),
    ] {
        ws.write_file(
            "src.rs",
            &format!("impl Runner {{\nfn wrap(&self) {{\n    {call}\n}}\n{methods}\n}}\n"),
        );
        let result = search(&ws, query.clone(), false).await;
        assert!(
            result.text.contains(call) && !result.text.contains("[same impl "),
            "{}",
            result.text
        );
    }
}

#[tokio::test]
async fn content_scope_appears_once_and_query_errors_keep_the_field_location() {
    let ws = TempWorkspace::new("scoped-results");
    for path in ["src/handlers/one.rs", "src/handlers/two.rs"] {
        ws.write_file(path, "fn hit() {}\n");
    }
    let result = search(
        &ws,
        json!({"queries":[
            {"type":"text","pattern":"hit","path":"src/handlers/one.rs"},
            {"type":"text","pattern":"hit","path":"src/handlers"},
            {"type":"text","pattern":"miss","path":"src/handlers"},
            {"type":"text","pattern":"hit","path":"src"}
        ]}),
        false,
    )
    .await;
    let parts: Vec<_> = result.text.split("## Query ").skip(1).collect();
    assert_eq!(parts[0].matches("src/handlers/one.rs").count(), 1);
    assert!(parts[0].contains("\nsrc/handlers/one.rs\n  1: fn hit() {}"));
    assert_eq!(parts[1].matches("src/handlers").count(), 1);
    assert!(parts[1].contains("[Base: \"src/handlers\"]"));
    assert!(parts[2].contains("(in src/handlers)") && parts[3].contains("(in src)"));
    let wrong = search(
        &ws,
        json!({"queries":[],"exclude_tests":true,"context_lines":1}),
        false,
    )
    .await;
    assert!(
        wrong.is_error
            && wrong.text.contains("queries[].exclude_tests")
            && wrong.text.contains("queries[].context_lines")
    );
}

#[tokio::test]
async fn optional_bodies_fit_both_limits_and_never_force_truncation() {
    let ws = TempWorkspace::new("short-definition-budget");
    let function = |name: &str, lines: usize, pad: usize| {
        format!(
            "fn {name}() {{\n    // {}\n{}}}\n",
            "a".repeat(pad),
            "\n".repeat(lines - 3)
        )
    };
    let at_limit = function("accepted", 16, 0);
    let at_limit = function("accepted", 16, 513 - at_limit.len());
    assert_eq!(at_limit.trim_end_matches('\n').len(), 512);
    let over = at_limit.replace("accepted", "oversized");
    ws.write_file(
        "lib.rs",
        &format!("{at_limit}{over}{}", function("too_many", 17, 2)),
    );
    let query =
        json!({"type":"regex","pattern":"accepted|oversized|too_many","enclosing_role":"def"});
    let full = search(&ws, json!({"queries":[query]}), false).await;
    assert_eq!(full.text.matches("[rev:").count(), 1, "{}", full.text);
    assert!(full.text.contains(&at_limit), "{}", full.text);
    assert!(full.text.contains("[def fn oversized") && full.text.contains("[def fn too_many"));
    let mut off = query.clone();
    off["definition_body"] = json!(false);
    for (max_chars, bytes) in [(500, 4096), (1200, 790)] {
        let run = |q: Value| {
            run_batch_search(
                json!({"max_chars":max_chars, "queries":[q]}),
                &ws.root,
                ToolRuntimeConfig {
                    inline_max_bytes: bytes,
                    ..ToolRuntimeConfig::default()
                },
                Arc::new(TreeSitterAstAnalyzer),
            )
        };
        let plain = run(off.clone()).await;
        let tight = run(query.clone()).await;
        assert!(
            !plain.is_error && plain.text.contains("too_many"),
            "{}",
            plain.text
        );
        assert_eq!(tight.text, plain.text);
        assert_eq!(tight.structured_content, plain.structured_content);
    }
}

#[tokio::test]
async fn missing_bodies_share_one_replayable_read_across_queries_and_files() {
    let ws = TempWorkspace::new("grouped-definition-reads");
    let source = |name: &str| {
        format!(
            "fn {name}() {{\n    // {}\n    done_{name}();\n}}\n",
            "a".repeat(2600)
        )
    };
    ws.write_file(
        "src/a.rs",
        &format!("{}\n{}", source("first"), source("second")),
    );
    ws.write_file("src/b.rs", &source("last"));
    let args = json!({"max_chars":1800,"queries":[
        {"type":"text","pattern":"fn first","definition_body":true},
        {"type":"regex","pattern":"fn (first|second|last)","definition_body":true},
        {"type":"text","pattern":"fn last","definition_body":true,"encoding":"utf-8"}
    ]});
    let cold = search(&ws, args.clone(), false).await;
    let hot = search(&ws, args, true).await;
    assert_eq!(cold.text, hot.text);
    assert!(!hot.is_error, "{}", hot.text);
    let requests: Vec<Value> = hot
        .text
        .lines()
        .filter_map(|row| {
            row.split_once("read_slices ")
                .map(|(_, s)| serde_json::from_str(s).unwrap())
        })
        .collect();
    assert_eq!(
        requests,
        vec![
            json!({"slices":[
                {"path":"src/a.rs","start_line":1,"end_line":4},
                {"path":"src/a.rs","start_line":6,"end_line":9},
                {"path":"src/b.rs","start_line":1,"end_line":4}
            ]}),
            json!({"encoding":"utf-8","slices":[{"path":"src/b.rs","start_line":1,"end_line":4}]})
        ],
        "{}",
        hot.text
    );
    assert!(!hot.text.contains("done_"));
    let read =
        agyrs_outline::run_read_slices(requests[0].clone(), &ws.root, ToolRuntimeConfig::default())
            .await;
    assert!(!read.is_error, "{}", read.text);
    for name in ["first", "second", "last"] {
        assert_eq!(
            read.text.matches(&format!("done_{name}();")).count(),
            1,
            "{}",
            read.text
        );
    }
}

#[tokio::test]
async fn missing_body_replays_the_encoding_selected_by_bom() {
    use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};

    let ws = TempWorkspace::new("bom-definition-reads");
    for (name, actual, requested) in [
        ("little", DetectedEncoding::Utf16Le, "utf-8"),
        ("big", DetectedEncoding::Utf16Be, "utf-16le"),
        ("utf8", DetectedEncoding::Utf8, "utf-16be"),
    ] {
        let source = format!(
            "fn {name}() {{\n    // {}\n    done_{name}();\n}}\n",
            "a".repeat(2600)
        );
        ws.write_bytes(
            &format!("{name}.rs"),
            &encode_text_buffer(&source, actual, true),
        );
        let args = json!({"max_chars":1300,"queries":[{
            "type":"text","pattern":format!("fn {name}"),"definition_body":true,
            "enclosing_role":"def","encoding":requested
        }]});
        for indexed in [false, true] {
            let output = search(&ws, args.clone(), indexed).await;
            let replay = output
                .text
                .lines()
                .find_map(|line| line.split_once("read_slices "))
                .unwrap_or_else(|| panic!("missing read request in {}", output.text))
                .1;
            let result = agyrs_outline::run_read_slices(
                serde_json::from_str(replay).unwrap(),
                &ws.root,
                ToolRuntimeConfig::default(),
            )
            .await;
            assert!(
                !result.is_error && result.text.contains(&format!("done_{name}();")),
                "{replay}\n{}",
                result.text
            );
        }
    }
}

#[tokio::test]
async fn grouped_reads_split_at_the_selector_limit_without_repeating_prior_ranges() {
    let ws = TempWorkspace::new("many-definition-reads");
    let padding = "z".repeat(16500);
    let source: String = (0..31)
        .map(|i| format!("fn item_{i:02}() {{\n    // {padding}\n}}\n"))
        .collect();
    ws.write_file("items.rs", &source);
    let result = search(
        &ws,
        json!({"max_chars":12000,"queries":[
            {"type":"regex","pattern":"fn item_[0-9]+","definition_body":true},
            {"type":"text","pattern":"fn item_00","definition_body":true}
        ]}),
        false,
    )
    .await;
    assert!(!result.is_error, "{}", result.text);
    let groups: Vec<Value> = result
        .text
        .lines()
        .filter_map(|s| {
            let (_, args) = s.split_once("read_slices ")?;
            Some(serde_json::from_str(args).expect("replayable request"))
        })
        .collect();
    let counts: Vec<_> = groups
        .iter()
        .map(|v| v["slices"].as_array().expect("slices").len())
        .collect();
    assert_eq!(counts, [30, 1], "{}", result.text);
    assert_eq!(groups[1]["slices"][0]["start_line"], 91);
}

#[tokio::test]
async fn ranked_pages_rebuild_context_for_earlier_refs_and_reject_changed_definitions() {
    let ws = TempWorkspace::new("ranked-pages");
    let source = "fn call() {\n    target(); // one\n    target(); // two\n}\nfn target() {\n    body();\n}\n";
    let path = ws.write_file("lib.rs", source);
    let args = json!({"queries":[{"type":"text","pattern":"target","definition_body":true,"max_results":1,"context_lines":1}]});
    let first = search(&ws, args, true).await;
    assert!(
        first.text.contains("5: [def fn target") && first.text.contains("body();"),
        "{}",
        first.text
    );
    let second_args = next(&first, 1);
    let second = search(&ws, second_args.clone(), false).await;
    assert!(
        second.text.contains("2: [ref in fn call")
            && second.text.contains("3-     target(); // two"),
        "{}",
        second.text
    );
    assert!(!second.text.contains("[rev:"), "{}", second.text);
    let last = search(&ws, next(&second, 2), true).await;
    assert!(
        last.text.contains("2-     target(); // one") && last.text.contains("3: [ref in fn call"),
        "{}",
        last.text
    );
    assert_eq!(last.structured_content.expect("coverage")["complete"], true);
    ws.write_file("lib.rs", &source.replace("body();", "updated();"));
    WorkspaceEngine::global().invalidate_paths(std::slice::from_ref(&path));
    for indexed in [false, true] {
        let stale = search(&ws, second_args.clone(), indexed).await;
        assert!(
            stale.is_error && stale.text.contains("expected_rev"),
            "{}",
            stale.text
        );
    }
}

#[tokio::test]
async fn explicit_mtime_orders_files_before_definition_priority_and_paging() {
    use std::time::{Duration, UNIX_EPOCH};

    let ws = TempWorkspace::new("mtime-before-def");
    for (index, (file, source)) in [
        ("a.rs", "fn target() { oldest(); }\n"),
        (
            "b.rs",
            "fn call() { target(); }\nfn target() { middle(); }\n",
        ),
        ("z.rs", "fn newest() { target(); }\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = ws.write_file(file, source);
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("source")
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_760_000_000 + index as u64 * 60))
            .expect("set mtime");
    }
    let args = json!({"queries":[{
        "type":"text","pattern":"target","definition_body":true,"sort_by":"mtime","max_results":1
    }]});
    for indexed in [false, true] {
        let mut page = search(&ws, args.clone(), indexed).await;
        for (offset, expected) in [
            "[ref in fn newest",
            "middle();",
            "[ref in fn call",
            "oldest();",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(page.text.contains(expected), "{expected}: {}", page.text);
            if offset < 3 {
                page = search(&ws, next(&page, offset + 1), indexed).await;
            }
        }
        assert_eq!(
            page.structured_content.expect("last page")["complete"],
            true
        );
    }
}

#[tokio::test]
async fn single_file_definition_survives_dense_references_noise_and_multiline() {
    let ws = TempWorkspace::new("dense-references");
    let source = format!(
        "fn call() {{\n{}// target()\n}}\nfn target() {{\n    selected();\n}}\n",
        "    target();\n".repeat(320)
    );
    ws.write_file("lib.rs", &source);
    for multiline in [false, true] {
        let args = json!({"queries":[{
            "type":"regex","pattern":"target", "path":"lib.rs", "multiline":multiline,
            "definition_body":true,"exclude_comments":true,"max_results":1
        }]});
        let first = search(&ws, args, false).await;
        assert!(
            first.text.contains("(1 def, 0 ref; filtered 1 noise)")
                && first.text.contains("selected();"),
            "{}",
            first.text
        );
        let state = first.structured_content.as_ref().expect("coverage");
        assert_eq!(state["results_omitted"], true);
        assert_eq!(
            state.get("cursor").is_some_and(|cursor| !cursor.is_null()),
            !multiline
        );
    }
    let defs = search(&ws, json!({"queries":[{
        "type":"text","pattern":"target","definition_body":true,"enclosing_role":"def", "max_results":1
    }]}), true).await;
    assert!(
        defs.text.contains("filtered 321 ref") && defs.text.contains("selected();"),
        "{}",
        defs.text
    );
    assert_eq!(defs.structured_content.expect("coverage")["complete"], true);
}

#[tokio::test]
async fn per_file_limit_keeps_definition_and_never_offers_an_empty_page() {
    let ws = TempWorkspace::new("definition-cap");
    ws.write_file(
        "lib.rs",
        &format!(
            "fn caller() {{\n{}}}\nfn target() {{ selected(); }}\n",
            "    target();\n".repeat(110)
        ),
    );
    let first = search(
        &ws,
        json!({"queries":[{
            "type":"text","pattern":"target","definition_body":true,"max_results":50
        }]}),
        false,
    )
    .await;
    assert!(first.text.contains("(1 def, 49 ref)"), "{}", first.text);
    let last = search(&ws, next(&first, 50), true).await;
    assert!(last.text.contains("(0 def, 50 ref)"), "{}", last.text);
    let state = last.structured_content.expect("file cap");
    assert_eq!(state["reasons"], json!(["per_file_limit"]), "{state}");
    assert!(state["cursor"].is_null(), "{state}");
}

#[test]
fn multiline_definition_scan_preserves_line_spans_and_zero_width_rules() {
    use super::{
        AstBatchFilter, AstCaches, DefinitionScan, QueryBudget, SearchQuery, SpanRegex, TargetFile,
    };
    use crate::parse::types::{OutputMode, SearchQueryType};
    use crate::scan::matcher::{MultilineScanParams, scan_multiline_content};
    use std::cell::OnceCell;

    let target = TargetFile {
        rel: "plain.txt".into(),
        abs: "plain.txt".into(),
    };
    let caches = AstCaches::new();
    let budget = QueryBudget::from_timeout_secs(10);
    for (content, pattern) in [
        ("前\r\n甲乙甲甲\r\n后\r\n", r"\r\n甲|甲"),
        ("甲\r\n乙\r\n", "(?:)"),
        ("one\ntwo\nthree\nfour", r"one.*thr|ee|$"),
        ("first\n\nlast\n", r"\n|^"),
        ("no matching spans", "absent"),
    ] {
        let mut query = SearchQuery::new(SearchQueryType::Regex, pattern);
        query.multiline = true;
        query.definition_body = true;
        query.enclosing = true;
        let regex = SpanRegex::compile(&query).expect("regex");
        let expected = scan_multiline_content(
            content,
            &regex,
            MultilineScanParams {
                output_mode: OutputMode::Content,
                collect_lines: true,
                limit: query.max_results,
                context_lines: 0,
                cancel: None,
            },
        );
        let shared = OnceCell::new();
        let filter = AstBatchFilter::new(&query, &TreeSitterAstAnalyzer, &caches);
        let mut scan =
            DefinitionScan::new(&target, content, None, &shared, &filter, &query, &budget);
        assert_eq!(
            scan.scan_multiline(content, &regex),
            expected.count > 0,
            "{pattern}"
        );
        let lines = &scan.result.groups[super::REFERENCE];
        assert_eq!(lines.len(), expected.lines.len(), "{pattern}");
        for (actual, original) in lines.iter().zip(expected.lines) {
            assert_eq!(actual.line_number, original.line_number, "{pattern}");
            assert_eq!(actual.text, original.text, "{pattern}");
            assert_eq!(actual.match_start, original.match_start, "{pattern}");
            assert_eq!(actual.match_end, original.match_end, "{pattern}");
            assert_eq!(
                actual.extra_match_spans, original.extra_match_spans,
                "{pattern}"
            );
        }
    }
}
