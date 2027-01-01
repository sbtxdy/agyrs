//! Glob discovery/stats, sorting, hardened read-only git, and byte-ceiling budget tests.

use super::TempWorkspace;
use crate::run_batch_search;
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn glob_negation_with_stats_fallback_and_ignored_penetration() {
    let ws = TempWorkspace::new("glob-stats");
    ws.write_file(".gitignore", "ignored_dir/\n*.log\n");
    ws.write_file("src/alpha.ts", "a\nb\nc\n");
    ws.write_file("src/alpha.test.ts", "test\n");
    ws.write_file("src/proxy-client.ts", "export const p = 1;\n");
    ws.write_bytes(
        "assets/logo.bin",
        &[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02],
    );
    ws.write_file("dist/bundle.js", "console.log('dist-hit');\n");
    ws.write_file("ignored_dir/secret.ts", "const secret = 'hidden';\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "*.ts,!*.test.ts", "with_stats": true },
                { "type": "glob", "pattern": "assets/*", "with_stats": true },
                { "type": "glob", "pattern": "proxy" },
                { "type": "glob", "pattern": "alpha|bundle" },
                { "type": "text", "pattern": "dist-hit", "path": "dist" },
                { "type": "text", "pattern": "hidden", "include_ignored": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_section = out
        .text
        .split("## Query 2 ")
        .next()
        .unwrap_or(out.text.as_str());
    assert!(q1_section.contains("src/alpha.ts (3 lines, "));
    assert!(!q1_section.contains("src/alpha.test.ts"));
    assert!(out.text.contains("assets/logo.bin (binary, "));
    assert!(
        out.text.contains("try \"*proxy*\" for substring matches"),
        "expected bare-word glob hint:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("hint: glob uses * and {a,b}, not regex |"),
        "expected regex '|' glob syntax hint:\n{}",
        out.text
    );
    assert!(out.text.contains("dist/bundle.js"));
    assert!(out.text.contains("ignored_dir/secret.ts"));
}

#[tokio::test]
async fn glob_sort_by_mtime_orders_newest_first() {
    let ws = TempWorkspace::new("mtime");
    ws.write_file("a_old.txt", "old\n");
    std::thread::sleep(Duration::from_millis(30));
    ws.write_file("z_new.txt", "new\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "*.txt", "sort_by": "mtime" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    let pos_new = out.text.find("z_new.txt").expect("z_new present");
    let pos_old = out.text.find("a_old.txt").expect("a_old present");
    assert!(
        pos_new < pos_old,
        "expected newer file first:\n{}",
        out.text
    );
}

#[tokio::test]
async fn git_security_blocks_hostile_payloads() {
    let ws = TempWorkspace::new("git-sec");
    let hostile = [
        "commit -m evil",
        "push origin main",
        "branch new-branch",
        "branch -D main",
        "tag v1.0",
        "stash pop",
        "stash drop",
        "worktree add ../x",
        "remote add evil https://x",
        "diff --output=/tmp/x",
        "log --config=core.pager=evil",
        "status && rm -rf /",
    ];
    let queries: Vec<_> = hostile
        .iter()
        .map(|p| json!({ "type": "git", "pattern": p }))
        .collect();

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({ "queries": queries }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(out.is_error, "all hostile git queries must fail");
    assert!(out.text.contains("ERROR:"));
    assert!(!out.text.contains("(empty output)"));
}

#[tokio::test]
async fn git_readonly_check_ignore_and_grep_exit_1() {
    let ws = TempWorkspace::new("git-readonly");
    let require_env = agyrs_core::env_flags::env_var_is_truthy("CI")
        || agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_ENV_TESTS");
    let init_status = match std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws.root)
        .status()
    {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !require_env => {
            eprintln!("[SKIP] git_readonly_check_ignore_and_grep_exit_1: `git` not found in PATH");
            return;
        }
        Err(err) => panic!("failed to launch `git init`: {err}"),
    };
    assert!(
        init_status.success(),
        "`git init -q` failed with status: {init_status}"
    );
    ws.write_file(".gitignore", "ignored.log\n");
    ws.write_file("tracked.txt", "hello git\n");
    let add_status = std::process::Command::new("git")
        .args(["add", ".gitignore", "tracked.txt"])
        .current_dir(&ws.root)
        .status()
        .expect("spawn `git add` after `git init` succeeded");
    assert!(
        add_status.success(),
        "`git add` failed with status: {add_status}"
    );

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "status --short" },
                { "type": "git", "pattern": "check-ignore tracked.txt" },
                { "type": "git", "pattern": "grep nonexistent_token_xyz" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("tracked.txt"));
    assert!(out.text.contains("(not ignored)"));
    assert!(out.text.contains("(no matches)"));
}

#[tokio::test]
async fn enforces_hard_byte_ceiling_and_broad_scan_tip() {
    let ws = TempWorkspace::new("byte-cap");
    let mut big = String::new();
    for i in 0..80 {
        big.push_str(&format!(
            "line {i:03}: 🚀中文测试匹配行 needle_token {}\n",
            "x".repeat(120)
        ));
    }
    ws.write_file("src/big_a.txt", &big);
    ws.write_file("src/big_b.txt", &big);

    let analyzer = Arc::new(NoopAstAnalyzer);
    let default_cfg = ToolRuntimeConfig::default();
    let out_9800 = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "needle_token", "max_results": 100 },
                { "type": "text", "pattern": "中文测试", "max_results": 100 }
            ]
        }),
        &ws.root,
        default_cfg,
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out_9800.is_error);
    assert!(
        out_9800.text.len() <= default_cfg.inline_max_bytes,
        "output {}B exceeded ceiling {}B",
        out_9800.text.len(),
        default_cfg.inline_max_bytes
    );

    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 1_200,
        call_timeout_secs: 30,
        ..ToolRuntimeConfig::default()
    };
    let out_tight = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "needle_token", "max_results": 80 }
            ]
        }),
        &ws.root,
        tight_cfg,
        analyzer,
    )
    .await;

    assert!(!out_tight.is_error);
    assert!(
        out_tight.text.len() <= tight_cfg.inline_max_bytes,
        "tight output {}B exceeded {}B",
        out_tight.text.len(),
        tight_cfg.inline_max_bytes
    );
    assert!(
        out_tight.text.contains("output_mode:"),
        "expected broad-scan or inline output_mode hint: {}",
        out_tight.text
    );
}

#[tokio::test]
async fn git_query_rejects_regular_file_path_with_actionable_error() {
    let ws = TempWorkspace::new("git-file-path-err");
    ws.write_file("src/main.rs", "fn main() {}\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "log -n 5", "path": "src/main.rs" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(out.is_error, "expected git file path error:\n{}", out.text);
    assert!(
        out.text.contains("-- <file>") && out.text.contains("src/main.rs"),
        "expected actionable '-- <file>' instruction:\n{}",
        out.text
    );
}

#[tokio::test]
async fn git_query_honors_explicit_max_results_and_validates_max_line_chars() {
    let ws = TempWorkspace::new("git-max-results");
    let require_env = agyrs_core::env_flags::env_var_is_truthy("CI")
        || agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_ENV_TESTS");
    let init_status = match std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws.root)
        .status()
    {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !require_env => {
            eprintln!(
                "[SKIP] git_query_honors_explicit_max_results_and_validates_max_line_chars: `git` not found in PATH"
            );
            return;
        }
        Err(err) => panic!("failed to launch `git init`: {err}"),
    };
    assert!(
        init_status.success(),
        "`git init -q` failed with status: {init_status}"
    );

    let run_git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&ws.root)
            .output()
            .unwrap_or_else(|e| panic!("spawn `git {:?}` failed: {e}", args));
        assert!(
            output.status.success(),
            "`git {:?}` failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["config", "user.name", "agyrs-test"]);
    run_git(&["config", "user.email", "agyrs-test@example.com"]);

    ws.write_file("f1.txt", "alpha 1\n");
    run_git(&["add", "f1.txt"]);
    run_git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "commit 1",
    ]);

    ws.write_file("f2.txt", "alpha 2\n");
    run_git(&["add", "f2.txt"]);
    run_git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "commit 2",
    ]);

    ws.write_file("f3.txt", "alpha 3\n");
    run_git(&["add", "f3.txt"]);
    run_git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "commit 3",
    ]);

    ws.write_file("f4.txt", "line1\nline2\nline3\nline4\nline5\n");
    ws.write_file("f5.txt", "b1\nb2\nb3\nb4\nb5\n");
    run_git(&["add", "f4.txt", "f5.txt"]);
    run_git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "commit 4",
    ]);

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "ls-files", "max_results": 2 },
                { "type": "git", "pattern": "ls-files" },
                { "type": "git", "pattern": "log --oneline", "max_results": 2 },
                { "type": "git", "pattern": "diff HEAD~1 HEAD", "max_results": 2 },
                { "type": "git", "pattern": "diff --name-only HEAD~1 HEAD", "max_results": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected git error:\n{}", out.text);

    let starts: Vec<usize> = (1..=5)
        .map(|i| {
            out.text
                .find(&format!("## Query {i} "))
                .unwrap_or_else(|| panic!("missing ## Query {i} in:\n{}", out.text))
        })
        .collect();
    let sec = |idx: usize| -> &str {
        let end = starts.get(idx + 1).copied().unwrap_or(out.text.len());
        &out.text[starts[idx]..end]
    };

    let q1 = sec(0);
    assert!(
        q1.contains("f1.txt")
            && q1.contains("f2.txt")
            && !q1.contains("f3.txt")
            && q1.contains("... [truncated: showed 2 of 5 lines (3 omitted)]"),
        "q1 (explicit max_results on ls-files):\n{q1}"
    );
    let q2 = sec(1);
    assert!(
        q2.contains("f1.txt") && q2.contains("f5.txt") && !q2.contains("[truncated:"),
        "q2 (omitted max_results must stay untruncated):\n{q2}"
    );
    let q3 = sec(2);
    assert!(
        q3.contains("commit 4")
            && q3.contains("commit 3")
            && !q3.contains("commit 1")
            && q3.contains("... [truncated: showed 2 of 4 lines (2 omitted)]"),
        "q3 (explicit max_results on log --oneline):\n{q3}"
    );
    let q4 = sec(3);
    assert!(
        q4.contains("f4.txt")
            && q4.contains("f5.txt")
            && q4.contains("+b5")
            && !q4.contains("[truncated: showed 2"),
        "q4 (patch diff must not be line-chopped):\n{q4}"
    );
    let q5 = sec(4);
    assert!(
        q5.contains("f4.txt")
            && !q5.contains("f5.txt")
            && q5.contains("... [truncated: showed 1 of 2 lines (1 omitted)]"),
        "q5 (diff --name-only with explicit max_results):\n{q5}"
    );

    let invalid = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "status --short", "max_line_chars": 120 },
                { "type": "glob", "pattern": "*.txt", "max_line_chars": 120 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        invalid.is_error,
        "expected max_line_chars rejection:\n{}",
        invalid.text
    );
    assert!(
        invalid
            .text
            .contains("Parameter(s) not supported for type: \"git\" queries: max_line_chars"),
        "missing git max_line_chars error:\n{}",
        invalid.text
    );
    assert!(
        invalid
            .text
            .contains("Parameter(s) not supported for type: \"glob\" queries: max_line_chars"),
        "missing glob max_line_chars error:\n{}",
        invalid.text
    );

    let default_ok = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "ls-files", "max_line_chars": 240 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !default_ok.is_error && default_ok.text.contains("f5.txt"),
        "default max_line_chars (240) must remain allowed for CLI IPC:\n{}",
        default_ok.text
    );

    ws.write_file("f5.txt", "unstaged edit\n");
    let combined = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "log -1 --patch-with-stat", "max_results": 1 },
                { "type": "git", "pattern": "log -1 --patch-with-raw", "max_results": 1 },
                { "type": "git", "pattern": "status -vv", "max_results": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!combined.is_error, "{}", combined.text);
    assert_eq!(combined.text.matches("+b5").count(), 2, "{}", combined.text);
    assert!(
        combined.text.contains("+unstaged edit"),
        "{}",
        combined.text
    );
    assert!(
        !combined.text.contains("[truncated: showed 1"),
        "{}",
        combined.text
    );

    let patch_queries = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "log -p", "max_results": 2 },
                { "type": "git", "pattern": "diff-tree -p --stat HEAD", "max_results": 2 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        !patch_queries.is_error,
        "unexpected git patch query error:\n{}",
        patch_queries.text
    );
    let q2_pos = patch_queries
        .text
        .find("## Query 2 ")
        .unwrap_or_else(|| panic!("missing ## Query 2 in:\n{}", patch_queries.text));
    let log_p_sec = &patch_queries.text[..q2_pos];
    let diff_tree_sec = &patch_queries.text[q2_pos..];
    assert!(
        log_p_sec.contains("f4.txt")
            && log_p_sec.contains("+b5")
            && log_p_sec.contains("alpha 1")
            && !log_p_sec.contains("[truncated: showed 2"),
        "log -p must not be line-chopped when max_results is provided:\n{log_p_sec}"
    );
    assert!(
        diff_tree_sec.contains("f4.txt")
            && diff_tree_sec.contains("f5.txt")
            && diff_tree_sec.contains("+line5")
            && diff_tree_sec.contains("+b5")
            && !diff_tree_sec.contains("[truncated: showed 2"),
        "diff-tree -p --stat must not be line-chopped when max_results is provided:\n{diff_tree_sec}"
    );
}
