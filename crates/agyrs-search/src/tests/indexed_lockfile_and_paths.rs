//! Tests for hot-index ignored/hidden subdir fallback, 8 MiB parity, default lockfile skipping,
//! `type: "glob"` default case-insensitivity, and checked path validation.

use super::{MockAstAnalyzer, TempWorkspace};
use crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES;
use crate::{
    BatchSearchRequest, SearchQuery, SearchQueryType, run_batch_search, run_batch_search_request,
};
use agyrs_core::workspace::{IndexedDecodeKind, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, OnceLock};

fn hot_config() -> ToolRuntimeConfig {
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    ToolRuntimeConfig::default().with_workspace_engine(Some(engine))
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
async fn cold_literal_counts_match_individual_queries() {
    let ws = TempWorkspace::new("fused-counts");
    ws.write_file("src/one.rs", "ababa ababa\r\naba中\n\nABA\n最后中aba");
    let mut utf16 = vec![0xff, 0xfe];
    for unit in "aba中\r\n中中\r\n".encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    ws.write_bytes("src/two.txt", &utf16);
    // These files exceed the grouped matcher's size gate. Sparse lines exercise it,
    // while dense overlaps require a clean fallback before any counts are emitted.
    ws.write_file(
        "src/large.rs",
        &format!("{}\naba中 aba\r\nbaba", "padding ".repeat(24_000)),
    );
    ws.write_file("src/dense.rs", &"ababa".repeat(40_000));
    // Past the binary probe prefix, leave grep-searcher in charge of its NUL semantics.
    let mut late_nul = "abaaba\n".repeat(24_000);
    late_nul.push_str("aba\0中aba\n");
    ws.write_file("src/late.txt", &late_nul);

    let queries = [
        json!({"type": "text", "pattern": "aba", "output_mode": "count"}),
        json!({"type": "text", "pattern": "ba", "output_mode": "count", "glob": "*.rs"}),
        json!({"type": "text", "pattern": "aba", "output_mode": "count", "max_results": 1}),
        json!({"type": "text", "pattern": "aba", "output_mode": "totals", "max_results": 1}),
        json!({"type": "text", "pattern": "中", "output_mode": "summary", "max_results": 1}),
        json!({"type": "text", "pattern": "中", "output_mode": "count"}),
        json!({"type": "text", "pattern": "aba", "word_boundary": true, "output_mode": "count"}),
        json!({"type": "text", "pattern": "aba", "case_sensitive": false, "output_mode": "count"}),
        json!({"type": "regex", "pattern": "a.a", "output_mode": "count"}),
    ];
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let batch = run_batch_search(
        json!({"queries": queries}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!batch.is_error, "{}", batch.text);
    for (query, section) in queries
        .iter()
        .zip(split_sections(&batch.text, queries.len()))
    {
        let single = run_batch_search(
            json!({"queries": [query]}),
            &ws.root,
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!single.is_error, "{}", single.text);
        let body = |s: &str| {
            s.split_once('\n')
                .expect("query header")
                .1
                .trim()
                .to_owned()
        };
        assert_eq!(body(section), body(&single.text), "query {query}");
    }
}

#[tokio::test]
async fn text_and_regex_word_boundaries_match_in_resident_and_disk_search() {
    let ws = TempWorkspace::new("ascii-word-boundary");
    ws.write_file(
        "tokens.txt",
        "foo\néfoo中\n$foo\nfoo_\nafoo\nfooZ\n0foo\nfoo9\n",
    );
    let payload = json!({"queries": [
        {"type": "text", "pattern": "foo", "word_boundary": true},
        {"type": "regex", "pattern": "fo+", "word_boundary": true}
    ]});
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_config(), analyzer).await;
    assert!(!cold.is_error, "{}", cold.text);
    assert!(!hot.is_error, "{}", hot.text);
    assert_eq!(hot.text, cold.text);
    for section in split_sections(&cold.text, 2) {
        let hits: Vec<_> = section
            .lines()
            .filter(|line| line.starts_with("  "))
            .collect();
        assert_eq!(hits, ["  1: foo", "  2: éfoo中"], "{section}");
    }
}

#[tokio::test]
async fn resident_scoped_search_preserves_locked_ignore_blind_spots() {
    use std::os::windows::fs::OpenOptionsExt;

    // The resident watcher is intentionally disabled under TEMP.
    let root = std::env::current_exe()
        .unwrap()
        .with_file_name(format!("agyrs-search-locked-rules-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let ws = TempWorkspace {
        root: agyrs_core::paths::canonicalize_best_effort(&root),
    };
    std::fs::create_dir(ws.root.join(".git")).unwrap();
    let alias_parent = TempWorkspace::new("locked-rule-alias");
    let alias = alias_parent.root.join("workspace");
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&ws.root)
            .status()
            .unwrap()
            .success()
    );
    ws.write_file("pkg/src/hidden.rs", "fn find_marker() {}");
    ws.write_file("pkg/src/visible.rs", "fn find_marker() {}");
    ws.write_file("other/free.rs", "fn find_marker() {}");
    let rules = ws.write_file("pkg/.gitignore", "hidden.rs\n");
    let lock = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(rules)
        .unwrap();
    let payload = json!({ "queries": [
        {"type":"glob", "path":"pkg/src", "pattern":"*.rs"},
        {"type":"text", "path":"pkg/src", "pattern":"find_marker"},
        {"type":"text", "path":"other", "pattern":"find_marker"},
        {"type":"glob", "path":"pkg/src", "include_ignored":true, "pattern":"*.rs"},
        {"type":"text", "path":"pkg/src/hidden.rs", "pattern":"find_marker"}
    ] });
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let run = |alias_query: bool| {
        run_batch_search(
            if alias_query {
                json!({"queries": [payload["queries"][0]]})
            } else {
                payload.clone()
            },
            if alias_query { &alias } else { &ws.root },
            ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
            Arc::new(NoopAstAnalyzer),
        )
    };
    let locked_alias = run(true).await;
    let locked = run(false).await;
    assert!(!locked.is_error, "{}", locked.text);
    let repo = engine
        .get_tracked_repo(&ws.root)
        .unwrap_or_else(|| panic!("{}: {}", ws.root.display(), locked.text));
    assert!(repo.read_state().watcher_active);
    drop(lock);
    let recovered_alias = run(true).await;
    let recovered = run(false).await;
    repo.stop_watcher();
    for (blocked, output, via_alias) in [
        (true, locked, locked_alias),
        (false, recovered, recovered_alias),
    ] {
        assert!(!output.is_error, "{}", output.text);
        let sections = split_sections(&output.text, 5);
        assert!(!via_alias.is_error, "{}", via_alias.text);
        for section in [sections[0], sections[1], &via_alias.text] {
            assert_eq!(section.contains("[incomplete scan:"), blocked, "{section}");
            assert!(!section.contains("hidden.rs"), "{section}");
            assert_eq!(section.contains("visible.rs"), !blocked, "{section}");
        }
        assert!(sections[2].contains("free.rs") && !sections[2].contains("[partial]"));
        for section in &sections[3..] {
            assert!(section.contains("hidden.rs"), "{section}");
        }
    }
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
                { "type": "text", "pattern": "FALLBACK_NEEDLE", "output_mode": "files_with_matches" }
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
        ToolRuntimeConfig::default(),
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
        ("cold", ToolRuntimeConfig::default()),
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
                    { "type": "text", "pattern": "LOCK_NEEDLE", "output_mode": "files_with_matches" },
                    { "type": "regex", "pattern": "LOCK_NEEDLE", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "*.json", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "include_ignored": true, "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "*.lock", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "Cargo.lock", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "LOCK_NEEDLE", "glob": "pnpm-lock.yaml", "output_mode": "files_with_matches" },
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

        // `include_ignored: true` includes all lockfiles.
        for expected in [
            "src/app.rs",
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
        ] {
            assert!(
                secs[3].contains(expected),
                "{mode} include_ignored missed {expected}:\n{}",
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
async fn minified_and_sourcemap_skipped_by_default_across_cold_fused_and_hot_index() {
    let ws = TempWorkspace::new("minified-map-skip");
    ws.write_file("src/app.js", "const NOISE_NEEDLE = 'src';\n");
    ws.write_file("assets/app.min.js", "const NOISE_NEEDLE='minjs';\n");
    ws.write_file("assets/style.min.css", "/* NOISE_NEEDLE */\n");
    ws.write_file("assets/bundle.min.mjs", "export const x='NOISE_NEEDLE';\n");
    ws.write_file("assets/lib.min.cjs", "exports.x='NOISE_NEEDLE';\n");
    ws.write_file(
        "assets/app.js.map",
        "{\"sourcesContent\":[\"NOISE_NEEDLE\"]}\n",
    );
    ws.write_file(
        "assets/app.min.js.map",
        "{\"sourcesContent\":[\"NOISE_NEEDLE\"]}\n",
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    for (mode, cfg) in [
        ("cold", ToolRuntimeConfig::default()),
        ("hot", hot_config()),
    ] {
        // Single-query text search exercises non-fused cold (`discover.rs`) and hot index (`indexed.rs`).
        let single = run_batch_search(
            json!({
                "queries": [{ "type": "text", "pattern": "NOISE_NEEDLE" }]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!single.is_error, "{mode} single error: {}", single.text);
        assert!(
            single.text.contains("src/app.js"),
            "{mode} single missing src/app.js:\n{}",
            single.text
        );
        for excluded in [
            "app.min.js",
            "style.min.css",
            "bundle.min.mjs",
            "lib.min.cjs",
            "app.js.map",
            "app.min.js.map",
        ] {
            assert!(
                !single.text.contains(excluded),
                "{mode} single leaked {excluded}:\n{}",
                single.text
            );
        }
        assert!(
            !single.text.contains("[incomplete scan:") && !single.text.contains("skipped"),
            "{mode} single must not report incomplete scan:\n{}",
            single.text
        );

        let batch = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": "NOISE_NEEDLE", "output_mode": "files_with_matches" },
                    { "type": "regex", "pattern": "NOISE_NEEDLE", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "file_type": "js", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "glob": "*.js", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "include_ignored": true, "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "glob": "*.min.js", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "glob": "*.map", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "glob": "*.{ts,map}", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "file_type": "map", "output_mode": "files_with_matches" },
                    { "type": "text", "pattern": "NOISE_NEEDLE", "path": "assets/app.min.js" },
                    { "type": "glob", "pattern": "**/*" }
                ]
            }),
            &ws.root,
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!batch.is_error, "{mode} batch error: {}", batch.text);
        let secs = split_sections(&batch.text, 11);

        // 0-3: default text/regex, `file_type: "js"`, and generic `glob: "*.js"` all skip minified/maps.
        for (label, s) in [
            ("text", secs[0]),
            ("regex", secs[1]),
            ("file_type js", secs[2]),
            ("glob *.js", secs[3]),
        ] {
            assert!(s.contains("src/app.js"), "{mode} {label}:\n{s}");
            for excluded in [
                "app.min.js",
                "style.min.css",
                "bundle.min.mjs",
                "lib.min.cjs",
                "app.js.map",
                "app.min.js.map",
            ] {
                assert!(
                    !s.contains(excluded),
                    "{mode} {label} leaked {excluded}:\n{s}"
                );
            }
        }

        // 4: `include_ignored: true` includes everything.
        for expected in [
            "src/app.js",
            "assets/app.min.js",
            "assets/style.min.css",
            "assets/bundle.min.mjs",
            "assets/lib.min.cjs",
            "assets/app.js.map",
            "assets/app.min.js.map",
        ] {
            assert!(
                secs[4].contains(expected),
                "{mode} include_ignored missed {expected}:\n{}",
                secs[4]
            );
        }

        // 5: `glob: "*.min.js"` matches `app.min.js` (and excludes maps).
        assert!(
            secs[5].contains("assets/app.min.js") && !secs[5].contains("app.min.js.map"),
            "{mode} glob *.min.js:\n{}",
            secs[5]
        );

        // 6-8: `glob: "*.map"`, `glob: "*.{ts,map}"`, and `file_type: "map"` opt into sourcemaps.
        for (label, s) in [
            ("glob *.map", secs[6]),
            ("glob *.{ts,map}", secs[7]),
            ("file_type map", secs[8]),
        ] {
            assert!(
                s.contains("assets/app.js.map") && s.contains("assets/app.min.js.map"),
                "{mode} {label} missed maps:\n{s}"
            );
        }

        // 9: Direct single-file `path` always searches `app.min.js`.
        assert!(
            secs[9].contains("assets/app.min.js") && secs[9].contains("NOISE_NEEDLE"),
            "{mode} single-file path:\n{}",
            secs[9]
        );

        // 10: `type: "glob"` never skips minified or map files.
        for expected in [
            "assets/app.min.js",
            "assets/app.js.map",
            "assets/app.min.js.map",
        ] {
            assert!(
                secs[10].contains(expected),
                "{mode} type=glob missed {expected}:\n{}",
                secs[10]
            );
        }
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
        ("cold", ToolRuntimeConfig::default()),
        ("hot", hot_config()),
    ] {
        let out = run_batch_search(
            json!({
                "queries": [
                    { "type": "glob", "pattern": "*readme*" },
                    { "type": "glob", "pattern": "*readme*", "case_sensitive": true },
                    { "type": "glob", "pattern": "**/*.rs" },
                    { "type": "glob", "pattern": "**/*.rs", "case_sensitive": true },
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
            "{mode} explicit case_sensitive:true must stay strict:\n{}",
            secs[1]
        );
        assert!(
            secs[2].contains("src/Main.RS"),
            "{mode} default glob **/*.rs should match uppercase extension:\n{}",
            secs[2]
        );
        assert!(
            secs[3].contains("(no files matched)"),
            "{mode} explicit case_sensitive:true **/*.rs must not match .RS:\n{}",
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
        ToolRuntimeConfig::default(),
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
        ToolRuntimeConfig::default(),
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

    for bad in ["C:foo", "\\foo", "/foo/bar"] {
        let bad_path = run_batch_search(
            json!({
                "queries": [
                    { "type": "text", "pattern": "OK", "path": bad }
                ]
            }),
            &ws.root,
            ToolRuntimeConfig::default(),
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
            ToolRuntimeConfig::default(),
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

#[tokio::test]
async fn explicit_default_directory_overrides_match_cold_and_indexed_search() {
    let ws = TempWorkspace::new("whitelisted-default");
    ws.write_file(".ignore", "!vendor/\n!target/\n");
    ws.write_file(".antigravityignore", "!/build/\nvendor/skip.rs\n");
    for path in [
        "vendor/a.rs",
        "vendor/skip.rs",
        "build/b.rs",
        "nested/build/c.rs",
        "target/d.rs",
        "dist/e.rs",
    ] {
        ws.write_file(path, "fn included_marker() {}\n");
    }
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let query = json!({"queries":[{"type":"text", "pattern":"included_marker"}]});
    for resident in [None, Some(engine)] {
        let cfg = ToolRuntimeConfig::default().with_workspace_engine(resident);
        let out = run_batch_search(query.clone(), &ws.root, cfg, Arc::new(NoopAstAnalyzer)).await;
        assert!(
            out.text.contains("vendor/a.rs") && out.text.contains("build/b.rs"),
            "{}",
            out.text
        );
        for excluded in ["skip.rs", "c.rs", "d.rs", "e.rs"] {
            assert!(!out.text.contains(excluded), "{}", out.text);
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
    let fresh_hot = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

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
        ToolRuntimeConfig::default(),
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
            { "type": "text", "pattern": "M_NDL", "max_results": 50 },
            { "type": "text", "pattern": "M_NDL", "max_results": 120 },
            { "type": "text", "pattern": "M_NDL", "multiline": true },
            { "type": "text", "pattern": "M_NDL", "exclude_comments": true }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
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
        "q1 (max_results=40):\n{}",
        cold_secs[0]
    );
    assert!(
        cold_secs[1].contains("truncated at 50 matches; 2 files total (1 omitted)")
            && !cold_secs[1].contains("per-file cap"),
        "q2 (max_results=50):\n{}",
        cold_secs[1]
    );
    assert!(
        cold_secs[2].contains("truncated at 101 matches")
            && cold_secs[2].contains("per-file cap (100) reached in: f_0000.rs"),
        "q3 (max_results=120):\n{}",
        cold_secs[2]
    );
    assert!(
        cold_secs[4].contains("1+ files total"),
        "q5 (exclude_comments AST early truncation):\n{}",
        cold_secs[4]
    );

    // >2,000 non-matching files after a single >max_results file: cold shifts into bounded probe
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
            { "type": "text", "pattern": "xy", "max_results": 40 }
        ]
    });
    let probe_cold = run_batch_search(
        probe_payload.clone(),
        &probe_ws.root,
        ToolRuntimeConfig::default(),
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
            { "type": "text", "pattern": "SEL_NEEDLE", "glob": "*.rs", "enclosing_role": "ref", "output_mode": "count" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "*.{toml,lock}" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "{Cargo.lock,package-lock.json}" },
            { "type": "text", "pattern": "BRACE_LOCK_NEEDLE", "glob": "*.{toml,yaml}" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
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
            { "type": "text", "pattern": "M_CAP", "multiline": true, "max_results": 120 },
            { "type": "text", "pattern": "M_CAP", "multiline": true, "max_results": 120, "exclude_comments": true }
        ]
    });

    let cold = run_batch_search(
        dir_payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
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
                { "type": "text", "pattern": "M_CAP", "path": "f_0000.rs", "multiline": true, "max_results": 120 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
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
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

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
            { "type": "glob", "pattern": "**/*", "output_mode": "count" },
            { "type": "glob", "pattern": "**/*", "output_mode": "summary" }
        ]
    });
    let cold_summary = run_batch_search(
        summary_args.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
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

#[tokio::test]
async fn indexed_search_discloses_walk_blind_spots_like_cold_scan() {
    use crate::ast::ast_filter::AstCaches;
    use crate::parse::types::QueryBudget;
    use crate::scan::indexed::{
        IndexedTextSearchParams, try_run_indexed_glob, try_run_indexed_text_or_regex,
    };
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    struct DenyDirListGuard {
        dir: PathBuf,
    }
    impl Drop for DenyDirListGuard {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(&self.dir)
                .args(["/remove:d", "*S-1-1-0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    let ws = TempWorkspace::new("indexed-walk-blind-spots");
    ws.write_file("src/visible.rs", "pub fn visible_blindspot_marker() {}\n");
    ws.write_file(
        "blocked_dir/hidden.rs",
        "pub fn hidden_blindspot_marker() {}\n",
    );
    let blocked_dir = ws.root.join("blocked_dir");

    let guard = DenyDirListGuard {
        dir: blocked_dir.clone(),
    };
    let status = Command::new("icacls")
        .arg(&blocked_dir)
        .args(["/deny", "*S-1-1-0:(RD)"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("invoke icacls to deny directory listing");
    assert!(status.success(), "icacls /deny failed: {status}");
    assert!(
        std::fs::read_dir(&blocked_dir).is_err(),
        "blocked_dir must reject read_dir after icacls /deny *S-1-1-0:(RD)"
    );

    static BLINDSPOT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = BLINDSPOT_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "visible_blindspot_marker" },
            { "type": "text", "pattern": "ABSENT_BLINDSPOT_TOKEN" },
            { "type": "regex", "pattern": "visible_blindspot_\\w+" },
            { "type": "glob", "pattern": "**/*.rs" },
            { "type": "glob", "pattern": "**/*.rs", "output_mode": "count" },
            { "type": "glob", "pattern": "**/*.rs", "output_mode": "summary" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_cfg, Arc::clone(&analyzer)).await;

    assert!(!cold.is_error, "cold error: {}", cold.text);
    assert!(!hot.is_error, "hot error: {}", hot.text);
    assert_eq!(
        hot.text, cold.text,
        "hot indexed search must match cold disk blind-spot disclosure"
    );

    let repo = engine
        .get_tracked_repo(&ws.root)
        .expect("workspace must be tracked by hot index");
    {
        let st = repo.read_state();
        assert_eq!(
            st.unreachable_dirs, 1,
            "expected 1 unreachable dir in RepoState"
        );
        assert_eq!(
            st.unreachable_dir_samples,
            vec!["blocked_dir/ (EACCES)".to_string()]
        );
    }

    let budget = QueryBudget::from_timeout_secs(10);
    let caches = AstCaches::with_workspace_engine(Some(engine));
    let q_hit = SearchQuery::new(SearchQueryType::Text, "visible_blindspot_marker");
    let (res_hit, _, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
        query: &q_hit,
        search_root: &ws.root,
        base_cwd: &ws.root,
        budget: &budget,
        ast_analyzer: analyzer.as_ref(),
        ast_caches: &caches,
        engine,
        pre_synced_repo: Some(&repo),
        pre_sub_prefix: Some(""),
        shared_revs: None,
    })
    .expect("indexed text hit must serve from hot index")
    .expect("indexed text hit ok");
    assert_eq!(res_hit.skip_notes.unreachable_dirs, 1);
    assert_eq!(
        res_hit.skip_notes.unreachable_dir_samples,
        vec!["blocked_dir/ (EACCES)".to_string()]
    );

    let q_miss = SearchQuery::new(SearchQueryType::Text, "ABSENT_BLINDSPOT_TOKEN");
    let (res_miss, _, _) = try_run_indexed_text_or_regex(&IndexedTextSearchParams {
        query: &q_miss,
        search_root: &ws.root,
        base_cwd: &ws.root,
        budget: &budget,
        ast_analyzer: analyzer.as_ref(),
        ast_caches: &caches,
        engine,
        pre_synced_repo: Some(&repo),
        pre_sub_prefix: Some(""),
        shared_revs: None,
    })
    .expect("indexed text miss must serve from hot index")
    .expect("indexed text miss ok");
    assert_eq!(res_miss.skip_notes.unreachable_dirs, 1);

    let q_glob = SearchQuery::new(SearchQueryType::Glob, "**/*.rs");
    let glob_out = try_run_indexed_glob(
        &q_glob,
        &ws.root,
        &ws.root,
        &budget,
        engine,
        Some(&repo),
        Some(""),
    )
    .expect("indexed glob must serve from hot index")
    .expect("indexed glob ok")
    .text;
    assert!(
        glob_out.starts_with(
            "[incomplete scan: 1 unreachable dir (blind spot); matches are a lower bound]\n"
        ),
        "indexed glob missing top incomplete banner:\n{glob_out}"
    );

    let expected_banner =
        "[incomplete scan: 1 unreachable dir (blind spot); matches are a lower bound]";
    let expected_note = "[note: 1 unreachable directory (not entered — coverage blind spot): blocked_dir/ (EACCES)]";
    let secs = split_sections(&hot.text, 6);
    for (idx, sec) in secs.iter().enumerate() {
        assert!(
            sec.contains(expected_banner),
            "section {idx} missing incomplete banner:\n{sec}"
        );
    }
    for (idx, sec) in secs[..3].iter().enumerate() {
        assert!(
            sec.contains(expected_note),
            "text/regex section {idx} missing unreachable dir note:\n{sec}"
        );
    }
    for (idx, sec) in secs[3..].iter().enumerate() {
        assert!(
            !sec.contains("[note:"),
            "glob section {} must not duplicate tail note:\n{sec}",
            idx + 3
        );
    }
    assert!(secs[0].contains("src/visible.rs"), "q1:\n{}", secs[0]);
    assert!(secs[1].contains("(no matches)"), "q2:\n{}", secs[1]);
    assert!(secs[2].contains("src/visible.rs"), "q3:\n{}", secs[2]);
    assert!(secs[3].contains("src/visible.rs"), "q4:\n{}", secs[3]);

    // Excluding the blocked directory via `!blocked_dir/` or limiting `max_depth: 1` must fall
    // back to cold scan and report zero blind spots (matching cold disk pruning).
    let pruned_payload = json!({
        "queries": [
            { "type": "text", "pattern": "visible_blindspot_marker", "glob": "!blocked_dir/" },
            { "type": "glob", "pattern": "src/**/*.rs,!blocked_dir/" },
            { "type": "text", "pattern": "visible_blindspot_marker", "max_depth": 1 }
        ]
    });
    let pruned_cold = run_batch_search(
        pruned_payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let pruned_hot =
        run_batch_search(pruned_payload, &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    assert_eq!(
        pruned_hot.text, pruned_cold.text,
        "pruned/max_depth hot search must match cold scan blind-spot disclosure"
    );
    assert!(
        !pruned_hot.text.contains("[incomplete scan:"),
        "pruned/max_depth search must not over-report unreachable dir:\n{}",
        pruned_hot.text
    );

    // Content mode with `[incomplete scan: ...]` under a tight multi-query floor budget must
    // still preserve the full incomplete-scan banner without truncation slicing through it.
    let tight_payload = json!({
        "max_chars": 500,
        "queries": [
            { "type": "text", "pattern": "visible_blindspot_marker" },
            { "type": "glob", "pattern": "**/*" },
            { "type": "glob", "pattern": "**/*" },
            { "type": "glob", "pattern": "**/*" }
        ]
    });
    let tight_hot = run_batch_search(tight_payload, &ws.root, hot_cfg, analyzer).await;
    assert!(!tight_hot.is_error, "tight err: {}", tight_hot.text);
    assert!(
        tight_hot.text.contains(expected_banner),
        "tight multi-query content search truncated incomplete banner:\n{}",
        tight_hot.text
    );

    drop(guard);
}

#[tokio::test]
async fn indexed_utf8_search_skips_bomless_utf16_like_cold_scan() {
    use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
    use agyrs_core::workspace::IndexedDecodeKind;

    let ws = TempWorkspace::new("indexed-utf8-bomless-utf16");
    ws.write_file("src/utf8.txt", "UTF16_BOMLESS_PARITY_TOKEN utf8\n");
    ws.write_bytes(
        "src/utf16le_bom.txt",
        &encode_text_buffer(
            "UTF16_BOMLESS_PARITY_TOKEN bom_le\n",
            DetectedEncoding::Utf16Le,
            true,
        ),
    );
    ws.write_bytes(
        "src/utf16be_bom.txt",
        &encode_text_buffer(
            "UTF16_BOMLESS_PARITY_TOKEN bom_be\n",
            DetectedEncoding::Utf16Be,
            true,
        ),
    );
    ws.write_bytes(
        "src/utf16le_bomless.txt",
        &encode_text_buffer(
            "UTF16_BOMLESS_PARITY_TOKEN bomless_le\n",
            DetectedEncoding::Utf16Le,
            false,
        ),
    );
    ws.write_bytes(
        "src/utf16be_bomless.txt",
        &encode_text_buffer(
            "UTF16_BOMLESS_PARITY_TOKEN bomless_be\n",
            DetectedEncoding::Utf16Be,
            false,
        ),
    );

    static BOMLESS_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = BOMLESS_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let payload = json!({
        "queries": [
            { "type": "text", "pattern": "UTF16_BOMLESS_PARITY_TOKEN", "encoding": "utf-8", "output_mode": "files_with_matches" },
            { "type": "text", "pattern": "UTF16_BOMLESS_PARITY_TOKEN", "encoding": "auto", "output_mode": "files_with_matches" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_cfg, analyzer).await;

    assert!(!cold.is_error, "cold error: {}", cold.text);
    assert!(!hot.is_error, "hot error: {}", hot.text);
    assert_eq!(
        hot.text, cold.text,
        "hot indexed utf-8/auto search must match cold disk on BOM-less UTF-16"
    );

    let secs = split_sections(&hot.text, 2);
    let q_utf8 = secs[0];
    let q_auto = secs[1];

    for expected in ["utf8.txt", "utf16le_bom.txt", "utf16be_bom.txt"] {
        assert!(
            q_utf8.contains(expected),
            "utf-8 query missed {expected}:\n{q_utf8}"
        );
    }
    for skipped in ["utf16le_bomless.txt", "utf16be_bomless.txt"] {
        assert!(
            !q_utf8.contains(skipped),
            "utf-8 query must skip BOM-less UTF-16 {skipped}:\n{q_utf8}"
        );
    }
    assert!(
        !q_utf8.contains("[incomplete scan:") && !q_utf8.contains("non-UTF-8"),
        "BOM-less UTF-16 under utf-8 must be treated as binary skip without encoding-skip noise:\n{q_utf8}"
    );

    for expected in [
        "utf8.txt",
        "utf16le_bom.txt",
        "utf16be_bom.txt",
        "utf16le_bomless.txt",
        "utf16be_bomless.txt",
    ] {
        assert!(
            q_auto.contains(expected),
            "auto query missed {expected}:\n{q_auto}"
        );
    }

    let repo = engine
        .get_tracked_repo(&ws.root)
        .expect("workspace tracked by hot index");
    let st = repo.read_state();
    assert_eq!(
        st.files[st.path_to_idx["src/utf16le_bom.txt"]].decode_kind,
        IndexedDecodeKind::Utf16Bom
    );
    assert_eq!(
        st.files[st.path_to_idx["src/utf16be_bom.txt"]].decode_kind,
        IndexedDecodeKind::Utf16Bom
    );
    let idx_le_bomless = st.path_to_idx["src/utf16le_bomless.txt"];
    let idx_be_bomless = st.path_to_idx["src/utf16be_bomless.txt"];
    assert_eq!(
        st.files[idx_le_bomless].decode_kind,
        IndexedDecodeKind::Utf16Bomless
    );
    assert_eq!(
        st.files[idx_be_bomless].decode_kind,
        IndexedDecodeKind::Utf16Bomless
    );
    assert!(st.non_utf8_auto_indices.contains(&idx_le_bomless));
    assert!(st.non_utf8_auto_indices.contains(&idx_be_bomless));
}

#[tokio::test]
async fn warm_glob_sort_by_mtime_scans_past_2000_entries_for_newest_file() {
    let ws = TempWorkspace::new("warm-glob-mtime-2k");
    let src_a = ws.root.join("src_a");
    std::fs::create_dir_all(&src_a).expect("create src_a");
    for i in 0..2_050 {
        std::fs::write(src_a.join(format!("f_{i:04}.txt")), "old\n").expect("write old file");
    }
    std::thread::sleep(std::time::Duration::from_millis(35));
    ws.write_file("zzz/newest.txt", "brand new\n");

    static MTIME_2K_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = MTIME_2K_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*.txt", "sort_by": "mtime", "max_results": 5 }
            ]
        }),
        &ws.root,
        hot_cfg,
        analyzer,
    )
    .await;

    assert!(!out.is_error, "warm glob mtime failed:\n{}", out.text);
    let body_lines: Vec<&str> = out.text.lines().skip(1).collect();
    assert_eq!(
        body_lines.first().copied(),
        Some("zzz/newest.txt"),
        "newest file past 2,000 lexicographical entries must rank first:\n{}",
        out.text
    );
    assert!(
        out.text.contains("truncated at 5 of 2051 files"),
        "expected exact total 2051 files without 2000+ cap:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("mtime ordering is partial"),
        "warm mtime glob should not claim partial ordering:\n{}",
        out.text
    );
}

#[tokio::test]
async fn makefile_types_match_on_disk_and_in_index() {
    use crate::ast::AstCaches;
    use crate::parse::parse_single_query;
    use crate::parse::types::QueryBudget;
    use crate::runner::execute_indexed_batch;

    let ws = TempWorkspace::new("makefile-types");
    let make_files = [
        "GNUmakefile",
        "Makefile",
        "Makefile.map",
        "Makefile.rs",
        "defs.mk",
        "rules.mak",
        "src/GNUMAKEFILE",
        "src/MakeFile.Debug",
        "src/Makefile.min.js",
        "src/Makefile.编译",
        "src/defs.MK",
        "src/makefile",
        "src/rules.MAK",
    ];
    for path in make_files.into_iter().chain([
        "main.rs",
        "other.make",
        "other.makefile",
        "other/Ma\u{212a}efile",
        "other/rules.m\u{212a}",
    ]) {
        ws.write_file(path, "marker\n");
    }
    let engine = WorkspaceEngine::new_default();
    for (kind, expected) in [
        ("make", make_files.as_slice()),
        ("makefile", make_files.as_slice()),
        ("mk", &["defs.mk", "src/defs.MK"]),
        ("mak", &["rules.mak", "src/rules.MAK"]),
        ("rs", &["main.rs"]),
    ] {
        let raw = json!({
            "type": "text", "pattern": "marker", "file_type": kind, "output_mode": "files_with_matches"
        });
        let disk = run_batch_search(
            json!({ "queries": [raw] }),
            &ws.root,
            ToolRuntimeConfig::default(),
            Arc::new(NoopAstAnalyzer),
        )
        .await;
        assert!(!disk.is_error, "{}", disk.text);

        let query = parse_single_query(raw.as_object().unwrap()).unwrap();
        let candidate = (
            0,
            String::new(),
            query,
            ws.root.clone(),
            ws.root.metadata().unwrap(),
        );
        let (sections, fallbacks) = execute_indexed_batch(
            vec![candidate],
            &ws.root,
            &QueryBudget::from_timeout_secs(10),
            &NoopAstAnalyzer,
            &AstCaches::new(),
            &engine,
        );
        assert!(fallbacks.is_empty(), "{kind} fell back to disk");
        let indexed = &sections[0].1;
        assert!(!indexed.is_error, "{}", indexed.text);
        for result in [&disk.text, &indexed.text] {
            let paths: Vec<_> = result.lines().skip(1).collect();
            assert_eq!(paths, expected, "{kind}: {result}");
        }
    }
}

#[tokio::test]
async fn filtered_cold_batch_loads_only_its_subtrees_and_types_then_extends_coverage() {
    use agyrs_core::workspace::IndexedDecodeKind;

    let ws = TempWorkspace::new("filtered-content-coverage");
    std::fs::create_dir(ws.root.join(".git")).unwrap();
    ws.write_file("src/a.RS", "marker rust\n");
    ws.write_file("src/b.py", "marker python\n");
    ws.write_file("src/c.md", "marker markdown\n");
    ws.write_file("elsewhere/d.rs", "marker outside src\n");
    ws.write_file("scripts/e.py", "marker script\n");

    let cfg = hot_config();
    let root = ws.root.as_path();
    let run_pair = |queries: serde_json::Value| async move {
        let request = json!({"queries": queries});
        let output = run_batch_search(request.clone(), root, cfg, Arc::new(NoopAstAnalyzer)).await;
        let disk = run_batch_search(
            request,
            root,
            ToolRuntimeConfig::default(),
            Arc::new(NoopAstAnalyzer),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, disk.text);
    };
    let scope = json!([
        { "type": "text", "pattern": "marker", "file_type": "rust", "path": "src" },
        { "type": "regex", "pattern": "mark.r", "file_type": "py", "path": "scripts" }
    ]);
    run_pair(scope.clone()).await;
    let engine = cfg.workspace_engine.unwrap();
    let repo = engine.get_tracked_repo(&ws.root).unwrap();
    let retained = {
        let state = repo.read_state();
        assert!(!state.content_loaded);
        for p in ["src/b.py", "src/c.md", "elsewhere/d.rs"] {
            assert_eq!(
                state.files[state.path_to_idx[p]].decode_kind,
                IndexedDecodeKind::Unloaded
            );
        }
        assert!(
            state.files[state.path_to_idx["scripts/e.py"]]
                .text
                .is_some()
        );
        Arc::clone(
            state.files[state.path_to_idx["src/a.RS"]]
                .text
                .as_ref()
                .unwrap(),
        )
    };
    run_pair(scope.clone()).await;
    run_pair(json!([{ "type": "text", "pattern": "marker", "file_type": ".RS", "path": "src" }]))
        .await;
    assert!(!repo.read_state().content_loaded);
    let changed = ws.write_file("scripts/e.py", "different\n");
    repo.apply_write_through(&[changed]);
    run_pair(scope).await;
    assert!(!repo.read_state().content_loaded);

    run_pair(
        json!([{ "type": "text", "pattern": "marker", "path": "elsewhere", "file_type": "rs" }]),
    )
    .await;
    {
        let state = repo.read_state();
        assert!(state.covers_search_content("elsewhere", Some("rs")));
        assert!(!state.content_loaded);
        assert_eq!(
            state.files[state.path_to_idx["src/c.md"]].decode_kind,
            IndexedDecodeKind::Unloaded
        );
    }

    run_pair(json!([{ "type": "text", "pattern": "marker" }])).await;
    {
        let state = repo.read_state();
        assert!(state.content_loaded);
        assert!(Arc::ptr_eq(
            &retained,
            state.files[state.path_to_idx["src/a.RS"]]
                .text
                .as_ref()
                .unwrap()
        ));
    }
    repo.evict_content();
    assert!(!repo.read_state().covers_search_content("src", Some("rust")));

    // A catalog-only initialization must take the same filtered path on the next content load.
    run_pair(json!([{ "type": "glob", "pattern": "*.rs" }])).await;
    run_pair(json!([{ "type": "text", "pattern": "marker", "file_type": "rs" }])).await;
    let state = repo.read_state();
    assert!(!state.content_loaded);
    assert_eq!(
        state.files[state.path_to_idx["src/c.md"]].decode_kind,
        IndexedDecodeKind::Unloaded
    );
}

fn short_leaf(root: &Path, name: &str) -> Option<String> {
    let out = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", &format!("for %I in ({name}) do @echo %~snxI")])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success());
    let alias = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    (alias.contains('~') && !alias.eq_ignore_ascii_case(name) && root.join(&alias).is_dir())
        .then_some(alias)
}

#[tokio::test]
async fn windows_short_search_root_keeps_long_glob_includes_and_excludes() {
    let ws = TempWorkspace::new("win-short-search");
    ws.write_file(
        "agyrs-search/Cargo.toml",
        "[package]\nname = \"agyrs-search\"\n",
    );
    // Some volumes have stopped creating short names but existing checkouts
    // still have them. Use the crate's own manifest as a read-only fallback.
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let Some((root, short)) = [ws.root.as_path(), crates]
        .into_iter()
        .find_map(|root| short_leaf(root, "agyrs-search").map(|alias| (root, alias)))
    else {
        eprintln!("[SKIP] no Windows 8.3 alias for the fixture or checkout");
        return;
    };
    let file = "agyrs-search/Cargo.toml";
    let pattern = "name = \"agyrs-search\"";
    for cfg in [ToolRuntimeConfig::default(), hot_config()] {
        let result = run_batch_search(
            json!({"queries":[
                {"type":"text","path":short,"pattern":pattern,"glob":file,"output_mode":"count"},
                {"type":"text","path":short,"pattern":pattern,"glob":format!("!{file}"),"output_mode":"count"},
                {"type":"glob","path":short,"pattern":file},
                {"type":"text","path":format!("{short}/Cargo.toml"),"pattern":pattern,"glob":file,"output_mode":"count"},
            ]}),
            root,
            cfg,
            Arc::new(NoopAstAnalyzer),
        ).await;
        assert!(!result.is_error, "{}", result.text);
        let sections = split_sections(&result.text, 4);
        for i in [0, 3] {
            assert!(
                sections[i].contains("agyrs-search/Cargo.toml: 1 matching lines"),
                "{}",
                result.text
            );
        }
        assert!(sections[1].contains("(no matches)"), "{}", result.text);
        assert!(
            sections[2].lines().skip(1).any(|line| line == file),
            "{}",
            result.text
        );
    }
}

#[tokio::test]
async fn tilde_junction_keeps_its_own_search_prefix_and_ignore_rules() {
    let ws = TempWorkspace::new("tilde-junction");
    ws.write_file("real/keep.rs", "fn reachable() {}\n");
    ws.write_file("real/skip.rs", "fn hidden_by_alias() {}\n");
    ws.write_file(".ignore", "/local~junction/skip.rs\n");
    let name = "local~junction";
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(ws.root.join(name))
            .arg(ws.root.join("real"))
            .status()
            .unwrap()
            .success()
    );
    let alias = short_leaf(&ws.root, name);
    for path in std::iter::once(name).chain(alias.as_deref()) {
        for cfg in [ToolRuntimeConfig::default(), hot_config()] {
            let result = run_batch_search(
                json!({"queries":[
                    {"type":"text","path":path,"pattern":"fn "},
                    {"type":"text","path":path,"pattern":"reachable","glob":"local~junction/keep.rs"}
                ]}),
                &ws.root,
                cfg,
                Arc::new(NoopAstAnalyzer),
            ).await;
            assert!(!result.is_error, "{}", result.text);
            for section in split_sections(&result.text, 2) {
                assert!(
                    section
                        .lines()
                        .skip(1)
                        .any(|line| line.contains("local~junction/keep.rs")),
                    "{}",
                    result.text
                );
            }
            assert!(!result.text.contains("skip.rs"), "{}", result.text);
        }
    }
}

#[tokio::test]
async fn windows_hot_index_aligns_mismatched_sub_prefix_casing_and_keeps_search_scopes_consistent()
{
    let ws = TempWorkspace::new("win-case-subprefix");
    ws.write_file(
        "crates/core/lib.rs",
        "pub fn win_case_sentinel() -> usize {\n    42\n}\n",
    );
    ws.write_file("other/unrelated.rs", "pub fn untouched() {}\n");

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let repo = engine.get_or_create_repo(&ws.root);
    // Warm catalog-only state first so `state.dirs` holds
    // the exact indexed casing `crates/core` before any content is loaded.
    repo.sync_if_needed(false);
    assert!(
        !repo.read_state().content_loaded,
        "catalog-only prewarm must leave content unloaded"
    );

    // 1) Text query passing mismatched casing `"Crates/Core"` must still hit hot index and
    // record exact `"crates/core"` into `search_scopes`.
    let out_text = run_batch_search(
        json!({
            "queries": [{
                "type": "text",
                "path": "Crates/Core",
                "pattern": "win_case_sentinel",
                "file_type": "rs"
            }]
        }),
        &ws.root,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out_text.is_error, "{}", out_text.text);
    assert!(
        out_text.text.contains("win_case_sentinel") && out_text.text.contains("lib.rs"),
        "expected match in Crates/Core:\n{}",
        out_text.text
    );

    let gen_after_first = {
        let state = repo.read_state();
        assert!(
            state.covers_search_content("crates/core", Some("rs")),
            "search_scopes must record exact indexed casing `crates/core`"
        );
        assert!(
            !state.covers_search_content("Crates/Core", Some("rs")),
            "search_scopes must NOT store unaligned `Crates/Core`"
        );
        assert!(
            state.files[state.path_to_idx["crates/core/lib.rs"]]
                .text
                .is_some(),
            "crates/core/lib.rs must be loaded into hot index"
        );
        assert_eq!(
            state.files[state.path_to_idx["other/unrelated.rs"]].decode_kind,
            IndexedDecodeKind::Unloaded,
            "unrelated subdir must remain unloaded under scoped warm load"
        );
        state.content_generation
    };

    // 2) Glob and repeat text queries with different casing `"Crates/CORE"` must hit the same
    // warmed hot index without reloading content.
    let out_glob_and_repeat = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "path": "Crates/CORE", "pattern": "*.rs" },
                { "type": "text", "path": "CRATES/core", "pattern": "win_case_sentinel", "file_type": "rs" }
            ]
        }),
        &ws.root,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(
        !out_glob_and_repeat.is_error,
        "{}",
        out_glob_and_repeat.text
    );
    let sections = split_sections(&out_glob_and_repeat.text, 2);
    assert!(sections[0].contains("lib.rs"), "{}", sections[0]);
    assert!(sections[1].contains("win_case_sentinel"), "{}", sections[1]);
    assert_eq!(
        repo.read_state().content_generation,
        gen_after_first,
        "repeat mismatched-case queries must reuse hot index without content reload"
    );
}

#[tokio::test]
async fn external_junction_subdir_uses_index_while_in_repo_junction_falls_back_to_disk() {
    use std::os::windows::fs::OpenOptionsExt;

    struct WatcherGuard(Arc<agyrs_core::workspace::RepoHandle>);
    impl Drop for WatcherGuard {
        fn drop(&mut self) {
            self.0.stop_watcher();
        }
    }

    // The resident watcher is intentionally disabled under TEMP.
    let root = std::env::current_exe()
        .unwrap()
        .with_file_name(format!("agyrs-search-alias-subdir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    let ws = TempWorkspace {
        root: agyrs_core::paths::canonicalize_best_effort(&root),
    };
    std::fs::create_dir(ws.root.join(".git")).unwrap();

    // External junction: alias -> ws.root
    let alias_parent = TempWorkspace::new("alias-subdir-parent");
    let alias = alias_parent.root.join("workspace");
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&ws.root)
            .status()
            .unwrap()
            .success()
    );

    ws.write_file(".ignore", "/in_repo_link/skip.rs\n");
    ws.write_file("other/.ignore", "keep.rs\n");
    ws.write_file("pkg/src/hidden.rs", "fn alias_subdir_marker() {}\n");
    ws.write_file("pkg/src/visible.rs", "fn alias_subdir_marker() {}\n");
    ws.write_file("other/target_dir/skip.rs", "fn link_marker_hidden() {}\n");
    ws.write_file("other/target_dir/keep.rs", "fn link_marker_visible() {}\n");
    let rules = ws.write_file("pkg/.gitignore", "hidden.rs\n");

    // In-repo junction: ws.root/in_repo_link -> ws.root/other/target_dir
    let in_repo_link = ws.root.join("in_repo_link");
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&in_repo_link)
            .arg(ws.root.join("other").join("target_dir"))
            .status()
            .unwrap()
            .success()
    );

    let alias_pkg = alias.join("pkg");
    let alias_in_repo_link = alias.join("in_repo_link");
    let flipped_root = {
        let s = ws.root.to_string_lossy();
        let mut chars = s.chars();
        if let Some(first) = chars.next() {
            let toggled = if first.is_ascii_uppercase() {
                first.to_ascii_lowercase()
            } else {
                first.to_ascii_uppercase()
            };
            std::path::PathBuf::from(format!("{toggled}{}", chars.as_str()))
        } else {
            ws.root.clone()
        }
    };
    assert_eq!(
        crate::scan::indexed_glob::eligible_repo_sub_prefix(
            &flipped_root,
            &alias_pkg.join("src"),
            &alias_pkg,
        )
        .as_deref(),
        Some("pkg/src")
    );
    assert_eq!(
        crate::scan::indexed_glob::eligible_repo_sub_prefix(&flipped_root, &alias_pkg, &alias_pkg)
            .as_deref(),
        Some("pkg")
    );
    assert_eq!(
        crate::scan::indexed_glob::eligible_repo_sub_prefix(
            &flipped_root,
            &alias.join("pkg"),
            &alias,
        )
        .as_deref(),
        Some("pkg")
    );
    assert!(
        crate::scan::indexed_glob::eligible_repo_sub_prefix(
            &ws.root,
            &alias_in_repo_link,
            &alias_in_repo_link,
        )
        .is_none(),
        "external alias followed by an in-repo junction must reject indexed prefix"
    );

    let lock = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&rules)
        .unwrap();

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    let pkg_queries = json!({
        "queries": [
            { "type": "glob", "path": "src", "pattern": "*.rs" },
            { "type": "text", "path": "src", "pattern": "alias_subdir_marker" }
        ]
    });
    let locked_alias_pkg = run_batch_search(
        pkg_queries.clone(),
        &alias_pkg,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;

    let repo = engine
        .get_tracked_repo(&ws.root)
        .unwrap_or_else(|| panic!("{}: {}", ws.root.display(), locked_alias_pkg.text));
    let watcher_guard = WatcherGuard(Arc::clone(&repo));
    assert!(repo.read_state().watcher_active);

    let link_query = json!({
        "queries": [
            { "type": "text", "pattern": "link_marker_" }
        ]
    });
    let cold_cfg = ToolRuntimeConfig::default();
    let cold_in_repo_out = run_batch_search(
        link_query.clone(),
        &in_repo_link,
        cold_cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    let in_repo_out = run_batch_search(
        link_query.clone(),
        &in_repo_link,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    let alias_in_repo_out = run_batch_search(
        link_query,
        &alias_in_repo_link,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    {
        let state = repo.read_state();
        assert!(
            !state.covers_search_content("other/target_dir", None),
            "in-repo junction cwd must fall back to disk instead of indexing the target directory"
        );
        assert!(
            state.has_symlinks_in_scope("in_repo_link"),
            "in-repo junction must remain flagged in symlink scope"
        );
    }
    assert!(
        crate::scan::indexed_glob::eligible_repo_sub_prefix_fast(&repo, "in_repo_link").is_none(),
        "in-repo junction scope must reject the indexed fast path"
    );

    drop(lock);
    let recovered_alias_pkg = run_batch_search(
        pkg_queries.clone(),
        &alias_pkg,
        cfg,
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    let gen_after_unlock = {
        let state = repo.read_state();
        assert!(state.covers_search_content("pkg/src", None));
        assert!(
            state.files[state.path_to_idx["pkg/src/visible.rs"]]
                .text
                .is_some()
        );
        state.content_generation
    };
    let repeat_alias_pkg =
        run_batch_search(pkg_queries, &alias_pkg, cfg, Arc::new(NoopAstAnalyzer)).await;
    assert_eq!(repo.read_state().content_generation, gen_after_unlock);
    drop(watcher_guard);

    assert!(!locked_alias_pkg.is_error, "{}", locked_alias_pkg.text);
    for section in split_sections(&locked_alias_pkg.text, 2) {
        assert!(
            section.contains("[incomplete scan:"),
            "locked pkg/.gitignore via cwd=alias/pkg must preserve incomplete scan warning:\n{section}"
        );
        assert!(!section.contains("hidden.rs"), "{section}");
        assert!(!section.contains("visible.rs"), "{section}");
    }

    for output in [&recovered_alias_pkg, &repeat_alias_pkg] {
        assert!(!output.is_error, "{}", output.text);
        for section in split_sections(&output.text, 2) {
            assert!(!section.contains("[incomplete scan:"), "{section}");
            assert!(!section.contains("hidden.rs"), "{section}");
            assert!(section.contains("visible.rs"), "{section}");
        }
    }

    assert!(!cold_in_repo_out.is_error, "{}", cold_in_repo_out.text);
    for (label, out) in [
        ("cwd=repo/in_repo_link", in_repo_out),
        ("cwd=alias/in_repo_link", alias_in_repo_out),
    ] {
        assert!(!out.is_error, "{label}: {}", out.text);
        assert_eq!(
            out.text, cold_in_repo_out.text,
            "{label} must match cold disk fallback exactly"
        );
    }
}
