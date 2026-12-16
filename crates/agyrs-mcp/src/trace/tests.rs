use super::*;
use agyrs_core::continuation::overhead;
use agyrs_core::spill::exceeds_wire_budget;
use agyrs_lsp::LspLanguage;
use agyrs_outline::TreeSitterAstAnalyzer;
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-trace-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("main.rs"),
            "fn entry() { mid(); mid(); branch(); }\nfn branch() {}\nfn disconnected() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("other.rs"),
            "fn mid() { tail(); }\nfn tail() { entry(); }\n",
        )
        .unwrap();
        Self(canonicalize_best_effort(&dir))
    }

    async fn query(&self, args: Value) -> ToolOutput {
        run_trace_tool(
            args,
            &self.0,
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
        )
        .await
    }

    async fn with_manager(&self, args: Value, manager: &LspManager) -> String {
        let roots = vec![self.0.clone()];
        let request = Request::parse(
            serde_json::from_value(args).unwrap(),
            &roots,
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        request
            .run(roots, Arc::new(TreeSitterAstAnalyzer), None, manager, None)
            .await
            .unwrap()
            .text
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn trace_reports_missing_grammars_in_cross_language_scans_only() {
    let fixture = Fixture::new();
    for (file, source) in [
        ("Service.cs", "class Service {}\n"),
        ("service.php", "<?php echo 1;\n"),
        ("service.rb", "puts 'ok'\n"),
    ] {
        fs::write(fixture.0.join(file), source).unwrap();
    }
    for args in [
        json!({"symbol":"entry"}),
        json!({"symbol":"entry","path":"main.rs","to":"mid"}),
        json!({"symbol":"unknown"}),
    ] {
        let out = fixture.query(args.clone()).await;
        assert_eq!(out.is_error, args["symbol"] == "unknown", "{}", out.text);
        if !out.is_error {
            assert!(out.text.contains("mid"), "{}", out.text);
        }
        for name in ["c-sharp", "php", "ruby"] {
            assert_eq!(
                out.text.contains(&format!("grammar '{name}'")),
                !cfg!(feature = "full"),
                "{}",
                out.text
            );
        }
        if !cfg!(feature = "full") {
            let data = out.structured_content.unwrap();
            assert_eq!(data["scan_complete"], false, "{data}: {}", out.text);
            assert!(
                data["reasons"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("missing_grammar"))
            );
        }
    }
    let tiny = run_trace_tool(
        json!({"symbol":"entry","max_chars":64}),
        &fixture.0,
        ToolRuntimeConfig::default()
            .with_workspace_engine(Some(agyrs_core::workspace::WorkspaceEngine::global())),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    assert!(
        !tiny.is_error && tiny.text.chars().count() <= 64,
        "{}",
        tiny.text
    );
    let data = tiny.structured_content.unwrap();
    assert_timings(&data);
    if cfg!(feature = "full") {
        assert!(data.get("missing_grammars").is_none(), "{data}");
    } else {
        assert_eq!(data["missing_grammars"], json!(["c-sharp", "php", "ruby"]));
        assert_eq!(data["scan_complete"], false);
        assert_eq!(data["results_omitted"], true);
    }
    let scoped = fixture
        .query(json!({"symbol":"entry","path":"main.rs"}))
        .await;
    assert!(!scoped.text.contains("grammar"), "{}", scoped.text);
    assert_eq!(scoped.structured_content.unwrap()["complete"], true);
}

#[tokio::test]
async fn powershell_trace_prefers_static_imports_over_unrelated_names() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("source.ps1"),
        "function global:Get-Config { return 1 }\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("api.psm1"),
        "function Read-Data { return 2 }\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("other.ps1"),
        "function Get-Config { }\nfunction read-data { }\n",
    )
    .unwrap();
    fs::write(fixture.0.join("start.ps1"), ". ./Source.ps1\nImport-Module .\\api.psm1\nfunction script:Start-Task { & get-CONFIG; read-data }\n").unwrap();
    let out = fixture.query(json!({"symbol":"start-Task"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("source.ps1:1"), "{}", out.text);
    assert!(out.text.contains("api.psm1:1"), "{}", out.text);
    assert!(!out.text.contains("other.ps1"), "{}", out.text);
    let out = fixture
        .query(json!({"symbol":"Get-Config","path":"source.ps1","direction":"reverse"}))
        .await;
    assert!(out.text.contains("start.ps1:3"), "{}", out.text);
}

#[tokio::test]
async fn trace_directions_cycles_paths_and_duplicates() {
    let fixture = Fixture::new();
    let out = fixture.query(json!({"symbol":"entry"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        out.text.matches("-> mid (other.rs:1)").count(),
        1,
        "{}",
        out.text
    );
    assert!(out.text.contains("[cycle]"));
    assert!(
        out.structured_content.unwrap()["complete"]
            .as_bool()
            .unwrap()
    );
    let reverse = fixture
        .query(json!({"symbol":"tail", "direction":"reverse"}))
        .await;
    assert!(
        reverse
            .text
            .contains("1 [static] L1 mid (other.rs:1) -> tail (other.rs:2)"),
        "{}",
        reverse.text
    );
    assert!(
        reverse
            .text
            .contains("2 [static] L1 entry (main.rs:1) -> mid")
    );
    let path = fixture.query(json!({"symbol":"entry", "to":"tail"})).await;
    assert!(
        path.text.contains("-> mid")
            && path.text.contains("-> tail")
            && !path.text.contains("branch")
    );
    let zero = fixture.query(json!({"symbol":"entry", "to":"entry"})).await;
    assert!(zero.text.contains("zero hops"));
    let none = fixture
        .query(json!({"symbol":"entry", "to":"disconnected"}))
        .await;
    assert!(none.text.contains("No path established"));
}

#[tokio::test]
async fn trace_this_does_not_link_same_named_classes_across_files() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("a.ts"),
        "class Base { finish() {} } export class Client extends Base { run() { this.finish() } }",
    )
    .unwrap();
    fs::write(
        fixture.0.join("b.ts"),
        "export class Client { finish() {} }",
    )
    .unwrap();
    for (query, expected) in [
        (
            json!({"symbol":"Client::run", "path":"a.ts"}),
            "No resolved calls",
        ),
        (
            json!({"symbol":"Client::finish", "path":"b.ts", "direction":"reverse"}),
            "No resolved calls",
        ),
        (
            json!({"symbol":"Client::run", "path":"a.ts", "to":"Client::finish", "to_path":"b.ts"}),
            "No path established",
        ),
    ] {
        let out = fixture.query(query).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains(expected), "{}", out.text);
        assert!(
            out.text
                .contains("dynamic dispatch not resolved statically"),
            "{}",
            out.text
        );
        assert_eq!(out.structured_content.unwrap()["complete"], false);
    }
}

#[tokio::test]
async fn trace_marks_deferred_bodies_and_warns_on_implicit_receivers() {
    let fixture = Fixture::new();
    for (path, source, expected) in [
        (
            "anon.js",
            "function outer() { return () => leaf() } function leaf() {}",
            None,
        ),
        (
            "anon.py",
            "def outer():\n    return lambda: leaf()\ndef leaf():\n    pass\n",
            None,
        ),
        (
            "Main.java",
            "class Main { void outer(){ next(); } void next(){} }",
            Some("-> Main::next"),
        ),
        #[cfg(feature = "full")]
        (
            "next.rb",
            "def outer\n next_fn()\nend\ndef next_fn\nend\n",
            Some("-> next_fn"),
        ),
    ] {
        fs::write(fixture.0.join(path), source).unwrap();
        let out = fixture.query(json!({"symbol":"outer", "path":path})).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(
            out.structured_content.unwrap()["complete"],
            expected.is_none()
        );
        if let Some(edge) = expected {
            assert!(
                out.text.contains(edge) && out.text.contains("implicit receiver"),
                "{}",
                out.text
            );
        } else {
            assert!(
                out.text.contains("-> leaf") && out.text.contains("[via_closure]"),
                "{}",
                out.text
            );
        }
    }
}

fn assert_timings(data: &Value) {
    for key in ["walk_ms", "parse_ms", "resolve_ms", "link_ms", "render_ms"] {
        assert!(data["timings"][key].is_u64(), "{key}: {data}");
    }
}

#[tokio::test]
async fn trace_test_scopes_timings_and_deferred_bidirectional_path() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("api.rs"), "fn a(){ b(); extra(); } fn b(){ c(); } fn c(){ || d() } fn d(){} fn extra(){}\n#[cfg(test)] mod tests { fn only_tests(){ d(); } }\n#[test] fn test_d(){ d(); }").unwrap();
    fs::write(fixture.0.join("other_test.rs"), "fn test_file(){ d(); }").unwrap();
    let filtered = fixture
        .query(json!({"symbol":"d","direction":"reverse", "exclude_tests":true}))
        .await;
    assert!(
        filtered.text.contains("[via_closure] c"),
        "{}",
        filtered.text
    );
    for name in ["test_file", "only_tests", "test_d"] {
        assert!(!filtered.text.contains(name));
        assert!(
            fixture
                .query(json!({"symbol":name,"exclude_tests":true}))
                .await
                .is_error
        );
        assert!(!fixture.query(json!({"symbol":name})).await.is_error);
    }
    let path = fixture
        .query(json!({"symbol":"a","to":"d","exclude_tests":true}))
        .await;
    assert!(
        path.text.contains("1 [static]")
            && path.text.contains("2 [static]")
            && path.text.contains("3 [static] L1 [via_closure] c"),
        "{}",
        path.text
    );
    assert!(!path.text.contains("extra"));
    let data = path.structured_content.unwrap();
    assert_timings(&data);
    for limit in [json!({"max_depth":2}), json!({"max_results":2})] {
        let mut args = json!({"symbol":"a","to":"d"});
        args.as_object_mut()
            .unwrap()
            .extend(limit.as_object().unwrap().clone());
        let short = fixture.query(args).await;
        assert!(
            short.text.contains("No path") && short.text.contains("[partial]"),
            "{}",
            short.text
        );
    }
}

#[tokio::test]
async fn trace_path_preserves_issues_from_the_selected_reverse_suffix() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("path.rs"),
        "fn begin(){ middle(); side(); } fn middle(){ log!(); finish() } fn finish(){} fn side(){ obj.other(); }",
    )
    .unwrap();
    let out = fixture
        .query(json!({"symbol":"begin", "to":"finish", "max_depth":2}))
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("-> middle") && out.text.contains("-> finish"),
        "{}",
        out.text
    );
    assert!(
        out.text.starts_with("[partial]") && out.text.contains("macro calls not expanded"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("dynamic dispatch"), "{}", out.text);
    assert_eq!(out.structured_content.unwrap()["complete"], false);
}

#[tokio::test]
async fn trace_path_spends_the_edge_budget_on_the_cheaper_layer() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("path.rs"),
        "fn noise(){sink()} fn start(){bridge()} fn bridge(){sink()} fn sink(){}\n\
         fn fan_out(){noise(); hop()} fn hop(){finish()} fn finish(){}",
    )
    .unwrap();
    for (from, via, to) in [("start", "bridge", "sink"), ("fan_out", "hop", "finish")] {
        let mut args = json!({"symbol":from, "to":to, "max_depth":2, "max_results":2});
        let out = fixture.query(args.clone()).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains(&format!("-> {via} ")) && out.text.contains(&format!("-> {to} ")),
            "{}",
            out.text
        );
        assert!(!out.text.contains("noise"));
        assert_eq!(out.structured_content.unwrap()["complete"], true);
        args["max_results"] = json!(1);
        let short = fixture.query(args).await;
        assert!(
            short.text.contains("No path") && short.text.contains("max_results reached"),
            "{}",
            short.text
        );
        assert_eq!(short.structured_content.unwrap()["complete"], false);
    }
}

#[tokio::test]
async fn trace_ambiguity_boundaries_and_unresolved_dispatch() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("dup.rs"),
        "fn mid() {}\nimpl Demo { fn call(&self){ x.run(); notify!(); } }\n",
    )
    .unwrap();
    let ambiguous = fixture.query(json!({"symbol":"mid"})).await;
    assert!(ambiguous.is_error && ambiguous.text.contains("Ambiguous"));
    let out = fixture.query(json!({"symbol":"entry"})).await;
    assert!(out.text.contains("ambiguous calls skipped") && !out.text.contains("-> mid"));
    let scoped = fixture
        .query(json!({"symbol":"mid", "path":"other.rs", "line":1}))
        .await;
    assert!(scoped.text.contains("-> tail"));
    let dynamic = fixture.query(json!({"symbol":"Demo::call"})).await;
    assert!(
        dynamic.text.contains("macro") && dynamic.text.contains("dynamic dispatch"),
        "{}",
        dynamic.text
    );
    for bad in [
        json!({"symbol":"entry", "direction":"path"}),
        json!({"symbol":"entry", "direction":"reverse", "to":"mid"}),
        json!({"symbol":"entry", "line":1}),
        json!({"symbol":"entry", "max_depth":0}),
        json!({"symbol":"entry", "max_results":201}),
        json!({"symbol":"entry", "to":"mid", "to_path":"../other.rs"}),
        json!({"symbol":"entry", "path":"../outside.rs"}),
    ] {
        assert!(fixture.query(bad).await.is_error);
    }
}

#[tokio::test]
async fn trace_budgets_cancellation_and_disabled_lsp() {
    let fixture = Fixture::new();
    for args in [
        json!({"symbol":"entry", "max_depth":1}),
        json!({"symbol":"entry", "max_results":1}),
        json!({"symbol":"entry", "max_chars":64}),
    ] {
        let out = fixture.query(args.clone()).await;
        assert!(out.text.starts_with("[partial]"), "{}", out.text);
        let data = out.structured_content.unwrap();
        assert_eq!(data["complete"], false);
        assert_timings(&data);
        if args.get("max_chars").is_some() {
            assert!(out.text.chars().count() <= 64);
        }
    }
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = run_trace_tool(
        json!({"symbol":"entry"}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        Some(token),
        &[],
    )
    .await;
    assert!(cancelled.is_error && cancelled.text.contains("Cancelled"));
    let manager = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
    let out = fixture
        .with_manager(json!({"symbol":"entry", "semantic":true}), &manager)
        .await;
    assert!(
        out.contains("LSP disabled") && out.contains("[static]") && !out.contains("[semantic]")
    );
    assert!(
        out.contains("-> tail") && !out.contains("budget exhausted"),
        "{out}"
    );
}

#[tokio::test]
async fn trace_marks_wire_only_truncation_and_keeps_timings() {
    use agyrs_core::limits::{HostKind, HostProfile};

    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let fixture = Fixture::new();
    let mut source = String::from("fn s(){");
    for i in 0..16 {
        source.push_str(&format!("n{i:03}();"));
    }
    source.push('}');
    for i in 0..16 {
        source.push_str(&format!("fn n{i:03}(){{}}"));
    }
    fs::write(fixture.0.join("a.rs"), source).unwrap();
    let query = |cfg| {
        run_trace_tool(
            json!({"symbol":"s", "path":"a.rs", "max_depth":1}),
            &fixture.0,
            cfg,
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
        )
    };
    let cfg = ToolRuntimeConfig::with_inline_max_bytes(1024);
    let cli = query(cfg).await;
    assert!(!cli.is_error, "{}", cli.text);
    let data = cli.structured_content.unwrap();
    assert_eq!(data["complete"], true);
    assert!(!exceeds_wire_budget(&cli.text, cfg.inline_max_bytes));
    assert!(exceeds_wire_budget(
        &cli.text,
        cfg.inline_max_bytes - overhead(&data)
    ));

    let out = query(ToolRuntimeConfig {
        spill_enabled: true,
        ..cfg
    })
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with("[partial]"), "{}", out.text);
    let host = HostProfile {
        kind: HostKind::Codex,
        inline_max_bytes: cfg.inline_max_bytes,
    };
    let result = crate::protocol::tool_result_for_host(out, host);
    let data = &result["structuredContent"];
    assert_eq!(data["complete"], false);
    assert!(data["text"].as_str().unwrap().starts_with("[partial]"));
    assert_timings(data);
    let wire = json!({"jsonrpc":"2.0", "id":"a".repeat(64), "result":result});
    assert!(wire.to_string().len() <= cfg.inline_max_bytes);
}

#[tokio::test]
async fn trace_spill_cursor_reconstructs_every_report_line() {
    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let fixture = Fixture::new();
    let mut source = String::from("fn root(){");
    for index in 0..80 {
        source.push_str(&format!("n{index:03}();"));
    }
    source.push_str("}\n");
    for index in 0..80 {
        source.push_str(&format!("fn n{index:03}() {{}}\n"));
    }
    fs::write(fixture.0.join("spill.rs"), source).unwrap();
    let query = |max_chars, cfg| {
        run_trace_tool(
            json!({"symbol":"root", "path":"spill.rs", "max_depth":1,
                "max_results":120, "max_chars":max_chars}),
            &fixture.0,
            cfg,
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
        )
    };
    let full_cfg = ToolRuntimeConfig {
        spill_enabled: true,
        ..ToolRuntimeConfig::with_inline_max_bytes(16 * 1024)
    };
    let baseline = query(full_cfg.inline_max_bytes, full_cfg).await;
    assert!(!baseline.is_error, "{}", baseline.text);
    let data = baseline.structured_content.unwrap();
    assert_eq!(data["complete"], true);
    assert!(data.get("cursor").is_none());
    assert_timings(&data);
    let expected = format!("[partial] {}", baseline.text);
    assert_eq!(expected.lines().count(), 81);

    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 2048,
        ..full_cfg
    };
    let first = query(cfg.inline_max_bytes, cfg).await;
    assert!(
        first.text.starts_with("[partial] [static]"),
        "{}",
        first.text
    );
    assert_trace_replay(first, &fixture.0, cfg, &expected).await;

    // A compact footer may leave no room for even the first report line.
    let compact = query(64, full_cfg).await;
    assert!(compact.text.chars().count() <= 64);
    assert_eq!(
        compact.structured_content.as_ref().unwrap()["remaining"],
        81
    );
    assert_trace_replay(compact, &fixture.0, cfg, &expected).await;

    let capped = query(
        64,
        ToolRuntimeConfig {
            spill_max_chars: 512,
            ..full_cfg
        },
    )
    .await;
    let data = capped.structured_content.unwrap();
    assert_eq!(data["complete"], false);
    assert_eq!(data["results_omitted"], true);
    assert_eq!(data.get("cursor"), Some(&Value::Null));
    assert_eq!(data.get("remaining"), Some(&Value::Null));
}

async fn assert_trace_replay(
    first: ToolOutput,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    expected: &str,
) {
    assert!(!first.is_error, "{}", first.text);
    let mut data = first.structured_content.unwrap();
    assert_timings(&data);
    assert_eq!(data["results_omitted"], false);
    let slice = &data["cursor"]["arguments"]["slices"][0];
    let snapshot = fs::read_to_string(slice["path"].as_str().unwrap()).unwrap();
    assert_eq!(snapshot, expected);
    let revision = agyrs_core::rev::content_rev(expected);
    let total = expected.lines().count();
    let mut rows: Vec<String> = first
        .text
        .lines()
        .zip(expected.lines())
        .take_while(|(actual, original)| actual == original)
        .map(|(line, _)| line.to_owned())
        .collect();
    let mut pages = 0;
    while rows.len() < total {
        assert_eq!(data["complete"], false);
        assert_eq!(data["remaining"], total - rows.len());
        assert_eq!(data["cursor"]["tool"], "read_slices");
        let args = &data["cursor"]["arguments"];
        let slice = &args["slices"][0];
        assert_eq!(slice["expected_rev"], revision);
        assert_eq!(slice["start_line"], rows.len() + 1);
        assert_eq!(slice["end_line"], total);
        let page = crate::hooks::read_slices(args.clone(), cwd, cfg, Default::default()).await;
        assert!(!page.is_error, "{}", page.text);
        let before = rows.len();
        for line in page.text.lines() {
            let Some((number, row)) = line.split_once(':') else {
                continue;
            };
            if let Ok(number) = number.parse::<usize>() {
                assert_eq!(number, rows.len() + 1, "skipped or repeated trace row");
                rows.push(row.to_owned());
            }
        }
        assert!(rows.len() > before, "{}", page.text);
        data = page.structured_content.unwrap();
        pages += 1;
    }
    assert!(pages > 1);
    assert_eq!(data["complete"], true);
    assert_eq!(data["remaining"], 0);
    assert_eq!(data.get("cursor"), Some(&Value::Null));
    assert_eq!(rows.join("\n"), expected);
}

#[tokio::test]
async fn trace_semantic_augments_static_with_both_call_hierarchy_methods() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("tsconfig.json"), "{}").unwrap();
    fs::write(
        fixture.0.join("main.ts"),
        "function launch(){obj.run()}\n/*😀*/ function run(){}\nfunction failed(){launch()}\n\
         function mixed(){run();return () => run()}\nfunction deferred(){return () => run()}\n",
    )
    .unwrap();
    let script = fixture.0.join("hierarchy.mjs");
    fs::write(&script, r#"
let buffer = Buffer.alloc(0);
const item = (uri,line,character) => ({uri,selectionRange:{
    start:{line,character:character-1}, end:{line,character:character+2}
},data:42});
process.stdin.on('data', chunk => {
    buffer = Buffer.concat([buffer,chunk]);
    for (;;) {
        const sep = buffer.indexOf('\r\n\r\n');
        if (sep === -1) return;
        const len = Number(/Content-Length:\s*(\d+)/i.exec(buffer.subarray(0,sep).toString())[1]);
        const end = sep+4+len;
        if (buffer.length < end) return;
        const {method,params,id} = JSON.parse(buffer.subarray(sep+4,end).toString());
        buffer = buffer.subarray(end);
        if (method === 'exit') process.exit(0);
        if (id == null) continue;
        let result = null;
        if (method === 'initialize') result = {capabilities:{positionEncoding:'utf-16',callHierarchyProvider:true}};
        if (method === 'textDocument/prepareCallHierarchy') {
            const {line,character} = params.position;
            if (line === 2) {
                const body = JSON.stringify({jsonrpc:'2.0',id,error:{code:-32601,message:'unsupported'}});
                process.stdout.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
                continue;
            }
            if (character === (line === 1 ? 16 : 9)) result = [item(params.textDocument.uri,line,character)];
        }
        if (params?.item?.data === 42) {
            if (method === 'callHierarchy/outgoingCalls') result = [{to:item(params.item.uri,1,16)}];
            if (method === 'callHierarchy/incomingCalls') result = [0,3,4].map(line => ({from:item(params.item.uri,line,9)}));
        }
        const body = JSON.stringify({jsonrpc:'2.0',id,result});
        process.stdout.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
    }
});
"#).unwrap();
    let manager = LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        HashMap::from([(LspLanguage::TypeScript, script)]),
    );
    let static_only = fixture
        .with_manager(json!({"symbol":"launch", "to":"run"}), &manager)
        .await;
    assert!(static_only.contains("No path established"));
    let fallback = fixture
        .with_manager(json!({"symbol":"failed", "semantic":true}), &manager)
        .await;
    assert!(fallback.contains("static fallback"), "{fallback}");
    assert!(fallback.contains("-> launch"), "{fallback}");
    assert!(!fallback.contains("[semantic]"), "{fallback}");
    let path = fixture
        .with_manager(
            json!({"symbol":"launch", "to":"run", "semantic":true}),
            &manager,
        )
        .await;
    let reverse = fixture
        .with_manager(
            json!({"symbol":"run", "direction":"reverse", "semantic":true, "max_depth":1}),
            &manager,
        )
        .await;
    let mixed = fixture
        .with_manager(
            json!({"symbol":"mixed", "semantic":true, "max_depth":1}),
            &manager,
        )
        .await;
    for out in [&path, &reverse] {
        assert!(
            out.contains("[semantic] launch (main.ts:1) -> run (main.ts:2)"),
            "{out}"
        );
    }
    for out in [&mixed, &reverse] {
        assert!(
            out.contains("[semantic] mixed (main.ts:4) -> run (main.ts:2)"),
            "{out}"
        );
        assert!(
            out.contains("[semantic] [via_closure] mixed (main.ts:4) -> run (main.ts:2)"),
            "{out}"
        );
        assert_eq!(
            out.matches("mixed (main.ts:4) -> run (main.ts:2)").count(),
            2,
            "{out}"
        );
    }
    assert!(
        reverse.contains("[semantic] [via_closure] deferred (main.ts:5) -> run (main.ts:2)"),
        "{reverse}"
    );
    assert_eq!(reverse.matches("deferred (main.ts:5) -> run").count(), 1);
    manager.shutdown_all().await;
}

#[tokio::test]
async fn reverse_trace_at_max_depth_ignores_outgoing_issues_of_root_caller() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("isolated.rs"),
        "fn root_caller() { external_fn(); isolated_leaf(); }\nfn isolated_leaf() {}\n",
    )
    .unwrap();
    let out = fixture
        .query(json!({
            "symbol": "isolated_leaf",
            "direction": "reverse",
            "max_depth": 1
        }))
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .contains("root_caller (isolated.rs:1) -> isolated_leaf (isolated.rs:2)"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("max_depth reached"),
        "root_caller has no incoming callers: {}",
        out.text
    );
    let structured = out.structured_content.expect("structured trace result");
    assert_eq!(structured["complete"], json!(true), "{structured}");
}
