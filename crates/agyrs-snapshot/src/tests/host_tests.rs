use super::{TempDirGuard, extract_system_message, run_session_start_with_env};
use crate::{SnapshotOptions, build_workspace_snapshot_with_options};
use agyrs_core::limits::MAX_SNAPSHOT_BYTES;
use agyrs_core::limits::{HostKind, HostProfile};
use serde_json::json;
use std::fs;

async fn snapshot(ws: &TempDirGuard, codex: bool, status: &str) -> String {
    let input = if codex {
        json!({"cwd": ws.path(), "hook_event_name": "SessionStart"})
    } else {
        json!({"workspacePaths": [ws.path()]})
    };
    let raw = run_session_start_with_env(&input.to_string(), Some("1"), false, Some(status)).await;
    let message = extract_system_message(&raw).expect("snapshot");
    assert!(message.len() <= MAX_SNAPSHOT_BYTES);
    message
}

#[tokio::test]
async fn lsp_scan_status_keeps_the_same_layout_prefix() {
    let ws = TempDirGuard::new("lsp-prefix");
    fs::write(ws.path().join("main.rs"), "").unwrap();
    for codex in [true, false] {
        let known = snapshot(&ws, codex, "rust").await;
        let incomplete = snapshot(&ws, codex, "detection incomplete").await;
        let prefix = known.strip_suffix("LSP (lazy): rust").unwrap();
        assert!(prefix.contains("main.rs"));
        assert_eq!(
            incomplete,
            format!("{prefix}LSP (lazy): detection incomplete")
        );
    }
}

#[tokio::test]
async fn snapshot_scopes_rules_to_the_hook_host_and_prefers_codex_override() {
    let ws = TempDirGuard::new("rules-per-host");
    fs::create_dir_all(ws.path().join(".gemini/rules")).unwrap();
    fs::write(ws.path().join(".gemini/rules/big.md"), "x".repeat(40_000)).unwrap();
    fs::write(ws.path().join("GEMINI.md"), "x".repeat(40_000)).unwrap();
    let rules = ws.path().join("AGENTS.md");
    fs::write(&rules, "x".repeat(32_768)).unwrap();
    let codex = snapshot(&ws, true, "disabled").await;
    assert!(
        !codex.contains("Warning:") && !codex.contains("24,000"),
        "{codex}"
    );
    let agy = snapshot(&ws, false, "disabled").await;
    assert!(
        agy.contains("24,000 B Antigravity") && agy.contains(".gemini/rules/big.md"),
        "{agy}"
    );

    fs::write(&rules, "x".repeat(32_769)).unwrap();
    let cli = build_workspace_snapshot_with_options(
        ws.path(),
        MAX_SNAPSHOT_BYTES,
        500,
        SnapshotOptions {
            stable_prefix_only: true,
        },
    )
    .await
    .expect("CLI snapshot");
    if HostProfile::resolve("").kind == HostKind::Codex {
        assert!(
            cli.contains("32,768 B Codex") && !cli.contains("24,000 B Antigravity"),
            "{cli}"
        );
    } else {
        assert!(
            cli.contains("24,000 B Antigravity") && !cli.contains("32,768 B Codex"),
            "{cli}"
        );
    }
    let over = snapshot(&ws, true, "disabled").await;
    assert!(
        over.contains("AGENTS.md (32,769 B)") && over.contains("32,768 B Codex"),
        "{over}"
    );
    assert!(
        !over.contains(".gemini/rules/") && !over.contains("Antigravity"),
        "{over}"
    );
    let local = ws.path().join("AGENTS.override.md");
    fs::write(&local, "small override").unwrap();
    assert!(!snapshot(&ws, true, "disabled").await.contains("Warning:"));
    fs::write(&local, "").unwrap();
    assert!(
        snapshot(&ws, true, "disabled")
            .await
            .contains("AGENTS.md (32,769 B)")
    );
    fs::write(&local, "x".repeat(33_000)).unwrap();
    let override_notice = snapshot(&ws, true, "disabled").await;
    assert!(override_notice.contains("AGENTS.override.md (33,000 B)"));
    assert!(!override_notice.contains("AGENTS.md (32,769 B)"));
}

#[tokio::test]
async fn nested_ignore_rules_filter_layout_project_and_language_probes_together() {
    let ws = TempDirGuard::new("nested-ignore");
    for (path, body) in [
        (".gitignore", "*.rs\n"),
        (".antigravityignore", "src/private.go\n"),
        (
            "src/.gitignore",
            "\u{feff}/package.json\n/generated.ts\n!visible.rs\n!private.go\n",
        ),
        ("src/.ignore", "hidden.py\n"),
        ("src/.antigravityignore", "CMakeLists.txt\n"),
        (
            "src/package.json",
            r#"{"name":"ignored-project","scripts":{"build":"x"}}"#,
        ),
        ("src/generated.ts", ""),
        ("src/visible.rs", ""),
        ("src/private.go", ""),
        ("src/hidden.py", ""),
        ("src/CMakeLists.txt", ""),
        ("packages/.ignore", "/gone/\napp/go.mod\n"),
        ("packages/gone/package.json", "{}"),
        ("packages/app/go.mod", ""),
        ("packages/app/.gitignore", "/pyproject.toml\n"),
        ("packages/app/pyproject.toml", ""),
    ] {
        let file = ws.path().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, body).unwrap();
    }
    for codex in [false, true] {
        let message = snapshot(&ws, codex, "rust, typescript, python, go, cpp").await;
        assert!(message.contains("visible.rs"), "{message}");
        assert!(message.contains("private.go"), "{message}");
        assert!(
            message.lines().any(|line| line == "LSP (lazy): rust, go"),
            "{message}"
        );
        for hidden in [
            "Project:",
            "package.json",
            "generated.ts",
            "hidden.py",
            "CMakeLists.txt",
            "gone/",
        ] {
            assert!(!message.contains(hidden), "leaked {hidden}: {message}");
        }
    }
}

#[tokio::test]
async fn snapshot_filters_installed_backends_by_visible_files_and_manifests() {
    let ws = TempDirGuard::new("workspace-languages");
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::write(ws.path().join(".antigravityignore"), "src/hidden.go\n").unwrap();
    fs::write(ws.path().join("Cargo.toml"), "[package]\nname='demo'").unwrap();
    fs::write(ws.path().join("src/hidden.go"), "package hidden").unwrap();
    fs::write(ws.path().join("src/start.mjs"), "export const x = 1").unwrap();
    let installed = "rust, typescript, python, go, cpp";
    for codex in [false, true] {
        let message = snapshot(&ws, codex, installed).await;
        assert!(
            message
                .lines()
                .any(|line| line == "LSP (lazy): rust, typescript"),
            "{message}"
        );
    }
    fs::write(ws.path().join("src/go.mod"), "module example.org/demo").unwrap();
    fs::write(ws.path().join("pyproject.toml"), "[project]").unwrap();
    fs::write(ws.path().join("src/api.hpp"), "").unwrap();
    let subset = snapshot(&ws, true, "python, go, cpp").await;
    assert!(
        subset
            .lines()
            .any(|line| line == "LSP (lazy): python, go, cpp"),
        "{subset}"
    );
}

#[tokio::test]
async fn snapshot_keeps_lsp_status_when_language_evidence_is_absent() {
    let ws = TempDirGuard::new("workspace-status");
    fs::write(ws.path().join("README.md"), "Rust and Python").unwrap();
    for status in ["none detected", "detection incomplete", "disabled"] {
        let message = snapshot(&ws, true, status).await;
        assert!(
            message.contains(&format!("LSP (lazy): {status}")),
            "{message}"
        );
    }
    let message = snapshot(&ws, true, "rust, python").await;
    assert!(
        message.contains("LSP (lazy): none matched in workspace"),
        "{message}"
    );
}

#[tokio::test]
async fn snapshot_probes_nested_project_manifests_and_respects_ignored_paths() {
    let ws = TempDirGuard::new("nested-manifests");
    fs::write(
        ws.path().join(".antigravityignore"),
        "packages/hidden/\napps/skip/go.mod\n",
    )
    .unwrap();
    for path in [
        "packages/app/package.json",
        "crates/core/Cargo.toml",
        "services/web/pyproject.toml",
        "packages/hidden/CMakeLists.txt",
        "packages/node_modules/go.mod",
        "apps/skip/go.mod",
    ] {
        let file = ws.path().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
    for codex in [true, false] {
        let message = snapshot(&ws, codex, "rust, typescript, python, go, cpp").await;
        assert!(
            message
                .lines()
                .any(|line| line == "LSP (lazy): rust, typescript, python"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn snapshot_reports_incomplete_container_coverage_and_keeps_known_backends() {
    let ws = TempDirGuard::new("container-limit");
    for i in 0..=crate::manifest::MAX_MANIFEST_SUBDIRS {
        let dir = ws.path().join(format!("packages/p{i:02}"));
        fs::create_dir_all(&dir).unwrap();
        if i == 0 {
            fs::write(dir.join("package.json"), "{}").unwrap();
        } else if i == crate::manifest::MAX_MANIFEST_SUBDIRS {
            fs::write(dir.join("go.mod"), "module last").unwrap();
        }
    }
    let known = snapshot(&ws, true, "typescript, go").await;
    assert!(
        known.contains("LSP (lazy): typescript (detection incomplete)"),
        "{known}"
    );
    let unknown = snapshot(&ws, false, "go").await;
    assert!(
        unknown.contains("LSP (lazy): detection incomplete"),
        "{unknown}"
    );
    assert!(!unknown.contains("none matched"));
}

#[test]
fn snapshot_distinguishes_missing_unreadable_and_expired_scans_from_negative_evidence() {
    use crate::{languages::Languages, tree};
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("scan-coverage");
    let deadline = Instant::now() + Duration::from_secs(30);
    fs::create_dir_all(ws.path().join("packages/app")).unwrap();
    let mut scan = tree::scan_workspace_entries(ws.path(), deadline);
    assert!(scan.is_ready());
    let status = |scan: &tree::WorkspaceDirScan, until| {
        Languages::from_scan(ws.path(), scan, until).filter("typescript")
    };
    assert_eq!(status(&scan, deadline), "detection incomplete");
    scan.record_subdir("packages".into(), tree::SubdirRead::Unreadable);
    assert_eq!(status(&scan, deadline), "detection incomplete");
    let mut scan = tree::scan_workspace_entries(ws.path(), deadline);
    tree::prefetch_subdirs_parallel(ws.path(), &mut scan, vec!["packages".into()], deadline);
    assert_eq!(status(&scan, deadline), "none matched in workspace");
    assert_eq!(status(&scan, Instant::now()), "detection incomplete");
    // The per-project entry cap must also invalidate a negative result.
    for i in 0..65 {
        fs::write(ws.path().join(format!("packages/app/file{i}.txt")), "").unwrap();
    }
    assert_eq!(status(&scan, deadline), "detection incomplete");

    let deeper = TempDirGuard::new("unscanned-level");
    fs::create_dir_all(deeper.path().join("packages/app/deeper")).unwrap();
    fs::write(deeper.path().join("packages/app/deeper/package.json"), "{}").unwrap();
    let mut scan = tree::scan_workspace_entries(deeper.path(), deadline);
    tree::prefetch_subdirs_parallel(deeper.path(), &mut scan, vec!["packages".into()], deadline);
    assert_eq!(
        Languages::from_scan(deeper.path(), &scan, deadline).filter("typescript"),
        "detection incomplete"
    );
}

#[test]
fn subdir_scan_timeout_preserves_timed_out_summary_and_distinguishes_unreadable() {
    use crate::tree;
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("subdir-timeout");
    fs::create_dir_all(ws.path().join("slow")).unwrap();
    fs::create_dir_all(ws.path().join("unreadable")).unwrap();
    fs::write(ws.path().join("slow/lib.rs"), "").unwrap();

    let future = Instant::now() + Duration::from_secs(30);
    let mut scan = tree::scan_workspace_entries(ws.path(), future);
    assert!(scan.is_ready());
    let expired = Instant::now();
    assert!(matches!(
        tree::read_subdir_once(&ws.path().join("slow"), expired, &[&scan.root_ignore]),
        tree::SubdirRead::TimedOut
    ));
    assert!(matches!(
        tree::read_subdir_once(&ws.path().join("missing-dir"), future, &[&scan.root_ignore]),
        tree::SubdirRead::Unreadable
    ));

    scan.record_subdir("slow".into(), tree::SubdirRead::TimedOut);
    scan.record_subdir("unreadable".into(), tree::SubdirRead::Unreadable);
    assert!(scan.entry_errors);

    let filtered_top = vec![
        tree::TopEntry {
            name: "slow".into(),
            is_dir: true,
        },
        tree::TopEntry {
            name: "unreadable".into(),
            is_dir: true,
        },
    ];
    let tree_text = tree::format_two_level_tree_from_scan(ws.path(), &scan, &filtered_top, future)
        .expect("layout text");
    assert!(
        tree_text.contains("(1 dir skipped; scan timed out)"),
        "{tree_text}"
    );
}
