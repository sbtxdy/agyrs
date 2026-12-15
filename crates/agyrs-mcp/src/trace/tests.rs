use super::*;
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
async fn trace_anonymous_bodies_and_implicit_receivers_are_partial() {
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
        (
            "next.rb",
            "def outer\n next_fn()\nend\ndef next_fn\nend\n",
            Some("-> next_fn"),
        ),
    ] {
        fs::write(fixture.0.join(path), source).unwrap();
        let out = fixture.query(json!({"symbol":"outer", "path":path})).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.structured_content.unwrap()["complete"], false);
        if let Some(edge) = expected {
            assert!(
                out.text.contains(edge) && out.text.contains("implicit receiver"),
                "{}",
                out.text
            );
        } else {
            assert!(
                !out.text.contains("-> leaf") && out.text.contains("anonymous bodies"),
                "{}",
                out.text
            );
        }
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
        assert_eq!(out.structured_content.unwrap()["complete"], false);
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
async fn trace_semantic_augments_static_with_both_call_hierarchy_methods() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("tsconfig.json"), "{}").unwrap();
    fs::write(
        fixture.0.join("main.ts"),
        "function launch(){obj.run()}\n/*😀*/ function run(){}\nfunction failed(){launch()}\n",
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
            if (character === (line ? 16 : 9)) result = [item(params.textDocument.uri,line,character)];
        }
        if (params?.item?.data === 42) {
            if (method === 'callHierarchy/outgoingCalls') result = [{to:item(params.item.uri,1,16)}];
            if (method === 'callHierarchy/incomingCalls') result = [{from:item(params.item.uri,0,9)}];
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
    for args in [
        json!({"symbol":"launch", "to":"run", "semantic":true}),
        json!({"symbol":"run", "direction":"reverse", "semantic":true, "max_depth":1}),
    ] {
        let out = fixture.with_manager(args, &manager).await;
        assert!(
            out.contains("[semantic] launch (main.ts:1) -> run (main.ts:2)"),
            "{out}"
        );
    }
    manager.shutdown_all().await;
}
