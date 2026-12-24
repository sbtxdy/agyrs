use crate::run_analyze;
use crate::tests::TempDirGuard;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Value, json};
use std::sync::Arc;

async fn request(ws: &TempDirGuard, args: Value, warm: bool) -> ToolOutput {
    let config =
        ToolRuntimeConfig::default().with_workspace_engine(warm.then(WorkspaceEngine::global));
    let output = run_analyze(args, ws.path(), config, Arc::new(TreeSitterAstAnalyzer)).await;
    assert!(!output.is_error, "{}", output.text);
    output
}

async fn query(ws: &TempDirGuard, raw: &str) -> String {
    request(ws, json!({"action":"task_context", "query":raw}), false)
        .await
        .text
}

fn first_implementation(text: &str) -> &str {
    text.split_once("## Implementation\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
}

fn ranking_context<'a>(
    ws: &'a TempDirGuard,
    request: &'a tokio::sync::oneshot::Sender<()>,
) -> super::Context<'a> {
    use std::time::{Duration, Instant};

    super::Context {
        root: ws.path(),
        analyzer: &TreeSitterAstAnalyzer,
        engine: None,
        deadline: Instant::now() + Duration::from_secs(30),
        request,
        incomplete: false,
        missing_grammars: Default::default(),
        last_source: None,
        borrowed: Default::default(),
        verified: Default::default(),
        candidate_coverage: Default::default(),
        impact_coverage: Default::default(),
        budget: super::DualBudget::new(9800, 9800),
    }
}

#[tokio::test]
async fn task_context_prefers_supported_terms_to_a_filename_only_bonus() {
    let ws = TempDirGuard::new("declaration-evidence");
    ws.write(
        "powershell.rs",
        "fn parse() { parse_lang(FileLang::PowerShell); }\n",
    );
    ws.write(
        "syntax.rs",
        concat!(
            "/// PowerShell operators -cin and -cnotin\n",
            "fn normalize_powershell_ops() {\n",
            "    let ops = [\"-cin\", \"-cnotin\"];\n",
            "    let prev = i.checked_sub(1);\n",
            "}\n",
        ),
    );
    for (suffix, missing) in [("语法检查", "语法检查"), ("syntax check", "check")] {
        let text = query(&ws, &format!("PowerShell -cin -cnotin {suffix}")).await;
        assert!(
            first_implementation(&text).starts_with(&format!(
                "[weak match; missing: {missing}] syntax.rs:2  normalize_powershell_ops"
            )),
            "{text}"
        );
    }
}

#[tokio::test]
async fn task_context_keeps_supported_declarations_in_long_identifier_queries() {
    let ws = TempDirGuard::new("descriptive-query");
    ws.write(
        "src/lookup.rs",
        "fn find_record_fallback() { lookup_key(); }\nfn caller() {\n    find_record_fallback();\n    fast_index();\n}\n",
    );
    let text = query(
        &ws,
        "find record fallback lookup fast_index unusual behavior",
    )
    .await;
    let hit = first_implementation(&text);
    assert!(
        hit.contains("src/lookup.rs:1  find_record_fallback"),
        "{text}"
    );
    assert!(
        hit.contains("missing: behavior, fast, index, unusual"),
        "{text}"
    );
    assert!(!text.contains("caller ->"), "{text}");

    ws.write(
        "src/display.rs",
        "fn render_display() { render(data, entry); }\nfn caller() { render_display(); }\n",
    );
    ws.write(
        "src/other/display.rs",
        "fn render_display() { render(data); }\nfn unrelated() { entry(); }\n",
    );
    ws.write(
        "src/other/display.py",
        "def render_display():\n    return data\n\nentry = 1\n",
    );
    for file in ["a", "b", "c"] {
        ws.write(&format!("src/metadata/{file}.rs"), "// WidgetKit entry\n");
    }
    let text = query(&ws, "WidgetKit display data entry unusual behavior").await;
    assert!(text.contains("src/display.rs:1  render_display"), "{text}");
    assert!(!text.contains("src/other/display.rs:"), "{text}");
    assert!(!text.contains("src/other/display.py:"), "{text}");
    assert!(!text.contains("caller ->"), "{text}");
}

#[tokio::test]
async fn task_context_prefers_named_declarations_to_descriptive_comments() {
    let ws = TempDirGuard::new("file-stem-declaration");
    ws.write(
        "src/profile.rs",
        &format!(
            "/// Profile user label\nfn parse_profile() {{\n{}    read_user_label();\n}}\n",
            "\n".repeat(36)
        ),
    );
    let text = query(&ws, "PROFILE user label encoding mismatch").await;
    let hit = first_implementation(&text);
    assert!(hit.contains("missing: encoding, mismatch"), "{text}");
    assert!(hit.contains("src/profile.rs:2  parse_profile"), "{text}");
}

#[tokio::test]
async fn task_context_scans_exact_declarations_and_handles_change_verbs_consistently() {
    let ws = TempDirGuard::new("exact-body-and-change-verb");
    // #1a: exact declaration via parameter identifier scans its own body and beats comments.
    ws.write(
        "src/checker.rs",
        concat!(
            "/// PowerShell syntax false positives\n",
            "fn check_syntax_positives(lang: PowerShell) {\n",
            "    let syntax = false;\n",
            "    let positives = [\"-cin\", \"-cnotin\", \"operands\"];\n",
            "}\n",
        ),
    );
    let param_hit = query(
        &ws,
        "PowerShell syntax false positives -cin -cnotin operands",
    )
    .await;
    assert!(
        first_implementation(&param_hit)
            .starts_with("src/checker.rs:2  check_syntax_positives (L2)"),
        "{param_hit}"
    );

    // #1b: explicit path_match declaration scans its body and beats a non-path file.
    ws.write(
        "src/hunk_parse.rs",
        concat!(
            "fn normalize_edit_hunk() {\n",
            "    let _ = end_target;\n",
            "    let _ = insert;\n",
            "    let _ = replace_all;\n",
            "    let _ = range;\n",
            "    let _ = duplicate;\n",
            "}\n",
        ),
    );
    ws.write(
        "src/other.rs",
        concat!(
            "fn range_duplicate_helper() {\n",
            "    let _ = end_target;\n",
            "    let _ = insert;\n",
            "    let _ = replace_all;\n",
            "    let _ = range;\n",
            "    let _ = duplicate;\n",
            "}\n",
        ),
    );
    let path_hit = query(
        &ws,
        "hunk_parse.rs range duplicate end_target insert replace_all extra",
    )
    .await;
    assert!(
        first_implementation(&path_hit).contains("src/hunk_parse.rs:1  normalize_edit_hunk"),
        "{path_hit}"
    );

    // #2: single and multiple change verbs both allow descriptive long queries,
    // while multiple Chinese change verbs still block phrase fallback.
    ws.write(
        "src/event.rs",
        "fn handle_event() {\n    notify(root, watcher, event);\n}\n",
    );
    for raw in [
        "Fix watcher remove_dir notification root event missing",
        "Fix watcher remove_dir disable notification root event missing",
    ] {
        let text = query(&ws, raw).await;
        assert!(
            first_implementation(&text).contains("src/event.rs:1  handle_event"),
            "{raw}: {text}"
        );
    }
    ws.write("src/log.rs", "fn read_page() {}\n");
    let multi_zh = query(&ws, "删除禁用日志翻页漏结果").await;
    assert_eq!(
        first_implementation(&multi_zh),
        "(no matches)",
        "{multi_zh}"
    );
}

#[tokio::test]
async fn task_context_filters_stopwords_balances_stem_bonus_and_keeps_gap_consistent() {
    let ws = TempDirGuard::new("stopwords-stem-and-gap");
    // #3a: English prepositions (for/in) do not qualify format_index via prefix matching.
    ws.write(
        "src/decoy.rs",
        "fn format_index() {\n    let _ = WidgetKit;\n    for item in items { check_line(item); }\n}\n",
    );
    let decoy = query(&ws, "WidgetKit crash in parser for line check unusual").await;
    assert!(
        !first_implementation(&decoy).contains("src/decoy.rs:1 "),
        "{decoy}"
    );

    // #3b: CamelCase PowerShell matches snake_case powershell symmetrically, and
    // check_syntax matches via real terms (check/syntax/line/snippet) without needing "for".
    ws.write(
        "src/other.rs",
        "fn normalize_powershell_ops() {\n    let _ = PowerShell;\n    let ops = [\"-cin\", \"-cnotin\"];\n}\n",
    );
    let camel = query(
        &ws,
        "PowerShell syntax checker false positives -cin -cnotin operands",
    )
    .await;
    assert!(
        first_implementation(&camel).contains("src/other.rs:1  normalize_powershell_ops"),
        "{camel}"
    );

    let ws_syntax = TempDirGuard::new("syntax-no-for");
    ws_syntax.write(
        "src/syntax.rs",
        concat!(
            "pub(crate) fn check_syntax(path: &Path, source: &str) {\n",
            "    let full_line_index = build_line_index(clean);\n",
            "    let snip = line_snippet(clean, &full_line_index, 0);\n",
            "}\n",
        ),
    );
    let no_for = query(
        &ws_syntax,
        "PowerShell syntax checker false positives -cin -iin -cnotin -inotin operands line snippets",
    )
    .await;
    assert!(
        first_implementation(&no_for).contains("src/syntax.rs:1  check_syntax"),
        "{no_for}"
    );

    // #4: an identifier-bearing declaration beats an identifier-free stem match on a tie.
    let ws_tie = TempDirGuard::new("stem-vs-identifier");
    ws_tie.write(
        "src/batch.rs",
        "fn run_batch() {\n    let line = insert(range, extra);\n}\n",
    );
    ws_tie.write(
        "src/hunk_parse.rs",
        "fn normalize_range_insert() {\n    let _ = end_target;\n    let line = insert(range);\n}\n",
    );
    let tie = query(
        &ws_tie,
        "Fix range insert line end_target best_effort batch extra",
    )
    .await;
    assert!(
        first_implementation(&tie).contains("src/hunk_parse.rs:1  normalize_range_insert"),
        "{tie}"
    );

    // #5: declaration substring (checked_ops) cannot bypass whole-word check,
    // and gap=1 vs gap=2 transitions smoothly without dropping path_terms.
    let ws_gap = TempDirGuard::new("decl-substring-and-gap");
    ws_gap.write(
        "src/syntax.rs",
        "fn checked_ops() {\n    let ops = [\"-cin\", \"-cnotin\", \"PowerShell\"];\n}\n",
    );
    let sub = query(&ws_gap, "PowerShell -cin -cnotin syntax check").await;
    assert!(
        first_implementation(&sub).starts_with("[weak match; missing: check]"),
        "{sub}"
    );

    ws_gap.write(
        "src/net/foo.rs",
        concat!(
            "fn alpha_beta() {\n",
            "    let _ = WidgetKit;\n",
            "    let _ = alpha;\n",
            "    let _ = beta;\n",
            "    let _ = gamma;\n",
            "}\n",
        ),
    );
    let gap1 = query(&ws_gap, "WidgetKit net alpha beta gamma delta").await;
    let gap2 = query(&ws_gap, "WidgetKit net alpha beta gamma delta epsilon").await;
    assert!(
        first_implementation(&gap1).contains("[weak match; missing: delta] src/net/foo.rs:1"),
        "{gap1}"
    );
    assert!(
        first_implementation(&gap2)
            .contains("[weak match; missing: delta, epsilon] src/net/foo.rs:1"),
        "{gap2}"
    );
}

#[tokio::test]
async fn task_context_scope_handles_nested_fns_multiline_strings_comments_and_wrappers() {
    // #6a: nested helper fn does not truncate outer declaration body.
    let ws_nested = TempDirGuard::new("scope-nested-fn");
    ws_nested.write(
        "src/parser.rs",
        "fn parse_parser_entry() {\n    fn tiny_helper() {}\n    let _ = (alpha, beta, gamma);\n}\n",
    );
    let nested = query(&ws_nested, "WidgetKit parser alpha beta gamma delta").await;
    assert!(
        first_implementation(&nested).contains("src/parser.rs:1  parse_parser_entry"),
        "{nested}"
    );

    // #6b: Python column-0 multiline string does not prematurely dedent, and
    // a deep branch inside def does not bleed into module-level statements.
    let ws_py = TempDirGuard::new("scope-python");
    ws_py.write(
        "src/display.py",
        "def render_display():\n    doc = '''header\ncolumn zero text\n'''\n    return (data, entry)\n",
    );
    let py_str = query(&ws_py, "WidgetKit display data entry unusual behavior").await;
    assert!(
        first_implementation(&py_str).contains("src/display.py:1  render_display"),
        "{py_str}"
    );

    ws_py.write(
        "src/app.py",
        &format!(
            "def alpha_beta():\n{}    if alpha and beta:\n        pass\n\ngamma = 1\n",
            "    x = 1\n".repeat(10)
        ),
    );
    let py_branch = query(&ws_py, "alpha beta gamma").await;
    assert!(
        first_implementation(&py_branch).contains("[weak match; missing: gamma]"),
        "{py_branch}"
    );

    // #6c: trailing comments on closing brace / one-line fn do not bleed into next items.
    let ws_brace = TempDirGuard::new("scope-brace-comment");
    ws_brace.write(
        "src/display.rs",
        "fn render_display() {\n    let _ = data;\n} // end render_display\nconst ENTRY: usize = entry;\n",
    );
    let brace = query(&ws_brace, "WidgetKit display data entry unusual behavior").await;
    assert_eq!(first_implementation(&brace), "(no matches)", "{brace}");

    ws_brace.write(
        "src/display.rs",
        "fn render_display() { let _ = data; } // stub\nconst ENTRY: usize = entry;\n",
    );
    let one_line = query(&ws_brace, "WidgetKit display data entry unusual behavior").await;
    assert_eq!(
        first_implementation(&one_line),
        "(no matches)",
        "{one_line}"
    );

    // #6d: PEP 8 blank lines and descriptive lookahead distance still follow wrappers.
    let ws_wrap = TempDirGuard::new("scope-wrapper");
    ws_wrap.write(
        "src/app.py",
        "def target_entry():\n    return helper_impl()\n\n\ndef helper_impl():\n    return (alpha, beta, gamma)\n",
    );
    let wrap_py = query(&ws_wrap, "target_entry alpha beta gamma").await;
    assert!(
        first_implementation(&wrap_py).starts_with("src/app.py:1  target_entry (L1)"),
        "{wrap_py}"
    );

    ws_wrap.write(
        "src/far.rs",
        &format!(
            "fn target_far() {{\n    helper_far();\n}}\n{}fn helper_far() {{\n    let _ = (alpha, beta, gamma, delta);\n}}\n",
            "\n".repeat(36)
        ),
    );
    let wrap_far = query(&ws_wrap, "target_far alpha beta gamma delta").await;
    assert!(
        first_implementation(&wrap_far).starts_with("src/far.rs:1  target_far (L1)"),
        "{wrap_far}"
    );
}

#[tokio::test]
async fn task_context_scans_powershell_cnotin_callers_completely() {
    let ws = TempDirGuard::new("powershell-cnotin-complete");
    ws.write(
        "sync.ps1",
        concat!(
            "function Read-Candidate {\n",
            "    param([string[]]$Allowed)\n",
            "    if (($args -join ' ') -cnotin $Allowed) { return $false }\n",
            "    return $true\n",
            "}\n",
            "function Invoke-Sync {\n",
            "    $null = Read-Candidate @('a')\n",
            "}\n",
        ),
    );
    let text = query(&ws, "-cnotin").await;
    assert!(
        text.contains("[view_rev:") && !text.contains("[incomplete scan]"),
        "{text}"
    );
    assert!(
        text.contains("sync.ps1:3  Read-Candidate (L1)")
            && text.contains("Invoke-Sync -> Read-Candidate"),
        "{text}"
    );
}

#[test]
fn task_context_distinguishes_rank_four_from_missing_candidates() {
    use super::{Group, Query, WalkedFile, rank};

    let ws = TempDirGuard::new("implementation-cutoff");
    let files = [
        ("math.rs", "fn prev(i: usize) { let _ = i.checked_sub(1); }"),
        ("parser.rs", "fn parse() {}"),
        ("syntax.rs", "fn check_syntax() {}"),
        ("a.rs", "fn check() {}"),
        ("b.rs", "fn check() {}"),
        ("c.rs", "fn check() {}"),
    ]
    .map(|(name, source)| {
        ws.write(name, source);
        WalkedFile {
            abs_path: ws.path().join(name),
            rel_path: name.into(),
        }
    });
    let (request, _waiting) = tokio::sync::oneshot::channel();
    let mut context = ranking_context(&ws, &request);
    let query = Query::parse("check").unwrap();
    let (hits, clues) = rank::search(&mut context, &files, &query);
    let paths: Vec<_> = hits
        .iter()
        .filter(|hit| hit.group == Group::Code)
        .map(|hit| hit.path.as_str())
        .collect();
    assert!(!context.incomplete);
    assert_eq!(paths.get(3), Some(&"syntax.rs"), "{paths:?}");
    assert!(!paths.contains(&"parser.rs"), "{paths:?}");
    // Substring matches such as checked_sub may be filtered or ranked below check_syntax.
    assert!(!paths[..4].contains(&"math.rs"), "{paths:?}");

    let (sections, _) = context.ranked_sections(hits, clues);
    assert!(!context.incomplete);
    let (heading, rows) = &sections[0];
    assert_eq!(*heading, "Implementation");
    assert_eq!(rows.len(), 3);
    for path in ["a.rs:1", "b.rs:1", "c.rs:1"] {
        assert!(rows.iter().any(|row| row.starts_with(path)), "{rows:?}");
    }
}

#[test]
fn task_context_deadline_keeps_only_bounded_observed_lines_and_marks_partial() {
    use super::{DualBudget, Query, WalkedFile, rank, render};
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("deadline-after-ranking");
    let mut files = Vec::new();
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        ws.write(
            name,
            "// header\nfn settle_invoices() {}\nfn boot() { settle_invoices(); }\n",
        );
        files.push(WalkedFile {
            abs_path: ws.path().join(name),
            rel_path: name.into(),
        });
    }
    ws.write("Cargo.toml", "[package]\nname='billing'\n");
    let (request, _waiting) = tokio::sync::oneshot::channel();
    let mut context = ranking_context(&ws, &request);
    let query = Query::parse("settle_invoices").unwrap();
    let (hits, clues) = rank::search(&mut context, &files, &query);
    assert_eq!(hits.len(), 4);
    context.deadline = Instant::now();
    let (sections, _) = context.ranked_sections(hits, clues);
    assert!(context.incomplete && context.last_source.is_none());
    let report = render(
        sections,
        "demo",
        None,
        &context,
        DualBudget::new(4096, 4096),
    );
    assert!(!report.coverage.scan_complete());
    assert!(
        report
            .text
            .contains("## Local clues\na.rs:2  fn settle_invoices() {}"),
        "{}",
        report.text
    );
    assert_eq!(report.text.matches("[unverified: deadline]").count(), 3);
    for absent in ["view_rev:", "d.rs:", "boot ->", "(L2)", "cargo test"] {
        assert!(!report.text.contains(absent), "{}", report.text);
    }

    context.deadline = Instant::now() + Duration::from_secs(30);
    context.incomplete = false;
    ws.write("README.md", "赤道结算 settleInvoices\n");
    let paired = [
        files[0].clone(),
        WalkedFile {
            abs_path: ws.path().join("README.md"),
            rel_path: "README.md".into(),
        },
    ];
    let mixed = Query::parse("赤道结算 settle invoices").unwrap();
    let (hits, clues) = rank::search(&mut context, &paired, &mixed);
    assert!(
        hits.iter()
            .any(|hit| hit.render(None).contains("[co-occurrence:"))
    );
    context.deadline = Instant::now();
    let (sections, _) = context.ranked_sections(hits, clues);
    let report = render(
        sections,
        "mixed",
        None,
        &context,
        DualBudget::new(4096, 4096),
    );
    assert!(report.text.contains("a.rs:2  fn settle_invoices() {}"));
    assert!(!report.text.contains("[co-occurrence:") && !report.coverage.scan_complete());

    context.deadline = Instant::now() + Duration::from_secs(30);
    context.incomplete = false;
    let (hits, clues) = rank::search(&mut context, &files[..1], &query);
    ws.write("a.rs", "fn replacement() {}\n");
    let (sections, _) = context.ranked_sections(hits, clues);
    assert!(context.incomplete);
    assert!(sections.iter().all(|(_, rows)| rows.is_empty()));
}

#[test]
fn warm_expiry_during_checks_keeps_confirmed_implementation_only() {
    use super::{Query, WalkedFile};

    let ws = TempDirGuard::new("warm-expiry");
    ws.write("src/lib.rs", "pub fn settle_invoices() {}\n");
    ws.write("README.md", "settle_invoices guide\n");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(true);
    let files = ["src/lib.rs", "README.md"].map(|rel| WalkedFile {
        abs_path: repo.root().join(rel),
        rel_path: rel.into(),
    });
    let (request, waiting) = tokio::sync::oneshot::channel();
    let mut context = ranking_context(&ws, &request);
    context.root = repo.root();
    context.engine = Some(&engine);
    // Trigger expired() after the implementation has been read, without a timer.
    crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), move || drop(waiting));
    context.impact_coverage.omit("output_budget");
    let sections = context.sections(&files, &Query::parse("settle_invoices").unwrap());
    assert!(request.is_closed() && context.incomplete);
    assert!(context.impact_coverage.complete());
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, "Implementation");
    assert!(sections[0].1[0].contains("src/lib.rs:1"));
}

#[test]
fn task_context_dropping_only_the_revision_keeps_results_complete() {
    let ws = TempDirGuard::new("preview-revision");
    let (request, _waiting) = tokio::sync::oneshot::channel();
    let context = ranking_context(&ws, &request);
    let line = "源.rs:1  read";
    let expected = format!("Task context\n## Implementation\n{line}");
    let wire = format!("[static] [partial] {expected}");
    let render = |bytes| {
        super::render(
            vec![("Implementation", vec![line.into()])],
            "preview",
            None,
            &context,
            super::DualBudget::new(wire.chars().count(), bytes),
        )
    };
    let exact = render(wire.len());
    assert_eq!(exact.text, expected);
    assert!(exact.coverage.complete());
    assert_eq!(
        render(wire.len() - 1).coverage.metadata()["results_omitted"],
        true
    );
}

#[test]
fn task_context_explains_budget_when_secondary_sections_are_dropped() {
    let ws = TempDirGuard::new("preview-omissions");
    let (request, _waiting) = tokio::sync::oneshot::channel();
    for incomplete in [false, true] {
        let mut context = ranking_context(&ws, &request);
        context.incomplete = incomplete;
        if !incomplete {
            context.impact_coverage.omit("caller_limit");
        }
        let sections = vec![
            ("Implementation", vec!["core.js:1  read".into()]),
            ("Possible callers", vec!["app.js:2  start -> read".into()]),
            ("Test callers", vec!["test.js:3  check -> read".into()]),
            ("Suggested checks (not run)", vec!["x".repeat(512)]),
        ];
        let report = super::render(
            sections,
            "preview",
            None,
            &context,
            super::DualBudget::new(512, 512),
        );
        assert!(
            report.text.contains("[omitted by budget]"),
            "{}",
            report.text
        );
        assert_eq!(report.text.contains("[incomplete scan]"), incomplete);
        assert!(report.text.contains("app.js:2") && report.text.contains("test.js:3"));
        assert!(!report.text.contains("Suggested checks"));
        let meta = report.coverage.metadata();
        assert_eq!(meta["scan_complete"], !incomplete);
        assert_eq!(meta["results_omitted"], true);
        assert!(
            meta["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("output_budget"))
        );
    }
}

#[test]
fn task_context_reserves_unavailable_grammar_and_utf8_bytes() {
    let ws = TempDirGuard::new("grammar-preview");
    let (request, _waiting) = tokio::sync::oneshot::channel();
    let mut context = ranking_context(&ws, &request);
    let sections = vec![("Implementation", vec!["源".repeat(60)])];
    context.budget = super::DualBudget::new(300, 300);
    assert!(super::full_report_fits(&sections, &context));
    context.missing_grammars.insert("typescript");
    assert!(!super::full_report_fits(&sections, &context));
}

#[tokio::test]
async fn task_context_bm25_splits_acronyms_and_ranks_concentrated_usage() {
    let ws = TempDirGuard::new("term-frequency");
    ws.write(
        "src/a.rs",
        &format!(
            "fn http_server() {{}}\n{}",
            "fn unrelated() {}\n".repeat(100)
        ),
    );
    ws.write("src/z.rs", "fn http_server() { http_server_state(); }\n");
    for raw in ["HTTPServer", "http server"] {
        let text = query(&ws, raw).await;
        assert!(
            first_implementation(&text).contains("src/z.rs:1"),
            "{raw}: {text}"
        );
        assert!(text.contains("src/a.rs:1"), "{text}");
    }
    ws.write("src/exact.rs", "fn HTTPServer() {}\n");
    let text = query(&ws, "HTTPServer").await;
    assert!(
        first_implementation(&text).contains("src/exact.rs:1"),
        "{text}"
    );
}

#[tokio::test]
async fn code_evidence_reports_unmatched_terms_even_when_substrings_were_found() {
    let ws = TempDirGuard::new("substring-clues");
    ws.write(
        "src/tools.rs",
        "fn build_checkpoint_definition(inline_max_bytes: usize) {}\n",
    );
    let text = query(&ws, "check line definition").await;
    assert!(text.contains("Unmatched terms: check, line"), "{text}");
}

#[tokio::test]
async fn task_context_local_clues_keep_gaps_and_never_infer_callers_or_checks() {
    let ws = TempDirGuard::new("local-clues");
    ws.write("Cargo.toml", "[package]\nname='sample'\n");
    ws.write(
        "src/setup.rs",
        "pub fn install_workflow() {}\nfn boot() { install_workflow(); }\n",
    );
    let mut args = json!({"action":"task_context", "query":"评估 Windows Antigravity Codex 插件工具体验优化 安装验证 工作流"});
    let first = request(&ws, args.clone(), false).await.text;
    assert_eq!(first_implementation(&first), "(no matches)");
    for expected in [
        "## Local clues",
        "src/setup.rs:1",
        "Unmatched terms:",
        "评估",
        "Try query:",
    ] {
        assert!(first.contains(expected), "{first}");
    }
    assert!(
        !first.contains("boot ->") && !first.contains("cargo test"),
        "{first}"
    );
    let rev = first
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    args["since_rev"] = json!(rev);
    let same = request(&ws, args.clone(), true).await.text;
    assert!(same.contains("Unchanged"), "{same}");
    ws.write("src/setup.rs", "pub fn install_workflow_v2() {}\n");
    let changed = request(&ws, args.clone(), true).await.text;
    assert!(
        changed.contains("Changed sections") && changed.contains("install_workflow_v2"),
        "{changed}"
    );
    assert!(!changed.contains("## Possible callers"), "{changed}");
    args["max_chars"] = json!(90);
    let small = request(&ws, args, false).await.text;
    assert!(
        small.chars().count() <= 90 && small.contains("[partial]") && !small.contains("view_rev"),
        "{small}"
    );
    let mut transition = json!({"action":"task_context", "query":"星舟 冰川 星系"});
    let empty = request(&ws, transition.clone(), false).await.text;
    let rev = empty
        .split_once("[view_rev:")
        .unwrap()
        .1
        .split(']')
        .next()
        .unwrap();
    transition["since_rev"] = json!(rev);
    ws.write("src/setup.rs", "fn 星舟_冰川_星系() {}\n");
    let found = request(&ws, transition, false).await.text;
    assert!(
        found.contains("## Implementation\nsrc/setup.rs:1"),
        "{found}"
    );
    assert!(found.contains("## Local clues\n(no matches)"), "{found}");
    assert!(
        !found.contains("## Docs") && !found.contains("## Rules"),
        "{found}"
    );
    let absent = query(&ws, "未知蓝莓").await;
    assert!(
        absent.contains("Unmatched terms: 未知蓝莓") && !absent.contains("src/setup.rs"),
        "{absent}"
    );
}

#[tokio::test]
async fn task_context_learns_only_local_guide_and_comment_links_without_call_inference() {
    let ws = TempDirGuard::new("cooccurrence");
    ws.write(
        "src/pay.rs",
        "fn settle_invoices() {}\nfn boot() { settle_invoices(); }\n",
    );
    ws.write("src/ledger.rs", "fn match_payments() {}\n");
    ws.write("src/rebate.rs", "// 冰川返利\nfn grant_rebate() {}\n");
    ws.write("src/guide.rs", "// 星云汇款 maps to matchPayments\n");
    ws.write("AGENTS.md", "星舟结算 settleInvoices\n");
    ws.write("README.zh-CN.md", "星系对账 src/ledger.rs\n");
    ws.write(".gitignore", "ignored/\n");
    ws.write("ignored/AGENTS.md", "月球补贴 settleInvoices\n");
    ws.write(
        "src/mock.rs",
        "#[cfg(test)]\nmod tests {\n    // 孤岛补贴 settleInvoices\n    fn check() {}\n}\n",
    );
    for (raw, expected, origin) in [
        ("星舟结算", "src/pay.rs:1", "AGENTS.md:1"),
        ("星系对账", "src/ledger.rs:1", "README.zh-CN.md:1"),
        ("冰川返利", "src/rebate.rs:2", "src/rebate.rs:1"),
        ("星云汇款", "src/ledger.rs:1", "src/guide.rs:1"),
    ] {
        let text = query(&ws, raw).await;
        let hit = first_implementation(&text);
        assert!(
            hit.contains(expected) && hit.contains(origin) && hit.contains("weak match"),
            "{text}"
        );
        assert!(!text.contains("boot ->"), "{text}");
    }
    let mixed = query(&ws, "星舟结算 settle invoices pay").await;
    let linked = first_implementation(&mixed);
    assert!(
        linked.contains("src/pay.rs:1") && linked.contains("[co-occurrence: AGENTS.md:1]"),
        "{mixed}"
    );
    assert!(!mixed.contains("boot -> settle_invoices"), "{mixed}");
    assert!(!query(&ws, "月球补贴").await.contains("src/pay.rs"));
    let test_only = query(&ws, "孤岛补贴").await;
    assert!(
        test_only.contains("## Related tests\nsrc/mock.rs:3"),
        "{test_only}"
    );
    assert!(!test_only.contains("src/pay.rs"), "{test_only}");
    ws.write("AGENTS.md", "星舟结算 matchPayments\n");
    let changed = query(&ws, "星舟结算").await;
    assert!(
        first_implementation(&changed).contains("src/ledger.rs:1"),
        "{changed}"
    );
    assert!(!changed.contains("src/pay.rs"), "{changed}");
}

fn rewrite_preserving_fingerprint(path: &std::path::Path, text: &str) {
    use agyrs_core::workspace::FileFingerprint;

    let before = FileFingerprint::from_path(path).unwrap();
    let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(FileFingerprint::from_path(path), Some(before));
}

#[tokio::test]
async fn warm_query_revalidates_same_fingerprint_rewrites_after_sync() {
    let ws = TempDirGuard::new("warm-checks-rewrite");
    ws.write("Cargo.toml", "[package]\nname='demo'\nversion='0.1.0'\n");
    ws.write("src/lib.rs", "pub mod leaf;\n");
    ws.write("src/leaf.rs", "pub fn settle_invoices() {}\n");
    let original = "use demo::leaf::settle_invoices;\n#[xxxx] fn runs() { settle_invoices(); }\nfn main() {}\n";
    ws.write("src/main.rs", original);
    let args = json!({"action":"task_context", "query":"settle_invoices"});
    let first = request(&ws, args.clone(), true).await;
    assert!(
        first.text.contains("cargo test -p demo --lib"),
        "{}",
        first.text
    );

    let repo = WorkspaceEngine::global().get_or_create_repo(ws.path());
    let path = ws.path().join("src/main.rs");
    crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), move || {
        rewrite_preserving_fingerprint(&path, &original.replace("xxxx", "test"));
    });
    let warm = request(&ws, args.clone(), true).await;
    assert!(warm.text.contains("cargo test -p demo\n"), "{}", warm.text);
    let fresh = request(&ws, args, false).await;
    assert_eq!(warm.text, fresh.text);
    assert_eq!(warm.structured_content, fresh.structured_content);
}

#[tokio::test]
async fn task_context_rechecks_warm_links_without_cold_catalog_build() {
    let ws = TempDirGuard::new("warm-links");
    ws.write("README.md", "赤道结算 settleInvoices\n");
    ws.write("pay.rs", "fn settle_invoices() {}\n");
    ws.write("alt.rs", "fn settle_vouchers() {}\n");
    let repo = WorkspaceEngine::global().get_or_create_repo(ws.path());
    let args = json!({"action":"task_context", "query":"赤道结算"});
    let cold = request(&ws, args.clone(), true).await.text;
    assert!(first_implementation(&cold).contains("pay.rs:1"), "{cold}");
    assert!(!repo.read_state().has_healthy_catalog());
    repo.sync_if_needed(true);
    let warm = request(&ws, args.clone(), true).await.text;
    assert_eq!(warm, cold);
    rewrite_preserving_fingerprint(&ws.path().join("README.md"), "赤道结算 settleVouchers\n");
    let changed = request(&ws, args, true).await.text;
    assert!(
        first_implementation(&changed).contains("alt.rs:1"),
        "{changed}"
    );
    assert!(!changed.contains("pay.rs:1"), "{changed}");
}

#[tokio::test]
async fn task_context_filters_common_names_before_site_cap_in_cold_and_indexed_scans() {
    let ws = TempDirGuard::new("common-names");
    ws.write("a.py", &"main()\nrun()\nhandle()\n".repeat(75));
    ws.write("src/lib.rs", "pub fn main() {}\npub fn run() {}\npub fn handle() {}\nfn start_local() { main(); run(); handle(); }\n");
    for warm in [false, true] {
        for name in ["main", "run", "handle"] {
            let args = json!({"action":"task_context", "symbol":name, "def_file":"src/lib.rs"});
            let output = request(&ws, args, warm).await;
            let text = output.text;
            assert!(text.contains(&format!("start_local -> {name}")), "{text}");
            assert!(
                !text.contains("a.py:") && !text.contains("incomplete scan"),
                "{text}"
            );
        }
    }
}

#[tokio::test]
async fn task_context_common_names_keep_js_ts_family_and_scoped_shared_wrapper() {
    let ws = TempDirGuard::new("entry-family");
    ws.write("api.ts", "export function handle() {}\n");
    ws.write("ui.js", "function click() { handle(); }\n");
    ws.write("other.py", "handle()\nrun()\n");
    let args = json!({"action":"task_context", "symbol":"handle", "def_file":"api.ts"});
    let text = request(&ws, args, false).await.text;
    assert!(
        text.contains("click -> handle") && !text.contains("other.py:"),
        "{text}"
    );
    ws.write("lib.rs", "pub fn compute_totals() { shared(); }\npub fn run() { shared(); }\nfn shared() {}\nfn caller() { run(); }\n");
    let args = json!({"action":"task_context", "symbol":"compute_totals", "def_file":"lib.rs"});
    let text = request(&ws, args, false).await.text;
    assert!(
        text.contains("caller -> run") && !text.contains("other.py:"),
        "{text}"
    );
}

#[tokio::test]
async fn task_context_bm25_counts_unspaced_cjk_comments_and_ignores_import_only_truncation() {
    let ws = TempDirGuard::new("cjk-bm25-imports");
    ws.write(
        "src/z_dense.rs",
        "// 处理缓存失效问题\n// 重复说明缓存失效逻辑\n// 第三次提到缓存失效\npub fn sync_state() {}\n",
    );
    ws.write(
        "src/a_sparse.rs",
        "// 处理缓存失效问题\npub fn other_state() {}\n",
    );
    let ranked = query(&ws, "缓存失效").await;
    assert!(
        first_implementation(&ranked).starts_with("src/z_dense.rs:1"),
        "{ranked}"
    );

    // More than 64 import-only lines plus 1 real call site must not mark task_context incomplete.
    ws.write("src/target.ts", "export function targetFn() {}\n");
    ws.write(
        "src/caller.ts",
        "import { targetFn } from './target';\nexport function runCaller() { targetFn(); }\n",
    );
    let mut imports = String::new();
    for i in 0..70 {
        imports.push_str(&format!("import {{ targetFn as t{i} }} from './target';\n"));
    }
    ws.write("src/reimports.ts", &imports);
    let impact = request(
        &ws,
        json!({"action": "task_context", "symbol": "targetFn", "def_file": "src/target.ts"}),
        false,
    )
    .await
    .text;
    assert!(impact.contains("runCaller -> targetFn"), "{impact}");
    assert!(
        !impact.contains("[incomplete scan]") && !impact.contains("[partial]"),
        "import-only hits must not trigger incomplete scan: {impact}"
    );
}
