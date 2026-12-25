use super::{TempDirGuard, run_git_sync};
use crate::diff_impact::diff_parse::FileDiffStatus;
use crate::diff_impact::format::{DiffImpactRenderInput, format_diff_impact_output};
use crate::diff_impact::git::{BaseRefSpec, build_diff_pathspec_args, validate_git_base_ref};
use crate::diff_impact::signature::{
    extract_signature_fingerprint, extract_signature_fingerprint_with_lang,
};
use crate::diff_impact::symbols::FileImpactSummary;
use crate::run_diff_impact;
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::lang::FileLang;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

#[test]
fn signature_fingerprint_handles_rust_lifetimes_char_literals_long_sigs_and_multiline_decorators() {
    // Odd number of Rust lifetimes must never open a fake single-quoted string and swallow `)` / `{`.
    let rust_lt_v1 = [
        "pub fn pick_first<'a>(input: &'a str, fallback: &'static str) -> &'a str {",
        "    let sep = '\\x7f';",
        "    if input.is_empty() { fallback } else { input }",
        "}",
    ];
    let rust_lt_v2 = [
        "pub fn pick_first<'a>(input: &'a str, fallback: &'static str) -> &'a str {",
        "    let sep = '\\u{1234}';",
        "    let _ = sep;",
        "    input.trim()",
        "}",
    ];
    let (sig1, end1) =
        extract_signature_fingerprint_with_lang(&rust_lt_v1, 1, 4, Some(FileLang::Rust));
    let (sig2, end2) =
        extract_signature_fingerprint_with_lang(&rust_lt_v2, 1, 5, Some(FileLang::Rust));
    assert_eq!(
        sig1,
        "pub fn pick_first<'a>(input: &'a str, fallback: &'static str) -> &'a str"
    );
    assert_eq!(sig1, sig2);
    assert_eq!((end1, end2), (1, 1));

    // Auto-detection (lang = None) must also keep lifetimes and char literals accurate.
    let (sig_auto, end_auto) = extract_signature_fingerprint(&rust_lt_v1, 1, 4);
    assert_eq!(sig_auto, sig1);
    assert_eq!(end_auto, 1);

    // Char literal containing `{` must not terminate signature scanning early.
    let rust_char_const = ["pub const OPEN_BRACE: char = '{';"];
    let (const_sig, _) =
        extract_signature_fingerprint_with_lang(&rust_char_const, 1, 1, Some(FileLang::Rust));
    assert_eq!(const_sig, "pub const OPEN_BRACE: char = '{'");

    // Long multi-line Rust signature (> 6 lines, with where clause) must capture parameters past line 6.
    let long_sig_a = [
        "pub fn build_query<'a, T, U>(",
        "    p1: &'a str,",
        "    p2: &'a T,",
        "    p3: &'a U,",
        "    p4: usize,",
        "    p5: bool,",
        "    p6: Option<i32>,",
        "    p7: Vec<String>,",
        ") -> Result<&'a T, String>",
        "where",
        "    T: Clone + 'a,",
        "    U: Send + 'a,",
        "{",
        "    Ok(p2)",
        "}",
    ];
    let long_sig_b = [
        "pub fn build_query<'a, T, U>(",
        "    p1: &'a str,",
        "    p2: &'a T,",
        "    p3: &'a U,",
        "    p4: usize,",
        "    p5: bool,",
        "    p6: Option<i32>,",
        "    p7: Vec<u64>,",
        ") -> Result<&'a T, String>",
        "where",
        "    T: Clone + 'a,",
        "    U: Send + 'a,",
        "{",
        "    Ok(p2)",
        "}",
    ];
    let (long_a, long_end_a) =
        extract_signature_fingerprint_with_lang(&long_sig_a, 1, 15, Some(FileLang::Rust));
    let (long_b, long_end_b) =
        extract_signature_fingerprint_with_lang(&long_sig_b, 1, 15, Some(FileLang::Rust));
    assert_ne!(
        long_a, long_b,
        "param change on line 8 must change signature"
    );
    assert!(long_a.contains("where T: Clone + 'a, U: Send + 'a"));
    assert_eq!((long_end_a, long_end_b), (13, 13));

    // Multi-line Python `@decorator(...)` spanning nested brackets and strings with parens.
    let py_decorated = [
        "@app.route(",
        "    \"/api/(v1)\",",
        "    methods=[\"POST\", \"PUT\"],",
        ")",
        "@auth.require(",
        "    role=\"admin\",",
        ")",
        "async def create_order(",
        "    user_id: int,",
        "    amount: float,",
        ") -> dict[str, int]:",
        "    return {\"id\": user_id}",
    ];
    let (py_sig, py_end) =
        extract_signature_fingerprint_with_lang(&py_decorated, 1, 12, Some(FileLang::Python));
    assert_eq!(
        py_sig,
        "async def create_order(user_id: int, amount: float,) -> dict[str, int]:"
    );
    assert_eq!(py_end, 11);
}

#[tokio::test]
async fn diff_impact_rust_lifetime_body_edit_is_not_sig_changed_and_python_multiline_decorator_works()
 {
    let dir = TempDirGuard::new("diff-impact-b6-sig");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/parser.rs",
        "\
pub fn slice_head<'a>(input: &'a str) -> &'a str {
    input.trim()
}
",
    );
    dir.write(
        "src/routes.py",
        "\
@app.route(
    \"/api\",
    methods=[\"POST\"],
)
def handle_order(order_id: int) -> str:
    return str(order_id)
",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    // Only edit Rust body (odd count of `'a` lifetimes in signature!) and change Python `def` param.
    dir.write(
        "src/parser.rs",
        "\
pub fn slice_head<'a>(input: &'a str) -> &'a str {
    let cleaned = input.trim_start();
    cleaned.trim_end()
}
",
    );
    dir.write(
        "src/routes.py",
        "\
@app.route(
    \"/api\",
    methods=[\"POST\"],
)
def handle_order(order_id: int, dry_run: bool = False) -> str:
    return str(order_id)
",
    );

    let out = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("fn slice_head [body]"),
        "body-only edit in Rust fn with lifetimes must report [body], not [SIG CHANGED]:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("slice_head [SIG CHANGED]"),
        "false [SIG CHANGED] for Rust lifetime fn:\n{}",
        out.text
    );
    assert!(
        out.text.contains("handle_order [SIG CHANGED]")
            && out
                .text
                .contains("before: def handle_order(order_id: int) -> str:")
            && out
                .text
                .contains("after:  def handle_order(order_id: int, dry_run: bool = False) -> str:"),
        "expected accurate Python multiline-decorator signature diff:\n{}",
        out.text
    );
}

#[test]
fn validates_three_dot_worktree_base_ref_and_lockfile_pathspecs() {
    assert_eq!(
        validate_git_base_ref("main...WORKTREE").expect("valid WORKTREE range"),
        BaseRefSpec::ThreeDotWorktree {
            raw: "main...WORKTREE".to_string(),
            left: "main".to_string(),
        }
    );
    assert_eq!(
        validate_git_base_ref("origin/main...worktree").expect("case-insensitive worktree"),
        BaseRefSpec::ThreeDotWorktree {
            raw: "origin/main...worktree".to_string(),
            left: "origin/main".to_string(),
        }
    );
    assert!(validate_git_base_ref("...WORKTREE").is_err());
    assert!(validate_git_base_ref("--exec=calc...WORKTREE").is_err());

    let default_args = build_diff_pathspec_args(&[]);
    assert_eq!(default_args[0], "--");
    assert_eq!(default_args[1], ".");
    assert!(default_args.contains(&":(glob,exclude)**/Cargo.lock".to_string()));
    assert!(default_args.contains(&":(glob,exclude)**/package-lock.json".to_string()));

    let explicit_args = build_diff_pathspec_args(&["sub/Cargo.lock".to_string()]);
    assert!(!explicit_args.contains(&":(glob,exclude)**/Cargo.lock".to_string()));
    assert!(explicit_args.contains(&":(glob,exclude)**/package-lock.json".to_string()));
}

#[test]
fn format_diff_impact_emits_4mib_truncation_warning() {
    let summaries = vec![FileImpactSummary {
        display_path: "src/lib.rs".to_string(),
        old_path: "src/lib.rs".to_string(),
        new_path: "src/lib.rs".to_string(),
        status: FileDiffStatus::Modified,
        added_lines: 10,
        removed_lines: 2,
        ast_supported: true,
        caller_eligible: true,
        is_binary: false,
        is_untracked: false,
        skipped_reason: None,
        changes: Vec::new(),
    }];
    let rendered = format_diff_impact_output(&DiffImpactRenderInput {
        scope_label: "HEAD..WORKTREE",
        summaries: &summaries,
        caller_reports: &[],
        with_callers: false,
        caller_scan_truncated: false,
        skipped_caller_symbols: &[],
        noise_skipped_symbols: &[],
        diff_truncated: true,
        untracked_files: &[],
        untracked_incomplete_reason: None,
        max_chars: 4_000,
        max_bytes: 4_000,
    })
    .text;
    assert!(
        rendered.contains("[warning: git diff output truncated at 4 MiB;"),
        "expected explicit 4 MiB truncation warning, got:\n{rendered}"
    );
}

#[tokio::test]
async fn diff_impact_handles_mnemonic_prefix_large_lockfile_and_over_24_symbols_warning() {
    let dir = TempDirGuard::new("diff-impact-b9");
    run_git_sync(dir.path(), &["init"]);
    // Enable mnemonicPrefix in local repo config to simulate user's ~/.gitconfig.
    run_git_sync(dir.path(), &["config", "diff.mnemonicPrefix", "true"]);

    let mut initial_api = String::new();
    let mut updated_api = String::new();
    for i in 0..27 {
        initial_api.push_str(&format!(
            "pub fn breaking_sym_{i:02}(x: i32) -> i32 {{ x }}\n"
        ));
        updated_api.push_str(&format!(
            "pub fn breaking_sym_{i:02}(x: i32, y: i32) -> i32 {{ x + y }}\n"
        ));
    }
    dir.write("src/api.rs", &initial_api);
    dir.write("Cargo.lock", "version = 3\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write("src/api.rs", &updated_api);
    // Write a > 4.2 MiB lockfile diff that would previously push `src/api.rs` past 4 MiB truncation.
    let big_lock = "package = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n".repeat(85_000);
    dir.write("Cargo.lock", &big_lock);

    let out = run_diff_impact(
        json!({ "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("src/api.rs") && out.text.contains("breaking_sym_00 [SIG CHANGED]"),
        "diff.mnemonicPrefix=true + huge Cargo.lock must not break src/api.rs parsing:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("git diff output truncated at 4 MiB"),
        "excluded Cargo.lock must not trigger 4 MiB truncation:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("[warning: caller scan capped at first 24 breaking symbols; skipped 3:")
            && out.text.contains("breaking_sym_24"),
        "expected honest >24 symbols caller-cap warning, got:\n{}",
        out.text
    );
}

#[tokio::test]
async fn diff_impact_supports_three_dot_worktree_excluding_upstream_commits() {
    let dir = TempDirGuard::new("diff-impact-f2-worktree");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/upstream.rs",
        "pub fn upstream_fn(a: i32) -> i32 { a }\n",
    );
    dir.write(
        "src/committed.rs",
        "pub fn committed_fn(a: i32) -> i32 { a }\n",
    );
    dir.write("src/staged.rs", "pub fn staged_fn(a: i32) -> i32 { a }\n");
    dir.write(
        "src/unstaged.rs",
        "pub fn unstaged_fn(a: i32) -> i32 { a }\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "base"]);
    run_git_sync(dir.path(), &["branch", "-M", "main"]);

    // Diverge on feature branch with a committed change.
    run_git_sync(dir.path(), &["checkout", "-b", "feat"]);
    dir.write(
        "src/committed.rs",
        "pub fn committed_fn(a: i32, b: i32) -> i32 { a + b }\n",
    );
    run_git_sync(dir.path(), &["add", "src/committed.rs"]);
    run_git_sync(dir.path(), &["commit", "-m", "feat commit"]);

    // Advance `main` with an unrelated upstream commit.
    run_git_sync(dir.path(), &["checkout", "main"]);
    dir.write(
        "src/upstream.rs",
        "pub fn upstream_fn(a: i32, extra: i32) -> i32 { a + extra }\n",
    );
    run_git_sync(dir.path(), &["add", "src/upstream.rs"]);
    run_git_sync(dir.path(), &["commit", "-m", "main advance"]);

    // Back on `feat`, add a staged change and an unstaged worktree change.
    run_git_sync(dir.path(), &["checkout", "feat"]);
    dir.write(
        "src/staged.rs",
        "pub fn staged_fn(a: i32, b: i32) -> i32 { a + b }\n",
    );
    run_git_sync(dir.path(), &["add", "src/staged.rs"]);
    dir.write(
        "src/unstaged.rs",
        "pub fn unstaged_fn(a: i32, b: i32) -> i32 { a + b }\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_diff_impact(
        json!({ "base": "main...WORKTREE", "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("scope: main...WORKTREE (merge-base "),
        "expected merge-base scope header, got:\n{}",
        out.text
    );
    for expected in [
        "committed_fn [SIG CHANGED]",
        "staged_fn [SIG CHANGED]",
        "unstaged_fn [SIG CHANGED]",
    ] {
        assert!(
            out.text.contains(expected),
            "missing {expected:?} in main...WORKTREE output:\n{}",
            out.text
        );
    }
    assert!(
        !out.text.contains("upstream_fn") && !out.text.contains("upstream.rs"),
        "upstream commits on main must be excluded from main...WORKTREE:\n{}",
        out.text
    );

    // Reject `...WORKTREE` combined with `staged: true` and nonexistent base refs.
    let staged_err = run_diff_impact(
        json!({ "base": "main...WORKTREE", "staged": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        staged_err.is_error,
        "expected error for ...WORKTREE + staged"
    );

    let missing_ref = run_diff_impact(
        json!({ "base": "no-such-branch...WORKTREE" }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        missing_ref.is_error,
        "expected error for invalid base ref before ...WORKTREE"
    );
}

#[tokio::test]
async fn diff_impact_ranks_confirmed_importer_usage_above_unrelated_files_and_pure_imports() {
    let dir = TempDirGuard::new("diff-impact-u6-ranking");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/tax.ts",
        "export function computeTax(amount: number): number {\n  return amount * 0.1;\n}\n",
    );
    dir.write(
        "src/other.ts",
        "export function computeTax(x: number): number {\n  return x;\n}\n",
    );
    // Alphabetically earlier unrelated files (both pure import and usage of `./other`).
    for i in 0..8 {
        dir.write(
            &format!("src/aaa_noise_{i:02}.ts"),
            "import { computeTax } from './other';\nexport const val = computeTax(1);\n",
        );
    }
    // Alphabetically last file that actually imports `./tax` (pure import on line 1, real call on line 3).
    dir.write(
        "src/zzz_real_caller.ts",
        "import { computeTax } from './tax';\nexport function checkout(): number {\n  return computeTax(250);\n}\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "src/tax.ts",
        "export function computeTax(amount: number, rate: number): number {\n  return amount * rate;\n}\n",
    );

    let out = run_diff_impact(
        json!({ "with_callers": true, "max_callers_per_symbol": 3 }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let callers = out.text.split("## Impacted Callers").nth(1).unwrap_or("");
    let hit_lines: Vec<&str> = callers
        .lines()
        .filter(|l| l.starts_with("- src/"))
        .collect();
    assert_eq!(
        hit_lines.len(),
        3,
        "expected 3 top-ranked callers:\n{callers}"
    );
    assert!(
        hit_lines[0].contains("src/zzz_real_caller.ts:3: return computeTax(250);"),
        "expected confirmed importer actual usage to rank #1 ahead of alphabetical aaa_noise files and pure imports:\n{callers}"
    );
    // Remaining top slots should prioritize actual usage lines ahead of pure import declarations.
    assert!(
        !hit_lines[1].contains("import { computeTax }"),
        "expected actual usage line ranked above pure import line:\n{callers}"
    );
}

#[test]
fn build_diff_pathspec_args_uses_literal_magic_and_normalizes_separators() {
    let bracket_args = build_diff_pathspec_args(&[
        "src/app/[id]/page.tsx".to_string(),
        r"src\routes\[...slug]\+page.svelte\".to_string(),
    ]);
    assert_eq!(bracket_args[0], "--");
    assert_eq!(bracket_args[1], ":(literal)src/app/[id]/page.tsx");
    assert_eq!(
        bracket_args[2],
        ":(literal)src/routes/[...slug]/+page.svelte"
    );

    let win_bracket = build_diff_pathspec_args(&["./src\\app\\[id]/".to_string()]);
    assert_eq!(win_bracket[1], ":(literal)src/app/[id]");

    let dot_args = build_diff_pathspec_args(&[".".to_string()]);
    assert_eq!(dot_args[1], ".");

    let lock_win = build_diff_pathspec_args(&["sub\\Cargo.lock".to_string()]);
    assert_eq!(lock_win[1], ":(literal)sub/Cargo.lock");
    assert!(!lock_win.contains(&":(glob,exclude)**/Cargo.lock".to_string()));
    assert!(lock_win.contains(&":(glob,exclude)**/package-lock.json".to_string()));
}

#[tokio::test]
async fn diff_impact_matches_dynamic_route_bracket_paths_literally() {
    let dir = TempDirGuard::new("diff-impact-literal-brackets");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "src/app/[id]/page.tsx",
        "export function loadItem(id: string): string {\n  return id;\n}\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "src/app/[id]/page.tsx",
        "export function loadItem(id: number): string {\n  return String(id);\n}\n",
    );
    dir.write(
        "src/routes/[...slug]/page.ts",
        "export function resolveSlug(slug: string): string {\n  return slug;\n}\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let file_out = run_diff_impact(
        json!({
            "paths": ["src/app/[id]/page.tsx"],
            "with_callers": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!file_out.is_error, "unexpected error: {}", file_out.text);
    assert!(
        file_out.text.contains("src/app/[id]/page.tsx") && file_out.text.contains("[SIG CHANGED]"),
        "expected literal match for bracket route file:\n{}",
        file_out.text
    );

    let dir_out = run_diff_impact(
        json!({
            "paths": ["src/app/[id]"],
            "with_callers": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!dir_out.is_error, "unexpected error: {}", dir_out.text);
    assert!(
        dir_out.text.contains("src/app/[id]/page.tsx") && dir_out.text.contains("[SIG CHANGED]"),
        "expected literal match for bracket route directory:\n{}",
        dir_out.text
    );

    let untracked_out = run_diff_impact(
        json!({
            "paths": ["src/routes/[...slug]/page.ts"],
            "with_callers": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        !untracked_out.is_error,
        "unexpected error: {}",
        untracked_out.text
    );
    assert!(
        untracked_out.text.contains("src/routes/[...slug]/page.ts")
            && untracked_out.text.contains("resolveSlug"),
        "expected untracked literal match for catch-all bracket route:\n{}",
        untracked_out.text
    );
}

#[test]
fn format_diff_impact_packs_partial_breaking_symbols_under_tight_single_file_budget() {
    use crate::diff_impact::symbols::{SymbolChange, SymbolChangeKind};

    let changes: Vec<SymbolChange> = (0..20)
        .map(|i| SymbolChange {
            qualified_name: format!("sym_{i}"),
            bare_name: format!("sym_{i}"),
            kind: "fn".to_string(),
            start_line: i * 5 + 1,
            end_line: i * 5 + 4,
            sig_end_line: i * 5 + 1,
            old_signature: None,
            exported: true,
            change: SymbolChangeKind::SignatureChanged {
                before: format!("pub fn sym_{i}(x: i32) -> i32"),
                after: format!("pub fn sym_{i}(x: i64, flag: bool) -> i64"),
            },
        })
        .collect();

    let single = vec![FileImpactSummary {
        display_path: "src/big.rs".to_string(),
        old_path: "src/big.rs".to_string(),
        new_path: "src/big.rs".to_string(),
        status: FileDiffStatus::Modified,
        added_lines: 40,
        removed_lines: 20,
        ast_supported: true,
        caller_eligible: true,
        is_binary: false,
        is_untracked: false,
        skipped_reason: None,
        changes,
    }];
    let rendered = format_diff_impact_output(&DiffImpactRenderInput {
        scope_label: "HEAD..WORKTREE",
        summaries: &single,
        caller_reports: &[],
        with_callers: false,
        caller_scan_truncated: false,
        skipped_caller_symbols: &[],
        noise_skipped_symbols: &[],
        diff_truncated: false,
        untracked_files: &[],
        untracked_incomplete_reason: None,
        max_chars: 480,
        max_bytes: 480,
    })
    .text;
    assert!(
        rendered.chars().count() <= 480 && rendered.len() <= 480,
        "output exceeded budget:\n{rendered}"
    );
    assert!(
        rendered.contains("### src/big.rs")
            && rendered.contains("- ~ fn sym_0 [SIG CHANGED]")
            && rendered.contains("- ~ fn sym_1 [SIG CHANGED]")
            && rendered.contains("more symbols omitted)"),
        "expected incremental symbol packing instead of dropping file to 0 symbols:\n{rendered}"
    );

    let two_files = vec![
        single[0].clone(),
        FileImpactSummary {
            display_path: "src/other.rs".to_string(),
            old_path: "src/other.rs".to_string(),
            new_path: "src/other.rs".to_string(),
            status: FileDiffStatus::Modified,
            added_lines: 2,
            removed_lines: 1,
            ast_supported: true,
            caller_eligible: true,
            is_binary: false,
            is_untracked: false,
            skipped_reason: None,
            changes: vec![SymbolChange {
                qualified_name: "helper".to_string(),
                bare_name: "helper".to_string(),
                kind: "fn".to_string(),
                start_line: 1,
                end_line: 3,
                sig_end_line: 1,
                old_signature: None,
                exported: false,
                change: SymbolChangeKind::BodyChanged,
            }],
        },
    ];
    let rendered_two = format_diff_impact_output(&DiffImpactRenderInput {
        scope_label: "HEAD..WORKTREE",
        summaries: &two_files,
        caller_reports: &[],
        with_callers: false,
        caller_scan_truncated: false,
        skipped_caller_symbols: &[],
        noise_skipped_symbols: &[],
        diff_truncated: false,
        untracked_files: &[],
        untracked_incomplete_reason: None,
        max_chars: 520,
        max_bytes: 520,
    })
    .text;
    assert!(
        rendered_two.chars().count() <= 520 && rendered_two.len() <= 520,
        "two-file output exceeded budget:\n{rendered_two}"
    );
    assert!(
        rendered_two.contains("- ~ fn sym_0 [SIG CHANGED]")
            && rendered_two.contains("more symbols omitted)")
            && rendered_two.contains("more changed files omitted"),
        "expected partial symbols + file omission footer:\n{rendered_two}"
    );
}

#[tokio::test]
async fn diff_impact_caller_scan_discovers_monorepo_subpackage_manifests() {
    use agyrs_core::workspace::WorkspaceEngine;

    let dir = TempDirGuard::new("diff-impact-monorepo-manifests");
    run_git_sync(dir.path(), &["init"]);
    // Subpackage tsconfig.json + Python pyproject.toml, plus alphabetically-earlier noise callers.
    dir.write(
        "apps/web/tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
    );
    dir.write(
        "apps/web/src/lib/calc.ts",
        "export function computeMonoFee(x: number): number {\n  return x;\n}\n",
    );
    dir.write(
        "apps/web/src/app/page.ts",
        "import { computeMonoFee } from '@/lib/calc';\nexport const total = computeMonoFee(10);\n",
    );
    dir.write(
        "apps/aaa_noise/page.ts",
        "import { computeMonoFee } from './other';\nexport const total = computeMonoFee(1);\n",
    );

    dir.write(
        "services/billing/pyproject.toml",
        "[project]\nname = \"billing\"\n",
    );
    dir.write("services/billing/src/billing/__init__.py", "");
    dir.write(
        "services/billing/src/billing/tax.py",
        "def compute_mono_tax(amount: int) -> int:\n    return amount\n",
    );
    dir.write(
        "services/billing/src/billing/api.py",
        "from billing.tax import compute_mono_tax\n\ndef handle() -> int:\n    return compute_mono_tax(42)\n",
    );
    dir.write(
        "apps/aaa_noise/helper.py",
        "from other import compute_mono_tax\n\ndef handle() -> int:\n    return compute_mono_tax(1)\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "apps/web/src/lib/calc.ts",
        "export function computeMonoFee(x: number, y: number): number {\n  return x + y;\n}\n",
    );
    dir.write(
        "services/billing/src/billing/tax.py",
        "def compute_mono_tax(amount: int, rate: float) -> float:\n    return amount * rate\n",
    );

    static ENGINE: std::sync::OnceLock<WorkspaceEngine> = std::sync::OnceLock::new();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);

    for (label, cfg) in [
        ("uncached", ToolRuntimeConfig::default()),
        (
            "cached-workspace",
            ToolRuntimeConfig {
                workspace_engine: Some(engine),
                ..ToolRuntimeConfig::default()
            },
        ),
    ] {
        let out = run_diff_impact(
            json!({ "with_callers": true, "max_callers_per_symbol": 1 }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!out.is_error, "{label} unexpected error: {}", out.text);
        assert!(
            out.text.contains("apps/web/src/app/page.ts:2:"),
            "{label}: expected subpackage tsconfig importer to rank #1 ahead of apps/aaa_noise/page.ts:\n{}",
            out.text
        );
        assert!(
            out.text.contains("services/billing/src/billing/api.py:4:"),
            "{label}: expected subpackage pyproject importer to rank #1 ahead of apps/aaa_noise/helper.py:\n{}",
            out.text
        );
    }
}
