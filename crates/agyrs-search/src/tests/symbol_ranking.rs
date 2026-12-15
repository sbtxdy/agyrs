use super::{SymbolTarget, TargetFile, build_index, file_index};
use crate::run_batch_search;
use crate::tests::{MockAstAnalyzer, TempWorkspace};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstBundleRequest, ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};

async fn search(workspace: &TempWorkspace, args: Value, indexed: bool) -> ToolOutput {
    run_batch_search(
        args,
        &workspace.root,
        ToolRuntimeConfig::default().with_workspace_engine(indexed.then(WorkspaceEngine::global)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

#[tokio::test]
async fn qualified_methods_beat_path_and_name_decoys_across_languages() {
    let ws = TempWorkspace::new("qualified-owners");
    ws.write_file(
        "a_registry.rs",
        "fn registry_flush() {}\nimpl Other { fn flush() {} }\n",
    );
    ws.write_file("a.ts", "class Other { sync() {} }\nfunction apiSync() {}\n");
    ws.write_file("a.go", "package lib\nfunc ServerServe() {}\n");
    ws.write_file(
        "z.rs",
        "pub mod api {\nimpl<T> Flush for Registry<Vec<T>> {\n fn flush() {}\n}\n}\n",
    );
    ws.write_file("z.ts", "export class Api {\n sync() {}\n}\n");
    ws.write_file("z.go", "package lib\nfunc (s *Server[K, V]) Serve() {}\n");
    ws.write_file("z.py", "class Worker:\n    def run(self):\n        pass\n");
    ws.write_file("z.cpp", "void Pool::start() {}\n");
    for (pattern, expected) in [
        ("Registry::flush", "z.rs:3: fn api::Registry::flush"),
        ("api.Registry.flush", "z.rs:3: fn api::Registry::flush"),
        ("Registry<Vec<T>>::flush", "z.rs:3: fn api::Registry::flush"),
        (
            "::api::Registry::<Vec<T>>::flush",
            "z.rs:3: fn api::Registry::flush",
        ),
        ("Api.sync", "z.ts:2: method Api::sync"),
        ("Server::Serve", "z.go:2: method Server::Serve"),
        ("Worker.run", "z.py:2: method Worker::run"),
        ("Pool::start", "z.cpp:1: function Pool::start"),
    ] {
        let args = json!({"queries":[{"type":"symbol","pattern":pattern,"max_results":1}]});
        let cold = search(&ws, args.clone(), false).await;
        assert!(
            !cold.is_error && cold.text.contains(expected),
            "{pattern}: {}",
            cold.text
        );
        let warm = search(&ws, args, true).await;
        assert_eq!(cold.text, warm.text);
        assert_eq!(cold.structured_content, warm.structured_content);
    }
}

#[tokio::test]
async fn commonjs_qualified_exports_resolve_in_symbol_and_definition_search() {
    let ws = TempWorkspace::new("commonjs-owners");
    ws.write_file("a.js", "export function run() { other.run(); }\n");
    ws.write_file("b.js", "exports.run = function () {\n    direct();\n};\n");
    ws.write_file("c.js", "module.exports.run = () => {\n    nested();\n};\n");
    ws.write_file("d.js", "module.exports['send'] = () => {};\n");
    for (name, symbol, body) in [
        ("exports.run", "b.js:1: function exports::run", "direct();"),
        (
            "module.exports.run",
            "c.js:1: function module::exports::run",
            "nested();",
        ),
    ] {
        let args = json!({"queries":[
            {"type":"symbol","pattern":name,"max_results":1},
            {"type":"text","pattern":name,"definition_body":true,"max_results":1},
            {"type":"regex","pattern":regex::escape(name),"enclosing_role":"def","max_results":1},
            {"type":"symbol","pattern":"module.exports.send"},
            {"type":"text","pattern":"other.run","enclosing_role":"def"}
        ]});
        let cold = search(&ws, args.clone(), false).await;
        assert!(!cold.is_error, "{}", cold.text);
        assert!(
            cold.text.contains(symbol) && cold.text.contains(body),
            "{}",
            cold.text
        );
        assert_eq!(
            cold.text.matches("[def function run").count(),
            2,
            "{}",
            cold.text
        );
        assert!(
            cold.text.contains("d.js:1: function module::exports::send"),
            "{}",
            cold.text
        );
        assert!(cold.text.contains("filtered 1 ref"), "{}", cold.text);
        let indexed = search(&ws, args, true).await;
        assert_eq!(indexed.text, cold.text);
    }
}

#[tokio::test]
async fn exact_type_declaration_precedes_trait_and_inherent_impls() {
    let ws = TempWorkspace::new("declaration-before-impl");
    ws.write_file("a.rs", "impl Marker for Record {}\nimpl Record {}\n");
    ws.write_file("z.rs", "struct Record { value: u32 }\n");
    let args = json!({"queries":[
        {"type":"symbol","pattern":"Record","max_results":1},
        {"type":"text","pattern":"Record","definition_body":true,"max_results":1}
    ]});
    for indexed in [false, true] {
        let out = search(&ws, args.clone(), indexed).await;
        assert!(out.text.contains("z.rs:1: struct Record"), "{}", out.text);
        assert!(
            out.text.contains("[def struct Record]") && out.text.contains("value: u32"),
            "{}",
            out.text
        );
        assert!(!out.text.contains("[def impl"), "{}", out.text);
    }
}

#[tokio::test]
async fn symbol_cache_retains_owners_exports_and_inherited_test_status_across_pages() {
    let ws = TempWorkspace::new("ranked-rows");
    ws.write_file(
        "a.rs",
        "#[cfg(test)]\nmod checks {\n impl Registry { pub fn lookup() {} }\n}\n",
    );
    ws.write_file("b.rs", "#[tokio::test]\nasync fn lookup() {}\n");
    ws.write_file("examples/demo.rs", "impl Registry { pub fn lookup() {} }\n");
    let file = ws.write_file("z.rs", "impl Registry {\r\n pub fn lookup() {}\r\n}\r\n");
    let args = json!({"queries":[{"type":"symbol","pattern":"Registry::lookup","max_results":1}]});
    let first = search(&ws, args.clone(), true).await;
    assert!(
        first.text.contains("z.rs:2: fn Registry::lookup"),
        "{}",
        first.text
    );
    let state = first.structured_content.expect("ranked cursor");
    assert_eq!(state["remaining"], 2, "{state}");
    let next = state["cursor"]["arguments"].clone();
    let second = search(&ws, next.clone(), false).await;
    assert!(
        second
            .text
            .contains("examples/demo.rs:1: fn Registry::lookup"),
        "{}",
        second.text
    );
    let last_args =
        second.structured_content.expect("second cursor")["cursor"]["arguments"].clone();
    let last = search(&ws, last_args, true).await;
    assert!(
        last.text.contains("a.rs:3: fn checks::Registry::lookup"),
        "{}",
        last.text
    );
    assert_eq!(last.structured_content.expect("coverage")["complete"], true);
    let bare = search(
        &ws,
        json!({"queries":[{"type":"symbol","pattern":"lookup","max_results":1}]}),
        true,
    )
    .await;
    assert!(bare.text.contains("z.rs:2: fn lookup"), "{}", bare.text);

    let engine = WorkspaceEngine::global();
    let fingerprint = FileFingerprint::from_path(&file).expect("source fingerprint");
    let cached = engine
        .ast_cache()
        .get_symbol_index(&file, fingerprint)
        .expect("symbol rows");
    let row = cached
        .rows
        .iter()
        .find(|row| row.name == "lookup")
        .expect("method");
    assert_eq!(row.owner.as_deref(), Some("Registry"));
    assert_eq!(row.qualified_name, "Registry::lookup");
    assert_eq!(row.bare_name, "lookup");
    assert!(row.exported && !row.inline_test);
    let repeated = search(&ws, args, true).await;
    assert_eq!(repeated.text, first.text);
    assert!(Arc::ptr_eq(
        &cached,
        &engine
            .ast_cache()
            .get_symbol_index(&file, fingerprint)
            .expect("reused index")
    ));

    ws.write_file(
        "z.rs",
        "impl Registry {\n pub fn lookup() { changed(); }\n}\n",
    );
    engine.invalidate_paths(std::slice::from_ref(&file));
    let stale = search(&ws, next, true).await;
    assert!(
        stale.is_error && stale.text.contains("expected_rev"),
        "{}",
        stale.text
    );
}

#[tokio::test]
async fn symbol_catalog_reuses_live_text_and_rejects_replaced_or_invalidated_snapshots() {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cache = engine.ast_cache();
    let ws = TempWorkspace::new("symbol-catalog");
    let before = "fn before_token() {}\r\n";
    let after = "fn latest_token() {}\r\n";
    let path = ws.write_file("lib.rs", before);
    let repo = engine.get_or_create_repo(&ws.root);
    repo.sync_if_needed(false);
    let output = run_batch_search(
        json!({"queries":[{"type":"symbol","pattern":"token","file_type":"rust"}]}),
        &ws.root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(output.text.contains("fn before_token"), "{}", output.text);
    let token = cache.read_token();
    let (mut candidate, text, stamp) = {
        let state = repo.read_state();
        let file = &state.files[state.path_to_idx["lib.rs"]];
        let text = file.text.as_ref().expect("symbol-only scope loaded in RAM");
        (
            SymbolTarget::from_catalog(file, file.rel_posix.clone(), token),
            Arc::clone(text),
            file.stamp,
        )
    };
    if stamp != FileChangeStamp::default() {
        let (version, snapshot) = candidate.live_snapshot(1024).expect("live catalog text");
        assert!(Arc::ptr_eq(&text, snapshot));
        assert_eq!(version.token, token);
    }
    assert!(candidate.live_snapshot(1).is_none());
    let fingerprint = FileFingerprint::from_path(&path).expect("fingerprint");
    let cached = cache
        .get_symbol_index(&path, fingerprint)
        .expect("cached rows");
    let read = |target: &SymbolTarget| {
        file_index(target, 1024, &TreeSitterAstAnalyzer, Some(cache)).expect("symbol index")
    };
    assert!(Arc::ptr_eq(&cached, &read(&candidate)));
    if candidate.live_snapshot(1024).is_some() {
        cache.invalidate_path(&path);
        assert_eq!(read(&candidate).rows[0].name, "before_token");
        assert!(cache.get_symbol_index(&path, fingerprint).is_none());
    }
    let mtime = path
        .metadata()
        .expect("metadata")
        .modified()
        .expect("mtime");
    std::fs::rename(&path, path.with_extension("previous")).expect("retain old identity");
    ws.write_file("lib.rs", after);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("replacement")
        .set_modified(mtime)
        .expect("restore mtime");
    assert_eq!(FileFingerprint::from_path(&path), Some(fingerprint));
    assert!(candidate.live_snapshot(1024).is_none());
    assert_eq!(read(&candidate).rows[0].name, "latest_token");
    candidate.snapshot.as_mut().expect("snapshot").0.stamp = FileChangeStamp::default();
    assert!(candidate.live_snapshot(1024).is_none());
    assert_eq!(
        read(&candidate).source_rev,
        agyrs_core::rev::content_rev("fn latest_token() {}\n")
    );
}

#[test]
fn catalog_symbol_index_reuses_bundle_and_guards_publication_with_read_token() {
    let ws = TempWorkspace::new("catalog-symbol-version");
    let source = "fn stored() {}\n";
    let path = ws.write_file("lib.rs", source);
    let target = TargetFile {
        abs: agyrs_core::paths::canonicalize_best_effort(&path),
        rel: "lib.rs".to_owned(),
    };
    let engine = WorkspaceEngine::new_default();
    let cache = engine.ast_cache();
    let token = cache.read_token();
    let (_, fingerprint, stamp) =
        agyrs_core::workspace::read_stamped_text_auto_gb(&target.abs, 1024).expect("live snapshot");
    let analyzer = MockAstAnalyzer::new();
    let symbols = cache.get_or_compute_bundle_for_read(
        &target.abs,
        fingerprint,
        source,
        &analyzer,
        AstBundleRequest {
            symbols: true,
            noise_spans: true,
            imports: false,
        },
        (token, stamp),
    );
    assert!(symbols.symbols.is_some() && symbols.noise_spans.is_some());
    let lookup = |text: &str, read| {
        cache.get_or_compute_catalog_symbol_index(
            &target.abs,
            fingerprint,
            text,
            &analyzer,
            read,
            |rev, symbols| build_index(&target, text, rev, symbols),
        )
    };
    let first = lookup(source, (token, stamp));
    assert_eq!(first.rows[0].name, "stored");
    assert!(Arc::ptr_eq(&first, &lookup(source, (token, stamp))));
    assert_eq!(analyzer.call_count(), 1);
    assert!(
        cache
            .get_cached_bundle_canonical(
                &target.abs,
                fingerprint,
                AstBundleRequest {
                    noise_spans: true,
                    ..Default::default()
                }
            )
            .is_some()
    );
    let other = lookup("fn newer_() {}\n", (token, FileChangeStamp::default()));
    assert_eq!(other.rows[0].name, "newer_");
    assert!(Arc::ptr_eq(&first, &lookup(source, (token, stamp))));
    cache.invalidate_path(&path);
    assert_eq!(lookup(source, (token, stamp)).rows[0].name, "stored");
    assert!(cache.get_symbol_index(&path, fingerprint).is_none());
    let fresh = lookup(source, (cache.read_token(), stamp));
    assert!(Arc::ptr_eq(
        &fresh,
        &cache
            .get_symbol_index(&path, fingerprint)
            .expect("fresh rows")
    ));
}

#[tokio::test]
async fn shared_long_prefix_does_not_conflate_symbols_or_definition_bodies() {
    let ws = TempWorkspace::new("long-identifier");
    let prefix = "a".repeat(110);
    let target = format!("{prefix}Right");
    let source = format!("fn {prefix}Wrong() {{}}\nfn {target}() {{\n    right_body();\n}}\n");
    ws.write_file("lib.rs", &source);
    let args = json!({"queries":[
        {"type":"symbol","pattern":target, "max_line_chars":80},
        {"type":"text","pattern":target, "definition_body":true}
    ]});
    for indexed in [false, true] {
        let out = search(&ws, args.clone(), indexed).await;
        let hit = out
            .text
            .lines()
            .find(|line| line.starts_with("lib.rs:2: fn "))
            .expect("long name");
        assert!(hit.ends_with("Right") && hit.chars().count() <= 80, "{hit}");
        assert!(
            out.text.contains("(1 def, 0 ref)") && out.text.contains("right_body();"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains(&format!("[rev:{}]", agyrs_core::rev::content_rev(&source)))
        );
        assert!(!out.text.contains("Wrong"), "{}", out.text);
    }
}
