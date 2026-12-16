//! End-to-end preview checks exercise the analyzer without Git, LSP or writes.
use super::TempDirGuard;
use crate::run_analyze;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

async fn preview(ws: &TempDirGuard, patch: &str, max_chars: usize) -> ToolOutput {
    run_analyze(
        json!({
            "action": "patch_impact",
            "patch": patch,
            "with_tests": true,
            "max_chars": max_chars,
        }),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await
}

#[tokio::test]
async fn patch_impact_reads_callers_and_tests_from_the_proposed_tree() {
    let ws = TempDirGuard::new("patch-preview");
    let input = "\u{feff}export function greet() {\r\n  return 1;\r\n}\r\n";
    ws.write("api.ts", input);
    ws.write("removed.ts", "greet('removed-call');\n");
    ws.write("move.ts", "greet('before-move');\n");
    ws.write("consumer.ts", "greet('before-edit');\n");
    ws.write(
        "old.test.ts",
        "import {greet} from './api';\ngreet('obsolete-test');\n",
    );
    ws.write(
        "indirect.test.ts",
        "import {greet} from './api';\ngreet('survives');\n",
    );
    let patch = "*** Begin Patch
*** Update File: api.ts
@@
-export function greet() {
+export function greet(name: string) {
@@   return 1;
-}
+}
*** End of File
*** Update File: move.ts
*** Move to: renamed.ts
@@
-greet('before-move');
+greet('after-move');
*** Update File: consumer.ts
@@
-greet('before-edit');
+greet('after-edit');
*** Delete File: removed.ts
*** Delete File: old.test.ts
*** Add File: sub/new.test.ts
+import {greet} from '../api';
+greet('added-call');
*** End Patch";
    let out = preview(&ws, patch, 12000).await;
    assert!(!out.is_error, "{}", out.text);
    for needle in [
        "Patch Impact",
        "SIG CHANGED",
        "after-edit",
        "after-move",
        "added-call",
        "api.ts rev=",
        "indirect.test.ts [dependent]",
        "sub/new.test.ts [changed test]",
    ] {
        assert!(out.text.contains(needle), "missing {needle}: {}", out.text);
    }
    for stale in [
        "before-edit",
        "before-move",
        "removed-call",
        "obsolete-test",
    ] {
        assert!(!out.text.contains(stale), "{stale}: {}", out.text);
    }
    assert_eq!(
        std::fs::read(ws.path().join("api.ts")).unwrap(),
        input.as_bytes()
    );
    assert!(ws.path().join("removed.ts").exists());
    assert!(ws.path().join("move.ts").exists());
    assert!(!ws.path().join("renamed.ts").exists());
    assert!(!ws.path().join("sub").exists());
    assert_eq!(std::fs::read_dir(ws.path()).unwrap().count(), 6);
    let tiny = preview(&ws, patch, 90).await;
    assert!(
        !tiny.is_error && tiny.text.chars().count() <= 90,
        "{}",
        tiny.text
    );
    assert_eq!(tiny.structured_content.unwrap()["results_omitted"], true);
    assert!(!tiny.text.contains("spilled"));
}

#[tokio::test]
async fn patch_impact_rejects_stale_conflicting_and_escaping_sections() {
    let ws = TempDirGuard::new("invalid-patch");
    ws.write("lib.rs", "fn original() {}\n");
    for body in [
        "*** Update File: lib.rs\n@@\n-fn stale() {}\n+fn replaced() {}",
        "*** Delete File: lib.rs\n*** Update File: LIB.rs\n@@\n+extra",
        "*** Add File: a.rs\n+x\n*** Add File: a.rs/sub.rs\n+y",
        "*** Add File: lib.rs\n+x",
        "*** Add File: ../outside.rs\n+x",
        "*** Add File: lib.rs:stream\n+x",
        "*** Add File: con.txt\n+x",
        "*** Update File: lib.rs\n@@\n-1\n-2\n+3\n*** End of File",
        "*** Update File: lib.rs\n@@\n+before\n@@invalid\n+after",
    ] {
        let out = preview(
            &ws,
            &format!("*** Begin Patch\n{body}\n*** End Patch"),
            1000,
        )
        .await;
        assert!(
            out.is_error && !out.text.contains("worker panicked"),
            "{body}: {}",
            out.text
        );
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("lib.rs")).unwrap(),
        "fn original() {}\n"
    );
}

#[tokio::test]
async fn patch_impact_reports_syntax_gaps_on_both_sides() {
    let ws = TempDirGuard::new("patch-syntax");
    ws.write("old.ts", "export function old( {\n");
    let patch = "*** Begin Patch
*** Update File: old.ts
@@
-export function old( {
+export function fixed() {}
*** Add File: broken.ts
+export function broken( {
*** End Patch";
    let out = preview(&ws, patch, 4000).await;
    assert!(!out.is_error, "{}", out.text);
    for needle in ["[partial]", "before old.ts:", "after broken.ts:", "fixed"] {
        assert!(out.text.contains(needle), "missing {needle}: {}", out.text);
    }
    let metadata = out.structured_content.unwrap();
    assert_eq!(metadata["scan_complete"], false);
    assert!(
        metadata["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("syntax_error"))
    );
    assert!(!ws.path().join("broken.ts").exists());
}

#[tokio::test]
async fn patch_impact_keeps_the_original_search_position_after_an_append() {
    let ws = TempDirGuard::new("patch-append");
    ws.write("api.ts", "    export function old() {}  \n");
    let patch = "*** Begin Patch
*** Update File: api.ts
@@
+export function tail() {}
@@
-export function old() {}
+export function replacement() {}
*** End Patch";
    let out = preview(&ws, patch, 4000).await;
    assert!(!out.is_error, "{}", out.text);
    for needle in ["old", "replacement", "tail", "+2/-1"] {
        assert!(out.text.contains(needle), "missing {needle}: {}", out.text);
    }
}

#[tokio::test]
async fn patch_impact_inserts_after_the_anchor_and_keeps_bare_appends_at_eof() {
    let ws = TempDirGuard::new("patch-anchored-insert");
    let input = "export function greet() {\r\n  return 1;\r\n}\r\n";
    ws.write("api.ts", input);
    let patch = "*** Begin Patch
*** Update File: api.ts
@@ export function greet() {
+  log();
@@
+export function tail() {}
*** End Patch";
    let out = preview(&ws, patch, 4000).await;
    assert!(!out.is_error, "{}", out.text);
    for needle in ["greet [body]", "tail (L5)", "+2/-0"] {
        assert!(out.text.contains(needle), "missing {needle}: {}", out.text);
    }
    assert_eq!(
        std::fs::read(ws.path().join("api.ts")).unwrap(),
        input.as_bytes()
    );
}

#[tokio::test]
async fn patch_impact_reserves_whole_source_versions_under_both_limits() {
    let ws = TempDirGuard::new("patch-revision-budget");
    let mut patch = String::from("*** Begin Patch\n");
    let mut rows = Vec::new();
    for i in 0..6 {
        let path = format!("模块{i}.ts");
        let source = format!("export function greet{i}() {{}}\n");
        ws.write(&path, &source);
        patch.push_str(&format!("*** Delete File: {path}\n"));
        let rev = agyrs_core::rev::content_rev(&source);
        rows.push(format!("- {path} rev={rev}"));
    }
    patch.push_str("*** End Patch");
    for (max_chars, max_bytes, all_fit) in [
        (330, 4000, true),
        (4000, 250, true),
        (90, 4000, false),
        (45, 4000, false),
        (4000, 100, false),
    ] {
        let out = run_analyze(
            json!({"action":"patch_impact", "patch":patch, "with_tests":true, "max_chars":max_chars}),
            ws.path(),
            ToolRuntimeConfig {
                inline_max_bytes: max_bytes,
                ..Default::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.chars().count() <= max_chars, "{}", out.text);
        assert!(out.text.len() <= max_bytes, "{}", out.text);
        let shown: Vec<_> = out.text.lines().filter(|s| s.contains(" rev=")).collect();
        assert!(!shown.is_empty(), "{}", out.text);
        assert_eq!(shown.len() == rows.len(), all_fit, "{}", out.text);
        assert_eq!(shown, rows[..shown.len()], "{}", out.text);
        let meta = out.structured_content.unwrap();
        assert_eq!(meta["complete"], false);
        assert_eq!(meta["results_omitted"], true);
        assert_eq!(
            meta["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("source_versions_omitted")),
            !all_fit,
            "{}",
            out.text
        );
        if !all_fit {
            assert!(out.text.contains("[partial]"), "{}", out.text);
        }
    }
}

#[tokio::test]
async fn patch_impact_reserves_versions_through_the_mcp_wire_clamp() {
    use agyrs_core::budget::clamp_tool_output_to_wire_bytes;

    const INLINE: usize = 1024;
    let ws = TempDirGuard::new("patch-wire-budget");
    for count in [8, 10, 12, 18] {
        let mut patch = String::from("*** Begin Patch\n");
        let mut rows = Vec::new();
        for i in 0..count {
            let path = format!("src/长路径/module_{i:02}_with_a_long_name.ts");
            let source = format!("export function f{i}() {{}}\n");
            ws.write(&path, &source);
            patch.push_str(&format!(
                "*** Update File: {path}\n@@\n-{source}+export function f{i}(s = \"test\") {{}}\n"
            ));
            let rev = agyrs_core::rev::content_rev(&source);
            rows.push(format!("- {path} rev={rev}"));
        }
        patch.push_str("*** End Patch");
        let out = run_analyze(
            json!({"action":"patch_impact", "patch":patch, "with_tests":true, "max_chars":INLINE}),
            ws.path(),
            ToolRuntimeConfig {
                spill_enabled: true,
                ..ToolRuntimeConfig::with_inline_max_bytes(INLINE)
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            !out.is_error && !out.text.contains("spilled"),
            "{}",
            out.text
        );
        let wire = clamp_tool_output_to_wire_bytes(out.clone(), INLINE);
        assert_eq!(wire, out);
        let shown: Vec<_> = wire.text.lines().filter(|s| s.contains(" rev=")).collect();
        // Each escaped row costs 64 bytes. Ten rows fit with the envelope,
        // metadata and partial marker, but an eleventh does not.
        assert_eq!(shown, rows[..count.min(10)], "{}", wire.text);
        let meta = wire.structured_content.unwrap();
        assert_eq!(meta["complete"], false);
        assert_eq!(meta["results_omitted"], true);
        assert_eq!(
            meta["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("source_versions_omitted")),
            shown.len() < count,
            "{}",
            wire.text
        );
    }
}

#[tokio::test]
async fn patch_impact_reports_skipped_grammars_in_unchanged_files() {
    let ws = TempDirGuard::new("patch-grammar");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write(
        "Consumer.cs",
        "class Consumer { void Call() { greet(); } }\n",
    );
    ws.write("GreetingTests.cs", "class GreetingTests {}\n");
    ws.write("consumer.php", "<?php greet();\n");
    ws.write("consumer.rb", "greet()\n");
    let patch = "*** Begin Patch
*** Update File: api.ts
@@
-export function greet() {}
+export function greet(name: string) {}
*** End Patch";
    let out = preview(&ws, patch, 4000).await;
    let full = cfg!(feature = "full");
    assert!(!out.is_error, "{}", out.text);
    for language in ["c-sharp", "php", "ruby"] {
        assert_eq!(
            out.text.matches(&format!("grammar '{language}'")).count(),
            usize::from(!full),
            "{}",
            out.text
        );
    }
    let metadata = out.structured_content.unwrap();
    assert_eq!(metadata["scan_complete"], full, "{}", out.text);
    assert_eq!(
        metadata["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("missing_grammar")),
        !full
    );
}

#[tokio::test]
async fn patch_impact_keeps_missing_grammar_notice_under_tight_budget() {
    let ws = TempDirGuard::new("patch-grammar-tight");
    let source = "class Api { void Greet() {} }\n";
    ws.write("Api.cs", source);
    let rev = agyrs_core::rev::content_rev(source);
    let patch = "*** Begin Patch
*** Update File: Api.cs
@@
-class Api { void Greet() {} }
+class Api { void Greet(string name) {} }
*** End Patch";
    let full = cfg!(feature = "full");
    for (with_tests, max_chars) in [(false, 260), (true, 300)] {
        let out = run_analyze(
            json!({
                "action": "patch_impact",
                "patch": patch,
                "with_callers": false,
                "with_tests": with_tests,
                "max_chars": max_chars,
            }),
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(
            out.text.contains(&format!("- Api.cs rev={rev}")),
            "{}",
            out.text
        );
        let metadata = out.structured_content.unwrap();
        if full {
            assert_eq!(metadata["scan_complete"], true, "{}", out.text);
            assert!(!out.text.contains("grammar 'c-sharp'"), "{}", out.text);
        } else {
            assert!(
                out.text.contains("[partial]") && out.text.contains("grammar 'c-sharp'"),
                "{}",
                out.text
            );
            assert_eq!(metadata["scan_complete"], false, "{}", out.text);
            assert!(
                metadata["reasons"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("missing_grammar")),
                "{}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn patch_impact_ignores_removed_pnpm_workspace_when_ranking_tests() {
    let ws = TempDirGuard::new("patch-pnpm");
    ws.write("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
    ws.write(
        "packages/api/package.json",
        r#"{"name":"@example/api","main":"index.ts"}"#,
    );
    ws.write("packages/api/index.ts", "export function greet() {}\n");
    ws.write(
        "consumer.test.ts",
        "import {greet} from '@example/api';\ngreet();\n",
    );
    let update = "*** Update File: packages/api/index.ts
@@
-export function greet() {}
+export function greet(name: string) {}";
    let baseline = preview(
        &ws,
        &format!("*** Begin Patch\n{update}\n*** End Patch"),
        4000,
    )
    .await;
    assert!(
        baseline.text.contains("consumer.test.ts [dependent]"),
        "{}",
        baseline.text
    );
    let patch =
        format!("*** Begin Patch\n{update}\n*** Delete File: pnpm-workspace.yaml\n*** End Patch");
    let out = preview(&ws, &patch, 4000).await;
    assert!(
        !out.is_error && out.text.contains("[partial] Configuration changed"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("consumer.test.ts [dependent]"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("No matching tests"), "{}", out.text);
    assert_eq!(out.structured_content.unwrap()["scan_complete"], false);
}

#[tokio::test]
async fn patch_impact_reports_incomplete_test_scan_in_plain_text() {
    let ws = TempDirGuard::new("patch-oversized");
    ws.write("api.test.ts", &"x".repeat(1024 * 1024 + 1));
    let patch = "*** Begin Patch\n*** Add File: api.ts\n+export function greet() {}\n*** End Patch";
    let out = run_analyze(
        json!({"action":"patch_impact", "patch":patch, "with_tests":true, "with_callers":false}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("[partial]"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("No matching tests"), "{}", out.text);
    assert_eq!(out.structured_content.unwrap()["scan_complete"], false);
}

#[tokio::test]
async fn patch_impact_bounds_errors_by_characters_and_utf8_bytes() {
    let ws = TempDirGuard::new("patch-error-budget");
    let patch = format!(
        "*** Begin Patch\n*** Add File: {}?.ts\n+bad\n*** End Patch",
        "中".repeat(200)
    );
    for (max_chars, max_bytes) in [(90, 4000), (4000, 120)] {
        let out = run_analyze(
            json!({"action":"patch_impact", "patch":patch, "max_chars":max_chars}),
            ws.path(),
            ToolRuntimeConfig {
                inline_max_bytes: max_bytes,
                ..Default::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.is_error && out.text.starts_with("patch_impact"),
            "{}",
            out.text
        );
        assert!(out.text.chars().count() <= max_chars, "{}", out.text);
        assert!(out.text.len() <= max_bytes, "{}", out.text);
    }
    for args in [
        json!({"action":"patch_impact", "max_chars":12}),
        json!({"action":"patch_impact", "patch":patch, "with_tests":"bad", "max_chars":12}),
    ] {
        let out = run_analyze(
            args,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.is_error && out.text.chars().count() <= 12,
            "{}",
            out.text
        );
    }
}
