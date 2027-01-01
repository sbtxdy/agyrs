use super::*;
use agyrs_outline::TreeSitterAstAnalyzer;
use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "caller_order_tests.rs"]
mod caller_order_tests;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-inspect-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).expect("create inspection test directory");
        fs::create_dir(dir.join("src")).expect("mkdir");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "pub fn parse_id(input: u32) -> u32 {\r\n    input + 1\r\n}\r\n",
        )
        .unwrap();
        fs::write(dir.join("src/use_id.rs"), "fn wrapper() {\n    let code = parse_id(1); // ignore()\n    parse_id(2);\n    let _callback = parse_id;\n}\nfn next() {\n    outer(parse_id(3));\n}\n").unwrap();
        Self(dir)
    }

    fn ctx(&self) -> Context {
        Context {
            index: None,
            cwd: self.0.clone(),
            roots: vec![self.0.clone()],
            config: ToolRuntimeConfig::default(),
            analyzer: Arc::new(TreeSitterAstAnalyzer),
            limit: DEFAULT_RESULTS,
            chars: 9800,
            deadline: Instant::now() + Duration::from_secs(10),
            cancel: None,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Context {
    fn report(
        &self,
        target: Target,
        result: Option<Result<agyrs_lsp::LspInspection, LspError>>,
    ) -> Result<String, String> {
        self.render_report(target, result)
            .map(|report| report.output.text)
    }
}

async fn disabled(ctx: Context, args: Value) -> Result<String, String> {
    let manager = LspManager::with_overrides(1, Duration::from_secs(60), true, HashMap::new());
    ctx.run(serde_json::from_value(args).unwrap(), &manager)
        .await
        .map(|report| report.output.text)
}

#[test]
fn inspect_reports_missing_grammars_without_masking_other_roots() {
    let first = Fixture::new();
    let second = Fixture::new();
    fs::write(
        first.0.join("service.php"),
        "<?php function php_only() {}\n",
    )
    .unwrap();
    fs::write(second.0.join("other.rs"), "pub fn other_only() {}\n").unwrap();
    let mut ctx = first.ctx();
    ctx.roots.push(second.0.clone());
    let (path, _, missing) = ctx.unique_definition("other_only", None).unwrap();
    assert_eq!(path, canonicalize_best_effort(&second.0.join("other.rs")));
    assert!(missing.is_empty());
    let php = ctx.unique_definition("php_only", None);
    assert_eq!(
        php.unwrap().0,
        canonicalize_best_effort(&first.0.join("service.php"))
    );
}

#[tokio::test]
async fn inspect_mixed_language_root_reports_missing_grammars_alongside_definition() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("Service.cs"),
        "class Service { int parse_id(int input) { return input; } }\n",
    )
    .unwrap();
    let output = run_inspect_tool(
        json!({"symbol":"parse_id", "mode":"static"}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    assert!(output.is_error, "{}", output.text);
    assert!(output.text.contains("Ambiguous symbol"), "{}", output.text);
}

#[tokio::test]
async fn symbol_and_call_site_share_static_body_grouped_callers_and_tier_one() {
    let fixture = Fixture::new();
    let args = [
        json!({"symbol":"parse_id"}),
        json!({"path":"src/use_id.rs", "line":2}),
    ];
    for request in args {
        let out = disabled(fixture.ctx(), request).await.unwrap();
        assert!(out.starts_with("[static] parse_id"), "{out}");
        assert!(out.contains("input + 1"), "{out}");
        assert!(out.contains("src/use_id.rs:1 wrapper (L2,3)"), "{out}");
        assert!(out.contains("src/use_id.rs:6 next (L7)"), "{out}");
        assert!(out.contains("cargo test -p probe"), "{out}");
        assert!(out.contains("Hover: unavailable"));
        assert!(out.contains("Implementations: unavailable"));
        assert!(!out.contains("[semantic]"));
        let revision = content_rev("pub fn parse_id(input: u32) -> u32 {\n    input + 1\n}\n");
        assert!(out.contains(&format!("[rev:{revision}]")));
    }
}

#[tokio::test]
async fn inspect_caller_limit_survives_spill_and_budget_fallback() {
    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let fixture = Fixture::new();
    let root = canonicalize_best_effort(&fixture.0);
    let query = |max_chars, spill_enabled| {
        run_inspect_tool(
            json!({"path":"src/lib.rs", "symbol":"parse_id", "mode":"static",
                "max_results":1, "max_chars":max_chars}),
            &root,
            ToolRuntimeConfig {
                spill_enabled,
                ..ToolRuntimeConfig::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
        )
    };
    let report = query(4096, false).await;
    assert!(!report.is_error, "{}", report.text);
    assert!(report.text.contains("[partial] Caller scan"));
    assert!(!report.text.contains("[partial] Test scan"));
    let page = query(64, true).await;
    for output in [&report, &page] {
        let data = output.structured_content.as_ref().unwrap();
        assert_eq!(data["complete"], false);
        assert_eq!(data["scan_complete"], true);
        assert_eq!(data["results_omitted"], true);
        assert_eq!(data["reasons"], json!(["max_results"]));
    }
    let expected = format!("[partial] {}", report.text);
    assert_inspect_replay(&root, &page, &expected).await;

    let clipped = query(64, false).await;
    let data = clipped.structured_content.unwrap();
    assert_eq!(data["complete"], false);
    assert_eq!(data["scan_complete"], true);
    assert_eq!(data["results_omitted"], true);
    assert_eq!(data["reasons"], json!(["max_results", "output_budget"]));
    assert!(data["cursor"].is_null() && data["remaining"].is_null());
}

#[tokio::test]
async fn inspect_site_cap_can_truncate_the_scan_with_only_one_caller_group() {
    let fixture = Fixture::new();
    let calls = "    parse_id(1);\n".repeat(11);
    fs::write(
        fixture.0.join("src/use_id.rs"),
        format!("fn wrapper() {{\n{calls}}}\n"),
    )
    .unwrap();
    let output = run_inspect_tool(
        json!({"path":"src/lib.rs", "symbol":"parse_id", "mode":"static", "max_results":1}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    assert!(
        output.text.contains("[partial] Caller scan"),
        "{}",
        output.text
    );
    let data = output.structured_content.unwrap();
    assert_eq!(data["complete"], false);
    assert_eq!(data["scan_complete"], false);
    assert_eq!(data["results_omitted"], false);
    assert_eq!(data["reasons"], json!(["caller_scan_incomplete"]));
}

#[tokio::test]
async fn inspect_test_limit_alone_marks_the_report_incomplete() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("api.js"), "export function ping() {}\n").unwrap();
    for file in ["one.test.js", "two.test.js"] {
        fs::write(fixture.0.join(file), "import './api.js';\n").unwrap();
    }
    let output = run_inspect_tool(
        json!({"path":"api.js", "symbol":"ping", "mode":"static", "max_results":1}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    assert!(
        output.text.contains("[partial] Test scan"),
        "{}",
        output.text
    );
    assert!(!output.text.contains("[partial] Caller scan"));
    let data = output.structured_content.unwrap();
    assert_eq!(data["complete"], false);
    assert_eq!(data["scan_complete"], true);
    assert_eq!(data["results_omitted"], true);
    assert_eq!(data["reasons"], json!(["max_results"]));
}

#[tokio::test]
async fn inspect_small_budgets_record_final_rows_and_resume_spilled_reports() {
    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let fixture = Fixture::new();
    let root = canonicalize_best_effort(&fixture.0);
    let mut source = String::from("pub fn parse_id(input: u32) -> u32 {\r\n");
    for index in 0..80 {
        source.push_str(&format!("    let _row_{index} = \"🦀\";\r\n"));
    }
    source.push_str("    input\r\n}\r\n");
    fs::write(root.join("src/lib.rs"), &source).unwrap();
    let args = json!({"path":"src/lib.rs", "symbol":"parse_id", "mode":"static"});
    let full = run_inspect_tool(
        args.clone(),
        &root,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    assert!(!full.is_error, "{}", full.text);
    assert!(full.text.contains("_row_79") && full.text.contains("Tier-1 tests"));
    let expected = format!("[partial] {}", full.text);

    for spill_enabled in [false, true] {
        for max_chars in [64, 192, 319, 640] {
            let session = format!("inspect-budget-{max_chars}-{spill_enabled}");
            let cfg = ToolRuntimeConfig {
                spill_enabled,
                ..ToolRuntimeConfig::with_inline_max_bytes(1024)
            };
            let mut request = args.clone();
            request["max_chars"] = json!(max_chars);
            let output = run_inspect_tool_scoped(
                request,
                &root,
                cfg,
                Arc::new(TreeSitterAstAnalyzer),
                None,
                &[],
                &session,
            )
            .await;
            assert!(!output.is_error, "{}", output.text);
            assert!(output.text.chars().count() <= max_chars);
            let data = output.structured_content.as_ref().unwrap();
            assert_eq!(data["complete"], false);
            assert_eq!(data["scan_complete"], true);
            let readings = agyrs_outline::coverage::recent(&session, &root);
            let covered: Vec<_> = readings
                .iter()
                .flat_map(|reading| &reading.delivery.ranges)
                .flat_map(|&(first, last)| first..=last)
                .collect();
            // Each source row is unique, so compare against the actual returned rows.
            let visible: Vec<_> = source
                .lines()
                .enumerate()
                .filter(|&(_, line)| output.text.lines().any(|row| row == line))
                .map(|(index, _)| index + 1)
                .collect();
            assert_eq!(covered, visible, "{session}: {}", output.text);
            if max_chars == 64 {
                assert!(readings.is_empty());
            } else if !spill_enabled && max_chars == 319 {
                assert!(!covered.is_empty() && covered.len() < source.lines().count());
            }
            if spill_enabled {
                assert_eq!(data["results_omitted"], false);
                assert_eq!(data["reasons"], json!([]));
                let available = cfg.inline_max_bytes - agyrs_core::continuation::overhead(data);
                assert!(!agyrs_core::spill::exceeds_wire_budget(
                    &output.text,
                    available
                ));
                assert_inspect_replay(&root, &output, &expected).await;
            } else {
                assert!(data["cursor"].is_null());
                assert_eq!(data["results_omitted"], true);
            }
        }
    }
}

async fn assert_inspect_replay(root: &Path, output: &ToolOutput, expected: &str) {
    let metadata = output.structured_content.as_ref().unwrap();
    let cursor = &metadata["cursor"];
    assert_eq!(cursor["tool"], "read_slices", "{metadata}");
    let args = &cursor["arguments"];
    let slice = &args["slices"][0];
    let mut reconstructed: Vec<_> = output
        .text
        .lines()
        .zip(expected.lines())
        .take_while(|(sent, line)| sent == line)
        .map(|(sent, _)| sent)
        .collect();
    assert_eq!(slice["start_line"], reconstructed.len() + 1);
    assert_eq!(slice["end_line"], expected.lines().count());
    assert_eq!(slice["expected_rev"], content_rev(expected));
    assert_eq!(
        metadata["remaining"],
        expected.lines().count() - reconstructed.len()
    );
    let tail =
        agyrs_outline::run_read_slices(args.clone(), root, ToolRuntimeConfig::default()).await;
    assert!(!tail.is_error, "{}", tail.text);
    assert_eq!(tail.structured_content.as_ref().unwrap()["complete"], true);
    for row in tail.text.lines().skip(1) {
        let (line, content) = row.split_once(':').unwrap();
        assert_eq!(line.parse::<usize>().unwrap(), reconstructed.len() + 1);
        reconstructed.push(content);
    }
    assert_eq!(reconstructed.join("\n"), expected);
}

#[tokio::test]
async fn inspect_records_only_delivered_definition_lines_in_its_session() {
    let fixture = Fixture::new();
    let session = "inspect-coverage-session";
    let output = run_inspect_tool_scoped(
        json!({"path":"src/lib.rs","symbol":"parse_id","mode":"static"}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
        session,
    )
    .await;
    assert!(!output.is_error, "{}", output.text);
    assert!(output.text.contains("input + 1"), "{}", output.text);

    let root = agyrs_core::paths::canonicalize_best_effort(&fixture.0);
    let readings = agyrs_outline::coverage::recent(session, &root);
    assert_eq!(readings.len(), 1);
    assert_eq!(readings[0].path, "src/lib.rs");
    assert_eq!(readings[0].delivery.ranges, [(1, 3)]);
    assert!(
        readings[0]
            .delivery
            .origins
            .contains(&agyrs_outline::coverage::Origin::Inspect)
    );
    assert!(agyrs_outline::coverage::recent("other-inspect-session", &root).is_empty());
}

#[tokio::test]
async fn static_call_site_uses_compatible_definitions_and_callers() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("entry.mjs"),
        "#!/usr/bin/env node\nparse_id(1);\n",
    )
    .unwrap();
    let site = json!({"path":"entry.mjs", "line":2});
    let missing = disabled(fixture.ctx(), site.clone()).await.unwrap();
    assert!(
        missing.contains("Definition of 'parse_id' not found"),
        "{missing}"
    );
    assert!(!missing.contains("src/lib.rs"), "{missing}");

    fs::write(
        fixture.0.join("api.ts"),
        "export function parse_id(value: number) { return value; }\n",
    )
    .unwrap();
    let out = disabled(fixture.ctx(), site).await.unwrap();
    assert!(out.contains("[static] Definition api.ts:1-1"), "{out}");
    assert!(out.contains("entry.mjs:2"), "{out}");
    assert!(!out.contains("src/use_id.rs"), "{out}");
    let ambiguous = disabled(fixture.ctx(), json!({"symbol":"parse_id","mode":"static"}))
        .await
        .unwrap_err();
    assert!(ambiguous.contains("Ambiguous symbol"), "{ambiguous}");
}

#[tokio::test]
async fn static_definition_scan_only_reports_oversized_compatible_sources() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("entry.mjs"), "parse_id(1);\n").unwrap();
    fs::write(fixture.0.join("api.ts"), "export function parse_id() {}\n").unwrap();
    let oversized = " ".repeat(1024 * 1024 + 1);
    fs::write(fixture.0.join("large.rs"), &oversized).unwrap();
    let site = json!({"path":"entry.mjs", "line":1, "mode":"static"});
    let out = disabled(fixture.ctx(), site.clone()).await.unwrap();
    assert!(out.contains("[static] Definition api.ts:1-1"), "{out}");
    assert!(out.contains("entry.mjs:1"), "{out}");
    assert!(!out.contains("[partial] Caller scan"), "{out}");

    fs::write(fixture.0.join("large.ts"), &oversized).unwrap();
    let partial = disabled(fixture.ctx(), site).await.unwrap();
    assert!(
        partial.contains("[partial] Definition scan incomplete"),
        "{partial}"
    );
}

#[test]
fn shebang_is_not_an_inspect_target_and_keeps_following_positions() {
    let file = Path::new("entry.mjs");
    let source = "#!/usr/bin/env node\r\n  run();\r\n";
    let locate = |line, column, name| {
        inspect_position(file, source, line, column, name, &TreeSitterAstAnalyzer)
    };
    assert!(locate(Some(1), None, None).is_err());
    assert!(locate(Some(1), Some(15), None).is_err());
    assert!(locate(None, None, Some("node")).is_err());
    assert_eq!(
        locate(Some(2), None, None).unwrap(),
        ((1, 2), "run".to_owned())
    );
    let attribute = "#![allow(dead_code)]";
    let rust = crate::lsp_pos::masked_source(Path::new("lib.rs"), attribute);
    assert_eq!(rust[0], attribute);
}

#[tokio::test]
async fn go_receiver_method_resolves_locally_and_at_a_cross_file_site() {
    use agyrs_lsp::{InspectionSite, LspInspection};

    let fixture = Fixture::new();
    let server = fixture.0.join("server.go");
    fs::write(
        &server,
        "package demo\ntype Server struct{}\nfunc (s *Server) Start() {}\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("client.go"),
        "package demo\ntype Client struct{}\nfunc (c *Client) Start() {}\nfunc run(s *Server) {\n s.Start()\n}\n",
    )
    .unwrap();
    let out = disabled(fixture.ctx(), json!({"path":"server.go", "line":3}))
        .await
        .unwrap();
    assert!(out.contains("[static] Definition server.go:3-3"), "{out}");

    let context = fixture.ctx();
    let target = context
        .resolve(serde_json::from_value(json!({"path":"client.go", "line":5})).unwrap())
        .unwrap();
    let out = context
        .report(
            target,
            Some(Ok(LspInspection {
                server: "mock".into(),
                type_hints: Ok(None),
                definitions: Ok(Some(vec![InspectionSite::from_utf16(server, 2, 17)])),
                hover: Ok(None),
                implementations: Ok(None),
                references: Ok(None),
            })),
        )
        .unwrap();
    assert!(out.contains("[semantic] Definition server.go:3-3"), "{out}");
}

#[tokio::test]
async fn turbofish_call_site_and_definition_share_callers() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("src/generic.rs"),
        "pub fn parse<T>() {}\nfn wrapper() {\n    parse::<Vec<u32>>();\n}\n",
    )
    .unwrap();
    for request in [
        json!({"path":"src/generic.rs", "symbol":"parse"}),
        json!({"path":"src/generic.rs", "line":3}),
    ] {
        let out = disabled(fixture.ctx(), request).await.unwrap();
        assert!(
            out.contains("[static] Definition src/generic.rs:1-1"),
            "{out}"
        );
        assert!(out.contains("src/generic.rs:2 wrapper (L3)"), "{out}");
    }
}

#[test]
fn generic_calls_preserve_byte_columns_and_skip_declarations() {
    use crate::lsp_pos::call_tokens;

    for source in ["π.parse<T>()", "π.parse?.<Map<A, B>>()", "π.parse::<T>()"] {
        assert_eq!(call_tokens(source).collect::<Vec<_>>(), [(3, "parse")]);
    }
    for source in [
        "fn parse<T>()",
        "function parse<T>()",
        "a < b > (c)",
        "x > (y)",
    ] {
        assert_eq!(call_tokens(source).next(), None, "{source}");
    }
}

#[tokio::test]
async fn ambiguous_call_site_and_workspace_require_disambiguation() {
    let fixture = Fixture::new();
    let sibling = Fixture::new();
    let nested = json!({"path":"src/use_id.rs", "line":7});
    assert!(
        disabled(fixture.ctx(), nested)
            .await
            .unwrap_err()
            .contains("ambiguous call")
    );
    let mut context = fixture.ctx();
    context.roots.push(sibling.0.clone());
    let err = disabled(context.clone(), json!({"symbol":"parse_id"}))
        .await
        .unwrap_err();
    assert!(err.contains("Ambiguous symbol"), "{err}");
    let explicit = json!({"path":sibling.0.join("src/lib.rs"), "symbol":"parse_id"});
    assert!(
        disabled(fixture.ctx(), explicit.clone())
            .await
            .unwrap_err()
            .contains("outside workspace")
    );
    assert!(
        disabled(context, explicit)
            .await
            .unwrap()
            .contains("input + 1")
    );
}

#[tokio::test]
async fn powershell_command_site_resolves_hyphenated_function() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("sync.ps1"),
        "function Read-Current {\n  param($Value)\n  return $Value\n}\n$probe = Read-Current 12\n",
    )
    .unwrap();
    let result = disabled(
        fixture.ctx(),
        json!({"path":"sync.ps1","line":5,"mode":"static"}),
    )
    .await
    .unwrap();
    assert!(result.contains("Definition sync.ps1:1-4"), "{result}");
}

#[tokio::test]
async fn powershell_lookup_preserves_scope_and_matches_case_insensitively() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("api.psm1"),
        "function global:Read-Data {\n  return 12\n}\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("sync.ps1"),
        "Import-Module ./api.psm1\nfunction Invoke-Check {\n  & READ-data\n}\n",
    )
    .unwrap();
    for args in [
        json!({"path":"sync.ps1","line":3,"mode":"static"}),
        json!({"path":"sync.ps1","symbol":"Read-Data","mode":"static"}),
        json!({"path":"api.psm1","symbol":"read-Data","mode":"static"}),
        json!({"symbol":"GLOBAL:read-data","mode":"static"}),
    ] {
        let result = disabled(fixture.ctx(), args).await.unwrap();
        assert!(result.contains("Definition api.psm1:1-3"), "{result}");
        assert!(result.contains("Invoke-Check"), "{result}");
    }
    fs::write(
        fixture.0.join("other.psm1"),
        "function Read-Data { return 0 }\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("run.ps1"),
        "Import-Module .\\api.psm1\n& read-data\n",
    )
    .unwrap();
    let result = disabled(
        fixture.ctx(),
        json!({"path":"run.ps1","symbol":"Read-Data","mode":"static"}),
    )
    .await
    .unwrap();
    assert!(result.contains("Definition api.psm1:1-3"), "{result}");
    let result = disabled(
        fixture.ctx(),
        json!({"path":"sync.ps1","line":3,"mode":"static"}),
    )
    .await
    .unwrap();
    assert!(result.contains("Definition api.psm1:1-3"), "{result}");
}

#[tokio::test]
async fn explicit_modes_and_timeout_budget_are_enforced() {
    let fixture = Fixture::new();
    let args = |mode| json!({"path":"src/lib.rs","symbol":"parse_id","mode":mode});
    let static_result = disabled(fixture.ctx(), args("static")).await.unwrap();
    assert!(static_result.contains("input + 1"));
    assert!(!static_result.contains("fallback"), "{static_result}");
    let cold_manager = LspManager::new_ephemeral();
    let warm = fixture
        .ctx()
        .run(serde_json::from_value(args("warm")).unwrap(), &cold_manager)
        .await
        .unwrap()
        .output
        .text;
    assert!(warm.contains("no ready LSP"), "{warm}");
    assert!(cold_manager.status_snapshot(&[]).servers.is_empty());
    let required = disabled(fixture.ctx(), args("required")).await.unwrap_err();
    assert!(required.contains("required") && required.contains("disabled"));
    for invalid in [
        json!({"symbol":"parse_id","mode":"other"}),
        json!({"symbol":"parse_id","timeout_ms":0}),
        json!({"mode":"warm","warmup":true,"path":"src/lib.rs"}),
    ] {
        let out = run_inspect_tool(
            invalid,
            &fixture.0,
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
            None,
            &[],
        )
        .await;
        assert!(out.is_error, "{}", out.text);
    }
}

#[tokio::test]
async fn cancellation_and_explicit_warmup_respect_disable() {
    let fixture = Fixture::new();
    let err = disabled(fixture.ctx(), json!({"path":"src/lib.rs","warmup":true}))
        .await
        .unwrap_err();
    assert!(err.contains("disabled"), "{err}");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let out = run_inspect_tool(
        json!({"symbol":"parse_id"}),
        &fixture.0,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
        Some(cancellation),
        &[],
    )
    .await;
    assert!(out.is_error && out.text.contains("Cancelled"));
}

#[tokio::test]
async fn constrained_inspection_preserves_all_sections_and_partial_notice() {
    let fixture = Fixture::new();
    let body = "    let _ = \"🦀\";\n".repeat(500);
    fs::write(
        fixture.0.join("src/lib.rs"),
        format!("pub fn parse_id() {{\n{body}}}\n"),
    )
    .unwrap();
    let mut context = fixture.ctx();
    context.config.inline_max_bytes = 800;
    context.chars = 700;
    let out = disabled(context, json!({"path":"src/lib.rs","symbol":"parse_id"}))
        .await
        .unwrap();
    assert!(out.len() <= 800 && out.chars().count() <= 700);
    for section in [
        "[partial]",
        "Definition",
        "Hover",
        "Implementations",
        "Callers",
        "Tier-1 tests",
    ] {
        assert!(out.contains(section), "{out}");
    }
}

#[test]
fn partial_lsp_retains_hover_but_never_labels_static_fallback_as_semantic() {
    use agyrs_lsp::{LspError, LspInspection};
    let fixture = Fixture::new();
    let ctx = fixture.ctx();
    let target = ctx
        .resolve(serde_json::from_value(json!({"path":"src/use_id.rs","line":2})).unwrap())
        .unwrap();
    let result = LspInspection {
        server: "mock".into(),
        type_hints: Ok(None),
        definitions: Ok(None),
        hover: Ok(Some("fn parse_id(input: u32) -> u32".into())),
        implementations: Err(LspError::Rpc {
            code: -32601,
            message: "not supported".into(),
        }),
        references: Ok(None),
    };
    let out = ctx.report(target, Some(Ok(result))).unwrap();
    assert!(out.contains("[static] Definition"), "{out}");
    assert!(out.contains("[semantic] Hover: fn parse_id"));
    assert!(out.contains("[partial] Implementations: unavailable"));
    assert!(out.contains("[static] Callers"));
}

#[test]
fn inspect_semantic_limits_are_included_in_coverage() {
    use agyrs_lsp::{InspectionSite, LspInspection, TypeHint};
    let fixture = Fixture::new();
    let mut ctx = fixture.ctx();
    ctx.limit = 1;
    for hints in [false, true] {
        let target = ctx
            .resolve(
                serde_json::from_value(json!({
                    "path":"src/lib.rs","symbol":"parse_id","type_hints":hints,
                }))
                .unwrap(),
            )
            .unwrap();
        let mut info = LspInspection {
            server: "mock".into(),
            type_hints: Ok(None),
            definitions: Ok(None),
            hover: Ok(None),
            implementations: Ok(Some(vec![])),
            references: Ok(Some(vec![])),
        };
        if hints {
            info.type_hints = Ok(Some(
                (1..=2)
                    .map(|line| TypeHint {
                        line,
                        character: 0,
                        label: "u32".into(),
                    })
                    .collect(),
            ));
        } else {
            info.implementations = Ok(Some(
                (0..2)
                    .map(|line| InspectionSite::from_utf16(target.path.clone(), line, 0))
                    .collect(),
            ));
        }
        let out = ctx.render_report(target, Some(Ok(info))).unwrap().output;
        assert!(
            out.text.contains(if hints {
                "[partial] Type hints limited"
            } else {
                "[partial] +1 more"
            }),
            "{}",
            out.text
        );
        let data = out.structured_content.unwrap();
        assert_eq!(data["complete"], false);
        assert_eq!(data["results_omitted"], true);
        assert_eq!(data["reasons"], json!(["max_results"]));
    }
}

#[test]
fn empty_lsp_lists_are_authoritative_and_stale_cross_file_bodies_are_not_shown() {
    use agyrs_lsp::{InspectionSite, LspInspection};
    let fixture = Fixture::new();
    let ctx = fixture.ctx();
    let file = fixture.0.join("src/lib.rs");
    let inspect = |column| {
        let target = ctx
            .resolve(serde_json::from_value(json!({"path":"src/use_id.rs","line":2})).unwrap())
            .unwrap();
        let site = InspectionSite::from_utf16(file.clone(), 0, column);
        ctx.report(
            target,
            Some(Ok(LspInspection {
                server: "mock".into(),
                type_hints: Ok(None),
                definitions: Ok(Some(vec![site])),
                hover: Ok(None),
                implementations: Ok(Some(Vec::new())),
                references: Ok(Some(Vec::new())),
            })),
        )
        .unwrap()
    };
    let out = inspect(7);
    assert!(out.contains("[semantic] Definition"), "{out}");
    assert!(out.contains("[semantic] Implementations: 0"), "{out}");
    assert!(out.contains("Callers (direct calls): 0"), "{out}");
    assert!(!out.contains("wrapper"), "{out}");
    assert!(inspect(2).contains("[partial] Cannot verify definition"));
    fs::write(&file, "pub fn unrelated() { confidential(); }\n").unwrap();
    let stale = inspect(7);
    assert!(
        stale.contains("[partial] Cannot verify definition"),
        "{stale}"
    );
    assert!(!stale.contains("confidential"));
    assert!(!stale.contains("[semantic] Definition"));
}

#[test]
fn call_sites_reject_ambiguous_comments_and_half_utf16_units() {
    let file = Path::new("test.ts");
    let source = "// bogus()\nconst x = '🦀'; foo(); foo();";
    let locate = |line, column, name| {
        inspect_position(
            file,
            source,
            Some(line),
            column,
            name,
            &TreeSitterAstAnalyzer,
        )
    };
    assert!(locate(1, None, None).is_err());
    assert!(locate(1, Some(3), None).is_err());
    assert!(locate(2, Some(12), None).unwrap_err().contains("UTF-16"));
    assert!(
        locate(2, None, Some("foo"))
            .unwrap_err()
            .contains("ambiguous")
    );
    assert_eq!(locate(2, Some(16), None).unwrap().1, "foo");
}
