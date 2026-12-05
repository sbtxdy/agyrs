//! Tests for hot-index ignored/hidden subdir fallback, 8 MiB parity, default lockfile skipping,
//! `type: "glob"` default case-insensitivity, and checked path validation.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES;
use crate::{
    BatchSearchRequest, SearchQuery, SearchQueryType, SearchRuntimeConfig, run_batch_search,
    run_batch_search_request,
};
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, OnceLock};

fn hot_config() -> SearchRuntimeConfig {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    SearchRuntimeConfig::default().with_workspace_engine(Some(engine))
}

fn split_sections(text: &str, count: usize) -> Vec<&str> {
    let starts: Vec<usize> = (1..=count)
        .map(|i| {
            text.find(&format!("## Query {i} "))
                .unwrap_or_else(|| panic!("missing ## Query {i} in:\n{text}"))
        })
        .collect();
    (0..count)
        .map(|idx| {
            let start = starts[idx];
            let end = starts.get(idx + 1).copied().unwrap_or(text.len());
            &text[start..end]
        })
        .collect()
}

#[tokio::test]
async fn indexed_hidden_default_ignored_and_gitignored_subdirs_fallback_cleanly() {
    let ws = TempWorkspace::new("indexed-subdir-fallback");
    std::fs::create_dir_all(ws.root.join(".git")).expect("create .git marker");
    ws.write_file(".gitignore", "gitignored_sub/\n");
    ws.write_file("src/normal.rs", "const FALLBACK_NEEDLE: usize = 0;\n");
    ws.write_file(".github/workflows/ci.yml", "run: echo FALLBACK_NEEDLE_GH\n");
    ws.write_file("dist/sub/bundle.js", "const x = 'FALLBACK_NEEDLE_DIST';\n");
    ws.write_file("target/tmp/artifact.txt", "FALLBACK_NEEDLE_TARGET\n");
    ws.write_file(
        "gitignored_sub/deep/secret.rs",
        "const SECRET: &str = \"FALLBACK_NEEDLE_GI\";\n",
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cfg = hot_config();

    // Warm up the hot WorkspaceEngine at repo root and confirm ignored subdirs stay excluded.
    let warmup = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "FALLBACK_NEEDLE", "outputMode": "files_with_matches" }
            ]
        }),
        &ws.root,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!warmup.is_error, "warmup failed: {}", warmup.text);
    assert!(warmup.text.contains("src/normal.rs"), "{}", warmup.text);
    assert!(!warmup.text.contains("ci.yml"), "{}", warmup.text);
    assert!(!warmup.text.contains("bundle.js"), "{}", warmup.text);
    assert!(!warmup.text.contains("artifact.txt"), "{}", warmup.text);
    assert!(!warmup.text.contains("secret.rs"), "{}", warmup.text);

    // Every hidden, DEFAULT_IGNORE_DIRS, or root-.gitignore-excluded subdir must transparently
    // fall back to cold disk scanning whether targeted via `cwd` or `query.path`.
    let cases = [
        (".github/workflows", "ci.yml", "FALLBACK_NEEDLE_GH"),
        ("dist/sub", "bundle.js", "FALLBACK_NEEDLE_DIST"),
        ("target/tmp", "artifact.txt", "FALLBACK_NEEDLE_TARGET"),
        ("gitignored_sub", "deep/secret.rs", "FALLBACK_NEEDLE_GI"),
        ("gitignored_sub/deep", "secret.rs", "FALLBACK_NEEDLE_GI"),
    ];

    for (subdir, expected_file, token) in cases {
        let sub_cwd = ws.root.join(subdir);
        let by_cwd = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": token },
                    { "type": "glob", "pattern": "**/*" }
                ]
            }),
            &sub_cwd,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!by_cwd.is_error, "cwd={subdir} failed:\n{}", by_cwd.text);
        let secs = split_sections(&by_cwd.text, 2);
        assert!(
            secs[0].contains(expected_file) && secs[0].contains(token),
            "hot cwd={subdir} text missed {expected_file}:\n{}",
            secs[0]
        );
        assert!(
            secs[1].contains(expected_file),
            "hot cwd={subdir} glob missed {expected_file}:\n{}",
            secs[1]
        );

        let by_path = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": token, "path": subdir },
                    { "type": "glob", "pattern": "**/*", "path": subdir }
                ]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!by_path.is_error, "path={subdir} failed:\n{}", by_path.text);
        let p_secs = split_sections(&by_path.text, 2);
        assert!(
            p_secs[0].contains(expected_file) && p_secs[0].contains(token),
            "hot path={subdir} text missed {expected_file}:\n{}",
            p_secs[0]
        );
        assert!(
            p_secs[1].contains(expected_file),
            "hot path={subdir} glob missed {expected_file}:\n{}",
            p_secs[1]
        );
    }

    // Normal tracked subdirectory remains searchable via hot index.
    let normal_sub = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "FALLBACK_NEEDLE" }
            ]
        }),
        &ws.root.join("src"),
        cfg,
        analyzer,
    )
    .await;
    assert!(!normal_sub.is_error, "{}", normal_sub.text);
    assert!(normal_sub.text.contains("normal.rs"), "{}", normal_sub.text);
}

#[tokio::test]
async fn oversized_file_consistent_between_hot_index_and_cold_disk() {
    assert_eq!(
        DIR_SEARCH_MAX_FILE_BYTES as u64,
        agyrs_core::workspace::repo::MAX_INDEXED_FILE_BYTES
    );

    let ws = TempWorkspace::new("oversized-hot-cold");
    ws.write_file("src/small.rs", "const OVERSIZED_PARITY_TOKEN: usize = 1;\n");
    let big_content = format!(
        "OVERSIZED_PARITY_TOKEN\n{}",
        "a".repeat(crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES + 1)
    );
    assert!(big_content.len() > DIR_SEARCH_MAX_FILE_BYTES);
    ws.write_file("big/huge.txt", &big_content);
    let at_limit = format!(
        "OVERSIZED_PARITY_TOKEN\n{}",
        " ".repeat(DIR_SEARCH_MAX_FILE_BYTES - "OVERSIZED_PARITY_TOKEN\n".len())
    );
    ws.write_file("big/allowed.txt", &at_limit);

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "OVERSIZED_PARITY_TOKEN" },
            { "type": "text", "pattern": "ABSENT_OVER_TOKEN" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_config(), analyzer).await;

    assert!(!cold.is_error, "cold error: {}", cold.text);
    assert!(!hot.is_error, "hot error: {}", hot.text);
    assert_eq!(
        hot.text, cold.text,
        "hot indexed search must match cold disk output on >8 MiB files"
    );

    let secs = split_sections(&hot.text, 2);
    assert!(secs[0].contains("src/small.rs"), "q1:\n{}", secs[0]);
    assert!(secs[0].contains("big/allowed.txt"), "q1:\n{}", secs[0]);
    assert!(
        secs[0].contains("[incomplete scan: 1 oversized; matches are a lower bound]"),
        "q1:\n{}",
        secs[0]
    );
    assert!(
        secs[0].contains("skipped 1 oversized file (>8 MiB): big/huge.txt"),
        "q1:\n{}",
        secs[0]
    );
    assert!(
        secs[1].contains("[incomplete scan: 1 oversized; matches are a lower bound]"),
        "q2:\n{}",
        secs[1]
    );
    assert!(
        secs[1].contains("skipped 1 oversized file (>8 MiB): big/huge.txt"),
        "q2:\n{}",
        secs[1]
    );
    assert!(secs[1].contains("(no matches)"), "q2:\n{}", secs[1]);
}

#[tokio::test]
async fn lockfiles_skipped_by_default_in_text_regex_across_cold_fused_and_hot_index() {
    let ws = TempWorkspace::new("lockfile-skip");
    ws.write_file("src/app.rs", "const LOCK_NEEDLE: &str = \"app\";\n");
    ws.write_file("Cargo.lock", "name = \"LOCK_NEEDLE\"\n");
    ws.write_file("package-lock.json", "{\"name\": \"LOCK_NEEDLE\"}\n");
    ws.write_file("pnpm-lock.yaml", "importer: LOCK_NEEDLE\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    for (mode, cfg) in [
        ("cold", SearchRuntimeConfig::default()),
        ("hot", hot_config()),
    ] {
        // Single-query text search exercises non-fused `discover.rs` (cold) and `indexed.rs` (hot).
        let single = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": "LOCK_NEEDLE" }
                ]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!single.is_error, "{mode} single error: {}", single.text);
        assert!(
            single.text.contains("src/app.rs"),
            "{mode} single:\n{}",
            single.text
        );
        assert!(
            !single.text.contains("Cargo.lock")
                && !single.text.contains("package-lock.json")
                && !single.text.contains("pnpm-lock.yaml"),
            "{mode} single leaked lockfile:\n{}",
            single.text
        );
        assert!(
            !single.text.contains("[incomplete scan:") && !single.text.contains("skipped"),
            "{mode} single must not report incomplete scan for default lockfile skip:\n{}",
            single.text
        );

        // Multi-query batch exercises fused cold scanner and hot index with all opt-in overrides.
        let batch = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": "LOCK_NEEDLE", "outputMode": "files_with_matches" },
                    { "type": "regex", "pattern": "LOCK_NEEDLE", "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "*.json", "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "includeIgnored": true, "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "*.lock", "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "Cargo.lock", "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "pnpm-lock.yaml", "outputMode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "path": "Cargo.lock" },
                    { "type": "glob", "pattern": "**/*" },
                    { "type": "glob", "pattern": "Cargo.lock" }
                ]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!batch.is_error, "{mode} batch error: {}", batch.text);
        let secs = split_sections(&batch.text, 10);

        for (label, s) in [("text", secs[0]), ("regex", secs[1])] {
            assert!(s.contains("src/app.rs"), "{mode} {label}:\n{s}");
            assert!(
                !s.contains("Cargo.lock")
                    && !s.contains("package-lock.json")
                    && !s.contains("pnpm-lock.yaml"),
                "{mode} {label} leaked lockfile:\n{s}"
            );
            assert!(
                !s.contains("[incomplete scan:") && !s.contains("skipped"),
                "{mode} {label} false incomplete scan:\n{s}"
            );
        }

        // Generic `*.json` must still skip `package-lock.json`.
        assert!(
            secs[2].contains("(no matches)") && !secs[2].contains("package-lock.json"),
            "{mode} generic *.json leaked package-lock.json:\n{}",
            secs[2]
        );

        // `includeIgnored: true` includes all lockfiles.
        for expected in [
            "src/app.rs",
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
        ] {
            assert!(
                secs[3].contains(expected),
                "{mode} includeIgnored missed {expected}:\n{}",
                secs[3]
            );
        }

        // Explicit lockfile globs match lockfiles.
        assert!(
            secs[4].contains("Cargo.lock"),
            "{mode} glob *.lock:\n{}",
            secs[4]
        );
        assert!(
            secs[5].contains("Cargo.lock"),
            "{mode} glob Cargo.lock:\n{}",
            secs[5]
        );
        assert!(
            secs[6].contains("pnpm-lock.yaml"),
            "{mode} glob pnpm-lock.yaml:\n{}",
            secs[6]
        );

        // Single-file `path: "Cargo.lock"` never skips lockfiles.
        assert!(
            secs[7].contains("Cargo.lock") && secs[7].contains("LOCK_NEEDLE"),
            "{mode} single-file Cargo.lock:\n{}",
            secs[7]
        );

        // `type: "glob"` never skips lockfiles.
        for expected in [
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
            "src/app.rs",
        ] {
            assert!(
                secs[8].contains(expected),
                "{mode} glob **/* missed {expected}:\n{}",
                secs[8]
            );
        }
        assert!(
            secs[9].contains("Cargo.lock"),
            "{mode} glob Cargo.lock missed Cargo.lock:\n{}",
            secs[9]
        );
    }
}

#[tokio::test]
async fn glob_defaults_to_case_insensitive_and_respects_explicit_case_sensitive_true() {
    let ws = TempWorkspace::new("glob-default-case");
    ws.write_file("README.md", "README_ONLY\n");
    ws.write_file("docs/SubReadme.MD", "sub readme\n");
    ws.write_file("src/Main.RS", "fn main() {}\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    for (mode, cfg) in [
        ("cold", SearchRuntimeConfig::default()),
        ("hot", hot_config()),
    ] {
        let out = run_batch_search(
            json!({
                "queries": [
                    { "type": "glob", "pattern": "*readme*" },
                    { "type": "glob", "pattern": "*readme*", "caseSensitive": true },
                    { "type": "glob", "pattern": "**/*.rs" },
                    { "type": "glob", "pattern": "**/*.rs", "caseSensitive": true },
                    { "type": "text", "pattern": "readme_only" },
                    { "type": "text", "pattern": "README_ONLY" }
                ]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!out.is_error, "{mode} error: {}", out.text);
        let secs = split_sections(&out.text, 6);

        assert!(
            secs[0].contains("README.md") && secs[0].contains("docs/SubReadme.MD"),
            "{mode} default glob should be case-insensitive:\n{}",
            secs[0]
        );
        assert!(
            secs[1].contains("(no files matched)"),
            "{mode} explicit caseSensitive:true must stay strict:\n{}",
            secs[1]
        );
        assert!(
            secs[2].contains("src/Main.RS"),
            "{mode} default glob **/*.rs should match uppercase extension:\n{}",
            secs[2]
        );
        assert!(
            secs[3].contains("(no files matched)"),
            "{mode} explicit caseSensitive:true **/*.rs must not match .RS:\n{}",
            secs[3]
        );
        assert!(
            secs[4].contains("(no matches)"),
            "{mode} text default should stay case-sensitive:\n{}",
            secs[4]
        );
        assert!(
            secs[5].contains("README.md"),
            "{mode} text exact case should match:\n{}",
            secs[5]
        );
    }

    // Typed SearchQuery::new aligns with JSON defaults.
    let typed_glob = SearchQuery::new(SearchQueryType::Glob, "*readme*");
    assert!(!typed_glob.case_sensitive);
    let typed_text = SearchQuery::new(SearchQueryType::Text, "README_ONLY");
    assert!(typed_text.case_sensitive);

    let typed_out = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![typed_glob, typed_text],
            max_chars: None,
        },
        &ws.root,
        SearchRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!typed_out.is_error, "{}", typed_out.text);
    let secs = split_sections(&typed_out.text, 2);
    assert!(
        secs[0].contains("README.md") && secs[0].contains("docs/SubReadme.MD"),
        "typed glob:\n{}",
        secs[0]
    );
    assert!(secs[1].contains("README.md"), "typed text:\n{}", secs[1]);
}

#[tokio::test]
async fn checked_path_rejects_drive_relative_and_control_char_paths() {
    let ws = TempWorkspace::new("checked-paths");
    ws.write_file("src/ok.rs", "const OK: usize = 1;\n");
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let ctrl_out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "OK", "path": "src/ok\0.rs" }
            ]
        }),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        ctrl_out.is_error,
        "expected control-char rejection:\n{}",
        ctrl_out.text
    );
    assert!(
        ctrl_out.text.contains("control characters"),
        "unexpected error:\n{}",
        ctrl_out.text
    );

    if cfg!(windows) {
        for bad in ["C:foo", "\\foo", "/foo/bar"] {
            let bad_path = run_batch_search(
                json!({
                    "queries": [
                        { "type": "text", "pattern": "OK", "path": bad }
                    ]
                }),
                &ws.root,
                SearchRuntimeConfig::default(),
                Arc::clone(&analyzer),
            )
            .await;
            assert!(
                bad_path.is_error,
                "expected query.path drive-relative rejection for {bad}:\n{}",
                bad_path.text
            );
            assert!(
                bad_path.text.contains("Windows drive-relative path"),
                "unexpected query.path error for {bad}:\n{}",
                bad_path.text
            );

            let bad_cwd = run_batch_search(
                json!({
                    "queries": [
                        { "type": "text", "pattern": "OK" }
                    ]
                }),
                Path::new(bad),
                SearchRuntimeConfig::default(),
                Arc::clone(&analyzer),
            )
            .await;
            assert!(
                bad_cwd.is_error,
                "expected cwd drive-relative rejection for {bad}:\n{}",
                bad_cwd.text
            );
            assert!(
                bad_cwd.text.contains("Windows drive-relative path"),
                "unexpected cwd error for {bad}:\n{}",
                bad_cwd.text
            );
        }
    }
}

#[tokio::test]
async fn non_git_workspace_first_search_on_subdir_honors_root_ignore() {
    let ws = TempWorkspace::new("non-git-root-ignore");
    ws.write_file(".ignore", "sub/ignored.txt\nsub/ignored_dir/\n");
    ws.write_file(".antigravityignore", "sub/ag_ignored.txt\n");
    ws.write_file("sub/keep.rs", "const NON_GIT_SUB_NEEDLE: usize = 1;\n");
    ws.write_file("sub/ignored.txt", "const NON_GIT_SUB_NEEDLE: usize = 2;\n");
    ws.write_file(
        "sub/ignored_dir/deep.rs",
        "const NON_GIT_SUB_NEEDLE: usize = 3;\n",
    );
    ws.write_file(
        "sub/ag_ignored.txt",
        "const NON_GIT_SUB_NEEDLE: usize = 4;\n",
    );
    ws.write_file("other/outside.rs", "const NON_GIT_SUB_NEEDLE: usize = 5;\n");

    // Dedicated engine ensures this `path: "sub"` call is the very first indexed search.
    static FIRST_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = FIRST_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let fresh_hot = SearchRuntimeConfig::default().with_workspace_engine(Some(engine));

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "NON_GIT_SUB_NEEDLE", "path": "sub" },
            { "type": "glob", "pattern": "*", "path": "sub" }
        ]
    });

    let hot = run_batch_search(payload.clone(), &ws.root, fresh_hot, Arc::clone(&analyzer)).await;
    let cold = run_batch_search(
        payload,
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");
    assert!(hot.text.contains("keep.rs"), "{}", hot.text);
    for forbidden in ["ignored.txt", "ignored_dir", "ag_ignored.txt", "outside.rs"] {
        assert!(
            !hot.text.contains(forbidden),
            "should exclude {forbidden}:\n{}",
            hot.text
        );
    }

    // Sibling path query against the same engine still works with root-level index.
    let sibling = run_batch_search(
        json!({ "queries": [{ "type": "text", "pattern": "NON_GIT_SUB_NEEDLE", "path": "other" }] }),
        &ws.root,
        fresh_hot,
        analyzer,
    )
    .await;
    assert!(!sibling.is_error, "{}", sibling.text);
    assert!(sibling.text.contains("outside.rs"), "{}", sibling.text);
    assert!(!sibling.text.contains("keep.rs"), "{}", sibling.text);
}

#[tokio::test]
async fn single_file_exceeding_max_results_hot_and_cold_parity() {
    let ws = TempWorkspace::new("single-file-cap-parity");
    let mut heavy = String::new();
    for _ in 0..105 {
        heavy.push_str("/* M_NDL */ M_NDL;\n");
    }
    ws.write_file("f_0000.rs", &heavy);
    for i in 1..80 {
        if i == 70 {
            ws.write_file(&format!("f_{i:04}.rs"), "const L: usize = M_NDL;\n");
        } else {
            ws.write_file(&format!("f_{i:04}.rs"), "const EMPTY: usize = 0;\n");
        }
    }

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "M_NDL" },
            { "type": "text", "pattern": "M_NDL", "maxResults": 50 },
            { "type": "text", "pattern": "M_NDL", "maxResults": 120 },
            { "type": "text", "pattern": "M_NDL", "multiline": true },
            { "type": "text", "pattern": "M_NDL", "excludeComments": true }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_config(), Arc::clone(&analyzer)).await;

    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");

    let cold_secs = split_sections(&cold.text, 5);
    assert!(
        cold_secs[0].contains("truncated at 40 matches; 2 files total (1 omitted)")
            && !cold_secs[0].contains("per-file cap"),
        "q1 (maxResults=40):\n{}",
        cold_secs[0]
    );
    assert!(
        cold_secs[1].contains("truncated at 50 matches; 2 files total (1 omitted)")
            && !cold_secs[1].contains("per-file cap"),
        "q2 (maxResults=50):\n{}",
        cold_secs[1]
    );
    assert!(
        cold_secs[2].contains("truncated at 101 matches")
            && cold_secs[2].contains("per-file cap (100) reached in: f_0000.rs"),
        "q3 (maxResults=120):\n{}",
        cold_secs[2]
    );
    assert!(
        cold_secs[4].contains("1+ files total"),
        "q5 (excludeComments AST early truncation):\n{}",
        cold_secs[4]
    );

    // >2,000 non-matching files after a single >maxResults file: cold shifts into bounded probe
    // mode just like hot (`1+ files total`).
    let probe_ws = TempWorkspace::new("single-file-probe-cap");
    let mut heavy_xy = String::new();
    for i in 0..45 {
        heavy_xy.push_str(&format!("let xy_{i:02} = 1;\n"));
    }
    probe_ws.write_file("a_0000.txt", &heavy_xy);
    for i in 1..2_100 {
        probe_ws.write_file(&format!("z_{i:04}.txt"), "plain\n");
    }
    let probe_payload = json!({
        "queries": [
            { "type": "text", "pattern": "xy", "maxResults": 40 }
        ]
    });
    let probe_cold = run_batch_search(
        probe_payload.clone(),
        &probe_ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let probe_hot = run_batch_search(probe_payload, &probe_ws.root, hot_config(), analyzer).await;
    assert!(!probe_cold.is_error, "{}", probe_cold.text);
    assert!(!probe_hot.is_error, "{}", probe_hot.text);
    assert_eq!(
        probe_hot.text, probe_cold.text,
        "probe hot vs cold mismatch"
    );
    assert!(
        probe_cold
            .text
            .contains("truncated at 40 matches; 1+ files total"),
        "expected early probe lower-bound notice:\n{}",
        probe_cold.text
    );
}

#[tokio::test]
async fn indexed_ast_filter_with_selective_glob_and_brace_lockfile_parity() {
    let ws = TempWorkspace::new("selective-ast-brace-lock");
    for i in 0..150 {
        ws.write_file(&format!("pad_{i:03}.txt"), "const SEL_NEEDLE: usize = 1;\n");
    }
    for i in 0..12 {
        ws.write_file(
            &format!("src/m_{i:02}.rs"),
            "fn SEL_NEEDLE() {}\nfn use_it() { SEL_NEEDLE(); }\n",
        );
    }
    ws.write_file("Cargo.toml", "name = \"BRACE_LOCK_NEEDLE\"\n");
    ws.write_file("Cargo.lock", "name = \"BRACE_LOCK_NEEDLE\"\n");
    ws.write_file("package-lock.json", "\"BRACE_LOCK_NEEDLE\": \"1.0.0\"\n");
    ws.write_file("config.yaml", "key: BRACE_LOCK_NEEDLE\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "SEL_NEEDLE", "glob": "*.rs", "enclosingRole": "ref", "outputMode": "count" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "*.{toml,lock}" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "{Cargo.lock,package-lock.json}" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "*.{toml,yaml}" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_config(), analyzer).await;

    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");

    let secs = split_sections(&hot.text, 4);
    assert!(
        secs[0].contains("(0 def, 12 ref; filtered 12 def)"),
        "{}",
        secs[0]
    );
    assert!(
        secs[1].contains("Cargo.toml") && secs[1].contains("Cargo.lock"),
        "{}",
        secs[1]
    );
    assert!(
        secs[2].contains("Cargo.lock") && secs[2].contains("package-lock.json"),
        "{}",
        secs[2]
    );
    assert!(
        secs[3].contains("Cargo.toml")
            && secs[3].contains("config.yaml")
            && !secs[3].contains("Cargo.lock")
            && !secs[3].contains("package-lock.json"),
        "{}",
        secs[3]
    );
}

#[tokio::test]
async fn multiline_directory_search_enforces_per_file_cap_hot_and_cold_parity() {
    let ws = TempWorkspace::new("multiline-dir-cap-parity");
    let mut heavy = String::new();
    for _ in 0..5 {
        heavy.push_str("// M_CAP\n");
    }
    for _ in 0..105 {
        heavy.push_str("let v = M_CAP;\n");
    }
    ws.write_file("f_0000.rs", &heavy);
    ws.write_file("f_0001.rs", "const NEXT: usize = M_CAP;\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockAstAnalyzer::new());
    let dir_payload = json!({
        "queries": [
            { "type": "text", "pattern": "M_CAP", "multiline": true, "maxResults": 120 },
            { "type": "text", "pattern": "M_CAP", "multiline": true, "maxResults": 120, "excludeComments": true }
        ]
    });

    let cold = run_batch_search(
        dir_payload.clone(),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(dir_payload, &ws.root, hot_config(), Arc::clone(&analyzer)).await;

    assert!(!cold.is_error, "cold err: {}", cold.text);
    assert!(!hot.is_error, "hot err: {}", hot.text);
    assert_eq!(hot.text, cold.text, "hot vs cold mismatch");

    let secs = split_sections(&cold.text, 2);
    assert!(
        secs[0].contains("f_0001.rs")
            && secs[0].contains("truncated at 101 matches")
            && secs[0].contains("per-file cap (100) reached in: f_0000.rs")
            && !secs[0].contains("  101:"),
        "q1 (multiline dir cap):\n{}",
        secs[0]
    );
    assert!(
        secs[1].contains("(filtered 5 noise)")
            && secs[1].contains("f_0001.rs")
            && secs[1].contains("truncated at 101 matches")
            && secs[1].contains("per-file cap (100) reached in: f_0000.rs"),
        "q2 (multiline dir cap + AST filter):\n{}",
        secs[1]
    );

    let single = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "M_CAP", "path": "f_0000.rs", "multiline": true, "maxResults": 120 }
            ]
        }),
        &ws.root,
        SearchRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!single.is_error, "single err: {}", single.text);
    assert!(
        single.text.contains("  110: let v = M_CAP;")
            && !single.text.contains("per-file cap")
            && !single.text.contains("[truncated"),
        "single-file multiline should not apply DIR_PER_FILE_CAP:\n{}",
        single.text
    );
}

#[tokio::test]
async fn cold_only_batch_skips_workspace_index_construction_and_hot_glob_matches_summary_parity() {
    static PREFLIGHT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = PREFLIGHT_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = SearchRuntimeConfig::default().with_workspace_engine(Some(engine));

    let ws = TempWorkspace::new("cold-preflight-and-glob-summary-parity");
    ws.write_file("src/lib.rs", "pub fn normal_api() {}\n");
    ws.write_file("src/util.ts", "export const util = 1;\n");
    ws.write_file(".hidden/secret.rs", "pub const HIDDEN_TOK: i32 = 1;\n");
    ws.write_file("dist/bundle.js", "const DIST_TOK = 2;\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    // 1. A batch whose queries all target hidden or default-ignored paths must stay on cold scan
    // without creating a tracked workspace index.
    let cold_batch = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": ".hidden/**/*.rs" },
                { "type": "text", "pattern": "HIDDEN_TOK", "glob": ".hidden/**" },
                { "type": "text", "pattern": "DIST_TOK", "glob": "dist/**" },
                { "type": "text", "pattern": "DIST_TOK", "path": "dist" }
            ]
        }),
        &ws.root,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!cold_batch.is_error, "{}", cold_batch.text);
    let cold_secs = split_sections(&cold_batch.text, 4);
    assert!(
        cold_secs[0].contains(".hidden/secret.rs"),
        "{}",
        cold_secs[0]
    );
    assert!(cold_secs[1].contains("HIDDEN_TOK"), "{}", cold_secs[1]);
    assert!(cold_secs[2].contains("DIST_TOK"), "{}", cold_secs[2]);
    assert!(cold_secs[3].contains("DIST_TOK"), "{}", cold_secs[3]);
    assert!(
        engine.get_tracked_repo(&ws.root).is_none(),
        "cold-only batch must not trigger WorkspaceEngine index creation"
    );

    // 2. Once a normal query runs, WorkspaceEngine tracks the repo and hot/cold glob count & summary match.
    let summary_args = json!({
        "queries": [
            { "type": "glob", "pattern": "**/*", "outputMode": "count" },
            { "type": "glob", "pattern": "**/*", "outputMode": "summary" }
        ]
    });
    let cold_summary = run_batch_search(
        summary_args.clone(),
        &ws.root,
        SearchRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot_summary = run_batch_search(summary_args, &ws.root, cfg, analyzer).await;
    assert!(!cold_summary.is_error, "{}", cold_summary.text);
    assert!(!hot_summary.is_error, "{}", hot_summary.text);
    assert_eq!(
        hot_summary.text, cold_summary.text,
        "hot and cold glob count/summary must match identically"
    );
    assert!(
        engine.get_tracked_repo(&ws.root).is_some(),
        "normal directory query should populate WorkspaceEngine index"
    );
}
