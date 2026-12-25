//! End-to-end preview checks exercise the analyzer without Git, LSP or writes.
mod regressions;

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
    let full = true;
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
    let full = true;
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

fn block(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

const SIGNATURE: &str = "*** Update File: api.ts
@@
-export function greet() {}
+export function greet(name: string) {}";

#[tokio::test]
async fn joint_preview_cross_patch_calls() {
    let ws = TempDirGuard::new("joint-calls");
    let source = "export function greet() {}\n";
    ws.write("api.ts", source);
    let mut failures = Vec::new();
    for (definition, call, expected) in [
        ("*** Delete File: api.ts", "greet();", "removed symbol"),
        (SIGNATURE, "greet();", "arity mismatch"),
        (SIGNATURE, "greet('Ada');", "arity matches"),
        (SIGNATURE, "greet(...args);", "check signature"),
    ] {
        let caller = format!("*** Add File: use.test.ts\n+import {{greet}} from './api';\n+{call}");
        for body in [definition, &caller] {
            let single = preview(&ws, &block(body), 12000).await;
            assert!(!single.is_error, "{}", single.text);
            assert!(!single.text.contains("P1 -> P2"));
        }
        let flat = preview(&ws, &block(&format!("{definition}\n{caller}")), 12000).await;
        assert!(!flat.is_error && flat.text.contains(call), "{}", flat.text);
        let patch = format!("{}\n{}", block(definition), block(&caller));
        let out = preview(&ws, &patch, 12000).await;
        if out.is_error
            || !out
                .text
                .contains(&format!("P1 -> P2 {expected}: greet at use.test.ts:2"))
            || out.text.matches("use.test.ts [changed test]").count() != 1
            || !out.text.contains("api.ts rev=")
        {
            failures.push(format!("{expected}: {}", out.text));
        }
        assert!(!ws.path().join("use.test.ts").exists());
        assert_eq!(
            std::fs::read_to_string(ws.path().join("api.ts")).unwrap(),
            source
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn joint_preview_merges_independent_ranges_on_one_base() {
    let ws = TempDirGuard::new("joint-ranges");
    ws.write(
        "api.ts",
        "export function greet() {}\nexport function wave() {}\n",
    );
    let second = "*** Update File: api.ts\n@@\n-export function wave() {}\n+export function wave(x: number) {}";
    for (a, b) in [(second, SIGNATURE), (SIGNATURE, second)] {
        let flat = preview(&ws, &block(&format!("{a}\n{b}")), 12000).await;
        assert!(flat.is_error && flat.text.contains("duplicate patch path"));
        let patch = format!("{}\r\n{}", block(a), block(b));
        let out = preview(&ws, &patch, 12000).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(out.text.matches("api.ts rev=").count(), 1);
        assert_eq!(out.text.matches("SIG CHANGED").count(), 2, "{}", out.text);
    }
}

#[tokio::test]
async fn joint_preview_conflicts_name_both_blocks() {
    let ws = TempDirGuard::new("joint-conflict");
    ws.write("api.ts", "export function greet() {}\n");
    for (a, b) in [
        (SIGNATURE, SIGNATURE),
        (SIGNATURE, "*** Delete File: api.ts"),
        (
            "*** Update File: api.ts\n@@\n+// A",
            "*** Update File: api.ts\n@@\n+// B",
        ),
        (
            "*** Update File: api.ts\n*** Move to: new.ts",
            "*** Add File: NEW.ts\n+// B",
        ),
    ] {
        let out = preview(&ws, &format!("{}\n{}", block(a), block(b)), 12000).await;
        assert!(
            out.is_error && out.text.contains("conflict P1/P2"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_distinguishes_modules_and_unchanged_calls() {
    let ws = TempDirGuard::new("joint-bindings");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("other.ts", "export function greet() {}\n");
    ws.write("old.ts", "import {greet} from './api';\ngreet();\n");
    let caller = block(
        "*** Add File: use.ts\n+import {greet} from './other';\n+greet();\n*** Update File: old.ts\n@@\n+// comment",
    );
    for definition in [SIGNATURE, "*** Delete File: api.ts"] {
        let patch = format!("{caller}\n{}", block(definition));
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            !out.is_error && !out.text.contains("P2 -> P1"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_tracks_shifted_lines_and_rejects_chaining() {
    let ws = TempDirGuard::new("joint-shift");
    ws.write("api.ts", "export function greet() {}\n// old\n");
    let caller = block("*** Update File: api.ts\n@@\n-// old\n+greet();");
    let definition = block(&SIGNATURE.replace("+export", "+// header\n+export"));
    let out = preview(&ws, &format!("{caller}\n{definition}"), 12000).await;
    assert!(
        out.text
            .contains("P2 -> P1 arity mismatch: greet at api.ts:3"),
        "{}",
        out.text
    );
    let stale = block("*** Update File: api.ts\n@@\n-greet();\n+greet('Ada');");
    for tail in [
        stale,
        block(""),
        "*** Begin Patch".into(),
        block("*** Add File: ../escape.ts\n+x"),
    ] {
        let out = preview(&ws, &format!("{caller}\n{tail}"), 12000).await;
        assert!(
            out.is_error && !out.text.contains("panicked"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_tracks_moves_and_forwarded_calls() {
    let ws = TempDirGuard::new("joint-move");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("index.ts", "export {greet} from './api';\n");
    let moved = SIGNATURE.replace("api.ts", "api.ts\n*** Move to: next.ts");
    for (def, module, label) in [
        (SIGNATURE, "index", "check signature"),
        (
            "*** Delete File: api.ts",
            "index",
            "check removed symbol binding",
        ),
        (&moved, "next", "arity mismatch"),
        (&moved, "api", "check moved import"),
    ] {
        let caller = block(&format!(
            "*** Add File: use.ts\n+import {{greet}} from './{module}';\n+greet();"
        ));
        let out = preview(&ws, &format!("{}\n{caller}", block(def)), 12000).await;
        assert!(
            out.text.contains(&format!("P1 -> P2 {label}: greet")),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_attributes_deletion_without_owning_adjacent_calls() {
    let ws = TempDirGuard::new("joint-deleted-parameter");
    ws.write(
        "api.ts",
        "export function greet(\n  name: string\n) {}\n// tail\n",
    );
    let a = block("*** Update File: api.ts\n@@\n-  name: string");
    let b = block("*** Update File: api.ts\n@@\n-// tail\n+// end");
    let c = block("*** Add File: use.ts\n+import {greet} from './api';\n+greet('Ada');");
    let out = preview(&ws, &format!("{a}\n{b}\n{c}"), 12000).await;
    assert!(
        out.text.contains("P1 -> P3 ") && out.text.contains("greet at use.ts:2"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn joint_preview_guards_base_context_and_anchors() {
    let ws = TempDirGuard::new("joint-anchors");
    ws.write("a.ts", "// start\n// end\n");
    let a = block("*** Update File: a.ts\n@@\n-// start");
    for header in ["@@ // start", "@@\n // start"] {
        let b = block(&format!("*** Update File: a.ts\n{header}\n+// extra"));
        let out = preview(&ws, &format!("{a}\n{b}"), 12000).await;
        assert!(
            out.is_error && out.text.contains("conflict P1/P2"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_avoids_unrelated_members_and_tsx_imports() {
    let ws = TempDirGuard::new("joint-receiver");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("other.ts", "export function greet() {}\n");
    let a = block("*** Delete File: api.ts");
    for body in [
        "import {greet} from './other';\n+greet();",
        "import * as other from './other';\n+other.greet();",
        "import {greet} from './api';\n+obj.greet();",
    ] {
        let b = block(&format!("*** Add File: use.tsx\n+{body}"));
        let out = preview(&ws, &format!("{a}\n{b}"), 12000).await;
        assert!(
            !out.is_error && !out.text.contains("P1 -> P2"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_resolves_namespace_and_bounds_hints() {
    let ws = TempDirGuard::new("joint-namespace");
    ws.write(
        "api.ts",
        "export function greet() {}\nexport function wave() {}\n",
    );
    let a = block("*** Delete File: api.ts");
    let b = block(&format!(
        "*** Add File: use.tsx\n+import * as api from './api';{}",
        "\n+api.greet();\n+api.wave();".repeat(8)
    ));
    let out = preview(&ws, &format!("{a}\n{b}"), 12000).await;
    assert_eq!(
        out.text.matches("P1 -> P2 removed symbol").count(),
        12,
        "{}",
        out.text
    );
    assert!(out.text.contains("[partial]") && out.text.contains("api.ts rev="));
    assert!(
        out.structured_content.unwrap()["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("joint_hint_limit"))
    );
}

fn joint_caller(def: &str, body: &str) -> String {
    format!(
        "{}\n{}",
        block(def),
        block(&format!(
            "*** Add File: z.ts\n+{}",
            body.replace('\n', "\n+")
        ))
    )
}

#[tokio::test]
async fn joint_risk_precedes_caller_sampling_and_output_truncation() {
    let ws = TempDirGuard::new("joint-sampling");
    ws.write("api.ts", "export function greet() {}\n");
    let patch = joint_caller(SIGNATURE, "import {greet} from './api';\ngreet();");
    for n in [0, 8, 30, 100] {
        ws.write(
            "a.ts",
            &format!(
                "import {{greet}} from './api';\n{}",
                "greet('Ada');\n".repeat(n)
            ),
        );
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            out.text
                .contains("P1 -> P2 arity mismatch: greet at z.ts:2"),
            "n={n}: {}",
            out.text
        );
        if n >= 8 {
            assert!(
                out.text.contains("more callers") && !out.text.contains("- z.ts:2: greet();"),
                "{}",
                out.text
            );
        }
    }
    let out = preview(&ws, &patch, 190).await;
    assert!(
        out.text.contains("P1 -> P2 arity mismatch")
            && out.text.contains("api.ts rev=")
            && out.text.chars().count() <= 190,
        "{}",
        out.text
    );
    assert!(
        out.structured_content.unwrap()["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("output_budget"))
    );
}

#[tokio::test]
async fn joint_risk_uses_actual_calls_not_snippets() {
    let ws = TempDirGuard::new("joint-sites");
    ws.write("api.ts", "export function greet() {}\n");
    let long = format!("/*{}*/ greet();", "界".repeat(150));
    for (line, expected) in [
        ("obj.greet(); greet();", true),
        ("/* obj.greet() */ greet();", true),
        ("/* greet() */ obj.greet();", false),
        ("const s='greet()'; obj.greet();", false),
        ("function run(greet: () => void) { greet(); }", false),
        ("greet('ok'); greet();", true),
        (&long, true),
    ] {
        let patch = joint_caller(
            SIGNATURE,
            &format!("import {{greet}} from './api';\n{line}"),
        );
        let out = preview(&ws, &patch, 12000).await;
        assert!(!out.is_error, "{}", out.text);
        if expected {
            assert!(
                out.text
                    .contains("P1 -> P2 arity mismatch: greet at z.ts:2"),
                "{line}: {}",
                out.text
            );
        } else {
            assert!(!out.text.contains("P1 -> P2"), "{line}: {}", out.text);
        }
    }
}

#[tokio::test]
async fn joint_risk_follows_named_imports_and_one_hop() {
    let ws = TempDirGuard::new("joint-alias");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("other.ts", "export function greet() {}\n");
    ws.write("index.ts", "export {greet as welcome} from './api';\n");
    for (module, name, expected) in [
        ("api", "greet", true),
        ("index", "welcome", true),
        ("other", "greet", false),
    ] {
        let patch = joint_caller(
            SIGNATURE,
            &format!("import {{ {name} as hi }} from './{module}';\nhi();"),
        );
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            !out.is_error && out.text.contains("P1 -> P2") == expected,
            "{module}: {}",
            out.text
        );
        if expected {
            assert!(
                out.text.contains("arity mismatch") && out.text.contains("z.ts:2"),
                "{}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn joint_risk_checks_imports_without_symbol_changes() {
    let ws = TempDirGuard::new("joint-paths");
    ws.write("api.ts", "export function greet() {}\n");
    let moved = "*** Update File: api.ts\n*** Move to: next.ts";
    for (def, label) in [
        (moved, "check moved import"),
        ("*** Delete File: api.ts", "check deleted import"),
    ] {
        for line in [
            "import './api';",
            "export {greet} from './api';",
            "import {greet as hi} from './api';",
        ] {
            let patch = joint_caller(def, line);
            let out = preview(&ws, &patch, 12000).await;
            assert!(
                !out.is_error
                    && out.text.contains(label)
                    && out.text.contains("z.ts:1")
                    && out.text.contains("api.ts rev="),
                "{}",
                out.text
            );
        }
    }
    let patch = joint_caller(moved, "import {greet} from './next';\ngreet();");
    let out = preview(&ws, &patch, 12000).await;
    assert!(
        !out.is_error && !out.text.contains("check moved import"),
        "{}",
        out.text
    );
    assert!(!ws.path().join("next.ts").exists() && !ws.path().join("z.ts").exists());
}

#[tokio::test]
async fn joint_risk_normalizes_reverse_overlap() {
    let ws = TempDirGuard::new("joint-order");
    ws.write("a.ts", "// a\n// b\n");
    let first = block("*** Update File: a.ts\n@@\n-// b");
    let second = block("*** Update File: a.ts\n@@\n-// a\n-// b");
    let out = preview(&ws, &format!("{first}\n{second}"), 1000).await;
    assert!(
        out.is_error && out.text.contains("conflict P1/P2 at base line 2"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn joint_risk_keeps_late_mismatches_and_respects_caller_switch() {
    let ws = TempDirGuard::new("joint-cap");
    ws.write("api.ts", "export function greet() {}\n");
    let body = format!(
        "import {{greet}} from './api';\n{}greet();",
        "greet('ok');\n".repeat(20)
    );
    let patch = joint_caller(SIGNATURE, &body);
    for enabled in [true, false] {
        let out = run_analyze(
            json!({
                "action": "patch_impact",
                "patch": patch,
                "max_callers_per_symbol": 1,
                "with_callers": enabled
            }),
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        if enabled {
            assert!(
                out.text
                    .starts_with("- P1 -> P2 arity mismatch: greet at z.ts:22"),
                "{}",
                out.text
            );
            assert!(
                out.text.contains("More cross-patch hints omitted"),
                "{}",
                out.text
            );
        } else {
            assert!(!out.text.contains("P1 -> P2"), "{}", out.text);
        }
    }
}

#[tokio::test]
async fn joint_risk_obeys_live_imports_and_explicit_exports() {
    let ws = TempDirGuard::new("joint-forward");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("other.ts", "export function greet() {}\n");
    let patch = joint_caller(SIGNATURE, "import {greet} from './index';\ngreet();");
    for (source, linked) in [
        ("export * from './api';", true),
        ("export * from './api';\nexport function greet() {}", false),
        ("export {greet} from './other';", false),
        ("export * as other from './api';", false),
    ] {
        ws.write("index.ts", source);
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            !out.is_error && out.text.contains("P1 -> P2") == linked,
            "{source}: {}",
            out.text
        );
    }
    ws.write("api/index.ts", "export function greet() {}\n");
    let patch = joint_caller(
        "*** Delete File: api.ts",
        "import {greet} from './api';\ngreet();",
    );
    let out = preview(&ws, &patch, 12000).await;
    assert!(
        !out.is_error
            && !out.text.contains("deleted import")
            && !out.text.contains("removed symbol"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn joint_risk_observes_rust_calls_before_the_display_limit() {
    let ws = TempDirGuard::new("joint-rust");
    ws.write(
        "api.rs",
        "pub fn greet() {}\nfn first() { greet(); }\n// last\n",
    );
    let def =
        block("*** Update File: api.rs\n@@\n-pub fn greet() {}\n+pub fn greet(name: &str) {}");
    let caller = block("*** Update File: api.rs\n@@\n-// last\n+fn last() { greet(); }");
    let out = run_analyze(
        json!({
            "action":"patch_impact",
            "patch":format!("{def}\n{caller}"),
            "max_callers_per_symbol":1
        }),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !out.is_error
            && out
                .text
                .contains("P1 -> P2 check signature: greet at api.rs:3")
            && out.text.contains("more callers")
            && !out.text.contains("- api.rs:3: fn last"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn joint_risk_distinguishes_default_from_named_imports() {
    let ws = TempDirGuard::new("joint-default");
    ws.write(
        "api.ts",
        "export function greet() {}\nexport default function other() {}\n",
    );
    for (clause, linked) in [
        ("greet", false),
        ("{greet}", true),
        ("other, {greet}", true),
    ] {
        let patch = joint_caller(
            SIGNATURE,
            &format!("import {clause} from './api';\ngreet();"),
        );
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            !out.is_error && out.text.contains("P1 -> P2") == linked,
            "{clause}: {}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_risk_prioritizes_stale_paths_over_uncertain_calls() {
    let ws = TempDirGuard::new("joint-uncertain");
    ws.write("api.ts", "export function greet() {}\n");
    ws.write("old.ts", "export const flag=1;\n");
    let first = format!("{SIGNATURE}\n*** Update File: old.ts\n*** Move to: new.ts");
    let body = format!(
        "import './old';\nimport {{greet}} from './api';\n{}",
        "greet(String(0));\n".repeat(16)
    );
    let out = preview(&ws, &joint_caller(&first, &body), 12000).await;
    assert!(
        !out.is_error
            && out
                .text
                .starts_with("- P2 check moved import: old.ts at z.ts:1")
            && out.text.contains("check signature: greet at z.ts:3:1")
            && !out.text.contains("check signature: greet at z.ts:18:1")
            && out.text.contains("More cross-patch hints omitted"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn joint_risk_handles_bom_imports_and_removed_constructors() {
    let ws = TempDirGuard::new("joint-ctor");
    ws.write(
        "api.ts",
        "export function greet() {}\nexport class Foo {}\n// end\n",
    );
    let namespace = joint_caller(
        SIGNATURE,
        "\u{feff}import * as api from './api';\napi.greet();",
    );
    let out = preview(&ws, &namespace, 12000).await;
    assert!(
        !out.is_error && out.text.contains("arity mismatch: greet at z.ts:2:1"),
        "{}",
        out.text
    );

    let removed = "*** Update File: api.ts\n@@\n-export class Foo {}";
    for (patch, path) in [
        (
            joint_caller(removed, "import {Foo as Bar} from './api';\nnew Bar();"),
            "z.ts",
        ),
        (
            format!(
                "{}\n{}",
                block(removed),
                block("*** Update File: api.ts\n@@\n-// end\n+new Foo();")
            ),
            "api.ts",
        ),
    ] {
        let out = preview(&ws, &patch, 12000).await;
        assert!(
            !out.is_error
                && out
                    .text
                    .contains(&format!("P1 -> P2 removed symbol: Foo at {path}:2:1")),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_preview_links_removed_reexports_to_edited_named_imports() {
    let ws = TempDirGuard::new("joint-reexport");
    ws.write(
        "badge.ts",
        "export function badge(code: string) { return code; }\n",
    );
    ws.write("labels.ts", "export {badge as title} from './badge';\n");
    ws.write(
        "legacy.ts",
        "export function title(code: string) { return code; }\n",
    );
    let def = "*** Update File: labels.ts\n@@\n-export {badge as title} from './badge';\n+export {badge as heading} from './badge';";
    for (body, expected) in [
        (
            "import {title as label} from './labels';\nlabel('X');",
            Some(1),
        ),
        (
            "import {\n  title /* old */ as label\n} from'./labels.js';",
            Some(2),
        ),
        (
            "import {heading as title} from './labels';\ntitle('X');",
            None,
        ),
        (
            "import {title as label} from './legacy';\nlabel('X');",
            None,
        ),
        ("export {title as subtitle} from './labels';", Some(1)),
        ("import type {title} from './labels';", None),
        ("import {type title} from './labels';", None),
        ("import title from './labels';", None),
        ("// import {title} from './labels';", None),
    ] {
        let out = preview(&ws, &joint_caller(def, body), 12000).await;
        assert!(!out.is_error, "{}", out.text);
        if let Some(line) = expected {
            assert!(
                out.text.contains(&format!(
                    "P1 -> P2 removed re-export: z.ts:{line} still requests title from labels.ts"
                )),
                "{}",
                out.text
            );
        } else {
            assert!(!out.text.contains("removed re-export"), "{}", out.text);
        }
    }
}

#[tokio::test]
async fn joint_preview_does_not_claim_a_surviving_reexport_was_removed() {
    let ws = TempDirGuard::new("joint-reexport-preserved");
    ws.write("badge.ts", "export function badge() {}\n");
    ws.write("labels.ts", "export {badge as title} from './badge';\n");
    for replacement in [
        "export {badge as title, badge as heading} from './badge';",
        "export function title() {}",
        "export * from './other';",
    ] {
        let def = format!(
            "*** Update File: labels.ts\n@@\n-export {{badge as title}} from './badge';\n+{replacement}"
        );
        let out = preview(
            &ws,
            &joint_caller(&def, "import {title} from './labels';\ntitle();"),
            12000,
        )
        .await;
        assert!(
            !out.is_error && !out.text.contains("removed re-export"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn joint_reexport_uses_the_block_that_removed_the_name() {
    let ws = TempDirGuard::new("joint-reexport-owner");
    ws.write("badge.ts", "export function badge() {}\n");
    ws.write(
        "labels.ts",
        "// banner\nexport {badge as title} from './badge';\n",
    );
    ws.write("keep.ts", "import {title} from './labels';\n// end\n");
    let a = block(
        "*** Add File: use.ts\n+import {title as label} from './labels';\n*** Update File: keep.ts\n@@\n-// end\n+// changed",
    );
    let b = block("*** Update File: labels.ts\n@@\n-// banner\n+// header\n+// extra");
    let c = block(
        "*** Update File: labels.ts\n@@\n-export {badge as title} from './badge';\n+export {badge as heading} from './badge';",
    );
    let patch = format!("{a}\n{b}\n{c}");
    let out = preview(&ws, &patch, 12000).await;
    assert!(
        !out.is_error
            && out.text.contains(
                "P3 -> P1 removed re-export: use.ts:1 still requests title from labels.ts"
            )
            && out.text.matches("removed re-export").count() == 1,
        "{}",
        out.text
    );
    let off = run_analyze(
        json!({"action":"patch_impact","patch":patch,"with_callers":false}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        !off.is_error && !off.text.contains("removed re-export"),
        "{}",
        off.text
    );
}

#[tokio::test]
async fn joint_preview_checks_aliases_beyond_the_outline_display_limit() {
    let ws = TempDirGuard::new("joint-reexport-long");
    ws.write("badge.ts", "export function badge() {}\n");
    let head = (0..7)
        .map(|i| format!("badge as publicName{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let before = format!("export {{{head}, badge as title}} from './badge';");
    ws.write("labels.ts", &format!("{before}\n"));
    let after = before.replace("as title", "as heading");
    let def = format!("*** Update File: labels.ts\n@@\n-{before}\n+{after}");
    let out = preview(
        &ws,
        &joint_caller(&def, "import {title as label} from './labels';"),
        12000,
    )
    .await;
    assert!(
        !out.is_error
            && out
                .text
                .contains("P1 -> P2 removed re-export: z.ts:1 still requests title from labels.ts"),
        "{}",
        out.text
    );
}
