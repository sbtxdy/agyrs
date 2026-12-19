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
        context.incomplete,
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
        context.incomplete,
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
    let sections = context.sections(&files, &Query::parse("settle_invoices").unwrap());
    assert!(request.is_closed() && context.incomplete);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, "Implementation");
    assert!(sections[0].1[0].contains("src/lib.rs:1"));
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
