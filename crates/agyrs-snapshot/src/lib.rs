//! SessionStart workspace snapshot builder.

mod git_summary;
mod languages;
mod manifest;
mod manifest_parsers;
mod rules_limit;
mod sanitize;
mod tree;
mod workspace;

use agyrs_core::budget::{slice_utf8_bytes, truncate_with_byte_marker, truncate_with_byte_notice};
use agyrs_core::limits::{
    DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS, HostKind, HostProfile, MAX_SNAPSHOT_BYTES,
};
use serde::Serialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_SCAN_TIMEOUT_MS: u64 = DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS;

/// Options controlling SessionStart workspace snapshot generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Omit volatile Git branch/status/log output so the prefix stays byte-identical across turns
    /// and subagents (maximizing LLM KV-cache prefix reuse and avoiding git process spawns).
    pub stable_prefix_only: bool,
}

#[derive(Serialize)]
struct SessionStartResponse {
    #[serde(rename = "injectSteps")]
    inject_steps: Vec<InjectStep>,
}

#[derive(Serialize)]
struct InjectStep {
    #[serde(rename = "systemMessage")]
    system_message: SystemMessagePayload,
}

#[derive(Serialize)]
struct SystemMessagePayload {
    #[serde(rename = "systemMessage")]
    system_message: String,
}

fn payload_is_subagent(payload: &Map<String, Value>) -> bool {
    for key in ["isSubagent", "is_subagent"] {
        if payload.get(key).and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    let id = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if [
        "parent_session_id",
        "parentSessionId",
        "agent_id",
        "agentId",
        "subagent_id",
        "subagentId",
        "parentConversationId",
        "parent_conversation_id",
    ]
    .iter()
    .any(|key| id(key).is_some())
    {
        return true;
    }
    let current = id("conversationId").or_else(|| id("conversation_id"));
    let root = id("rootConversationId").or_else(|| id("root_conversation_id"));
    // Root IDs also appear on the main conversation, so only their mismatch
    // with a current ID identifies a child. Parent IDs are direct evidence.
    if current.is_some_and(|current| root.is_some_and(|root| root != current)) {
        return true;
    }
    payload
        .get("event")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("SubagentStart"))
}

fn resolve_snapshot_options(
    payload: &Map<String, Value>,
    stable_env: Option<&str>,
    subagent_env: bool,
) -> SnapshotOptions {
    let stable_prefix_only = match stable_env
        .and_then(|v| agyrs_core::env_flags::parse_env_bool("AGYRS_STABLE_PREFIX_ONLY", v).ok())
    {
        Some(explicit) => explicit,
        None => subagent_env || payload_is_subagent(payload),
    };
    SnapshotOptions { stable_prefix_only }
}

fn format_hook_response(snapshot: String) -> String {
    let response = SessionStartResponse {
        inject_steps: vec![InjectStep {
            system_message: SystemMessagePayload {
                system_message: snapshot,
            },
        }],
    };
    serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string())
}

#[derive(Default)]
struct ProjectScan {
    rule_warning: Option<String>,
    project: Option<String>,
    layout: Option<String>,
    languages: languages::Languages,
}

async fn collect_project_and_tree(
    workspace_dir: &Path,
    timeout_ms: u64,
    host: HostKind,
    filter_lsp: bool,
) -> ProjectScan {
    let budget = Duration::from_millis(timeout_ms.max(1));
    let deadline = std::time::Instant::now() + budget;
    let dir = workspace_dir.to_path_buf();

    match tokio::time::timeout(
        budget,
        tokio::task::spawn_blocking(move || {
            let mut scan = tree::scan_workspace_entries(&dir, deadline);
            let entries = tree::sorted_top_entries(&scan);
            if scan.is_ready() && std::time::Instant::now() < deadline {
                let mut subdirs = manifest::collect_manifest_subdir_names(&scan);
                subdirs.extend(tree::tree_subdir_names(&entries));
                tree::prefetch_subdirs_parallel(&dir, &mut scan, subdirs, deadline);
            }
            let rule_warning = rules_limit::workspace_rule_notice(host, &dir, &scan, deadline);
            let project = manifest::build_manifest_summary_from_scan(&dir, &mut scan, deadline);
            let layout = tree::format_two_level_tree_from_scan(&dir, &scan, &entries, deadline);
            let languages = if filter_lsp {
                languages::Languages::from_scan(&dir, &scan, deadline)
            } else {
                languages::Languages::default()
            };
            ProjectScan {
                rule_warning,
                project,
                layout,
                languages,
            }
        }),
    )
    .await
    {
        Ok(Ok(project)) => project,
        Ok(Err(_)) => ProjectScan::default(),
        Err(_) => ProjectScan {
            layout: Some("Layout (2 levels):\n  ... (scan timed out)".to_string()),
            ..Default::default()
        },
    }
}

/// Builds a bounded UTF-8 workspace snapshot with explicit [`SnapshotOptions`] by concurrently
/// collecting project manifests / key docs, oversized rule-file warnings, a 2-level directory
/// tree, and (unless omitted) Git summary. Static sections are always emitted before volatile Git
/// state for KV-cache prefix reuse.
pub async fn build_workspace_snapshot_with_options(
    workspace_dir: &Path,
    max_bytes: usize,
    git_timeout_ms: u64,
    options: SnapshotOptions,
) -> Option<String> {
    build_workspace_snapshot_inner(
        workspace_dir,
        &[],
        max_bytes,
        git_timeout_ms,
        options,
        None,
        None,
    )
    .await
}

fn resolve_cli_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let norm = agyrs_core::paths::canonicalize_best_effort(&exe);
    let posix = agyrs_core::paths::to_posix_path(&norm.to_string_lossy());
    let clean = sanitize::sanitize_snapshot_text(&posix, None);
    (!clean.is_empty()).then_some(clean)
}

fn compute_static_cap(header_len: usize, max_bytes: usize) -> usize {
    let suffix_len = "... [snapshot capped]".len();
    let min_structured_cap = header_len.saturating_add(suffix_len).saturating_add(64);
    let git_reserve = ((max_bytes as u128 * 28 / 100).min(760)) as usize;
    max_bytes
        .saturating_sub(git_reserve)
        .max(max_bytes.min(min_structured_cap))
}

fn build_static_snapshot_prefix(
    header: &str,
    rule_warning: Option<&str>,
    project_summary: Option<&str>,
    tree_summary: Option<&str>,
    static_cap: usize,
) -> String {
    let mut sections: Vec<&str> = vec![header];
    if let Some(warn) = rule_warning {
        sections.push(warn);
    }
    if let Some(project) = project_summary {
        sections.push(project);
    }
    if let Some(layout) = tree_summary {
        sections.push(layout);
    }

    let static_raw = sections.join("\n");
    if static_raw.len() <= static_cap {
        return static_raw;
    }

    let suffix = "... [snapshot capped]";
    if static_cap <= header.len().saturating_add(suffix.len()).saturating_add(4) {
        return truncate_with_byte_notice(&static_raw, static_cap);
    }

    let remaining_after_header = static_cap - header.len();
    let non_empty_count = usize::from(rule_warning.is_some())
        + usize::from(project_summary.is_some())
        + usize::from(tree_summary.is_some());
    let available_for_bodies = remaining_after_header.saturating_sub(non_empty_count);

    let mut warn_part = String::new();
    let mut project_part = String::new();
    let mut tree_part = String::new();
    let mut budget_left = available_for_bodies;

    if let Some(warn) = rule_warning {
        let other_present = project_summary.is_some() || tree_summary.is_some();
        let warn_cap = if other_present {
            warn.len().min((available_for_bodies / 4).max(120))
        } else {
            budget_left
        };
        warn_part = truncate_with_byte_marker(warn, budget_left.min(warn_cap), "...");
        budget_left = budget_left.saturating_sub(warn_part.len());
    }

    if let Some(project) = project_summary
        && budget_left > 0
    {
        let other_present = tree_summary.is_some();
        let project_cap = if other_present {
            project.len().min((available_for_bodies / 4).max(80))
        } else {
            budget_left
        };
        project_part = truncate_with_byte_marker(
            project,
            budget_left.min(project_cap),
            "  ... [project capped]",
        );
        budget_left = budget_left.saturating_sub(project_part.len());
    }

    if let Some(layout) = tree_summary
        && budget_left > 0
    {
        let tree_cap = budget_left;
        tree_part = truncate_with_byte_marker(layout, budget_left.min(tree_cap), suffix);
    }

    let mut assembled_parts: Vec<&str> = vec![header];
    if !warn_part.is_empty() {
        assembled_parts.push(warn_part.as_str());
    }
    if !project_part.is_empty() {
        assembled_parts.push(project_part.as_str());
    }
    if !tree_part.is_empty() {
        assembled_parts.push(tree_part.as_str());
    }

    let mut assembled = assembled_parts.join("\n");
    if assembled.len() > static_cap {
        assembled = truncate_with_byte_marker(&assembled, static_cap, suffix);
    }
    if assembled.len() > static_cap {
        assembled = slice_utf8_bytes(&assembled, static_cap).to_string();
    }
    assembled
}

async fn build_workspace_snapshot_inner(
    workspace_dir: &Path,
    additional_workspaces: &[PathBuf],
    max_bytes: usize,
    git_timeout_ms: u64,
    options: SnapshotOptions,
    lsp_summary: Option<&str>,
    hook_host: Option<HostKind>,
) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }

    let scan_timeout_ms = git_timeout_ms.max(DEFAULT_SCAN_TIMEOUT_MS);
    let meta = tokio::time::timeout(
        Duration::from_millis(scan_timeout_ms),
        tokio::fs::metadata(workspace_dir),
    )
    .await
    .ok()?
    .ok()?;
    if !meta.is_dir() {
        return None;
    }

    let host = hook_host.unwrap_or_else(|| HostProfile::resolve("").kind);
    let collect = collect_project_and_tree(
        workspace_dir,
        scan_timeout_ms,
        host,
        lsp_summary.is_some_and(languages::needs_filter),
    );
    let (git_summary, scan) = if options.stable_prefix_only {
        (None, collect.await)
    } else {
        tokio::join!(
            git_summary::collect_git_summary(workspace_dir, git_timeout_ms),
            collect
        )
    };
    let ProjectScan {
        rule_warning,
        project: project_summary,
        layout: tree_summary,
        languages,
    } = scan;

    if rule_warning.is_none()
        && git_summary.is_none()
        && project_summary.is_none()
        && tree_summary.is_none()
    {
        return None;
    }

    let clean_ws = sanitize::sanitize_snapshot_text(&workspace_dir.to_string_lossy(), None);
    let mut header = if additional_workspaces.is_empty() {
        format!("[agyrs startup snapshot] Workspace: {clean_ws}")
    } else {
        let mut extras: Vec<String> = additional_workspaces
            .iter()
            .take(4)
            .map(|p| sanitize::sanitize_snapshot_text(&p.to_string_lossy(), None))
            .collect();
        if additional_workspaces.len() > 4 {
            extras.push(format!("+{}", additional_workspaces.len() - 4));
        }
        format!(
            "[agyrs startup snapshot] Workspace: {clean_ws}\nOther workspaces: {}",
            extras.join(", ")
        )
    };
    if let Some(cli_path) = resolve_cli_path() {
        header.push_str("\nCLI: ");
        header.push_str(&cli_path);
    }
    if hook_host == Some(HostKind::Codex) {
        header.push_str(
            "\nCode Mode: text(r.structuredContent?.text ?? r.content). Long: store(key,r) then load(key).\n\
             Failed checks: separate disk state, diagnostic and cause. Receipt alone: say 'root cause unknown' and name missing evidence. Check diff and baseline before fixes.",
        );
    }

    // Emit static, high-reuse sections first and volatile Git state last to preserve KV-cache prefix.
    // Size the static prefix strictly from `max_bytes` alone (never inspecting `git_summary`) so
    // `full.starts_with(&stable)` always holds for any budget ceiling.
    // A scan deadline may change the known backends. Keep that line after the
    // stable layout and reserve a fixed width so it cannot change tree clipping.
    const LSP_LABEL: &str = "\nLSP (lazy): ";
    const LSP_BYTES: usize = 100;
    let lsp_line = lsp_summary.map(|summary| {
        let status = sanitize::sanitize_snapshot_text(&languages.filter(summary), Some(LSP_BYTES));
        format!("{LSP_LABEL}{}", slice_utf8_bytes(&status, LSP_BYTES))
    });
    let reserve = if lsp_line.is_some() {
        LSP_LABEL.len() + LSP_BYTES
    } else {
        0
    };
    let static_cap = compute_static_cap(header.len() + reserve, max_bytes);
    let (layout_cap, suffix) = if static_cap >= header.len() + reserve {
        (static_cap - reserve, lsp_line)
    } else {
        // On tiny budgets keep the original header truncation behavior.
        if let Some(line) = lsp_line {
            header.push_str(&line);
        }
        (static_cap, None)
    };

    let mut snapshot = build_static_snapshot_prefix(
        &header,
        rule_warning.as_deref(),
        project_summary.as_deref(),
        tree_summary.as_deref(),
        layout_cap,
    );
    if let Some(line) = suffix {
        snapshot.push_str(&line);
    }

    if let Some(ref git) = git_summary
        && max_bytes > snapshot.len().saturating_add(1)
    {
        let rem = max_bytes - snapshot.len() - 1;
        if rem >= 32 {
            let git_part = if git.len() <= rem {
                git.as_str().to_string()
            } else {
                truncate_with_byte_marker(git, rem, "  ... [git capped]")
            };
            if !git_part.is_empty() {
                snapshot.push('\n');
                snapshot.push_str(&git_part);
            }
        }
    }

    Some(snapshot)
}

async fn run_session_start_with_env(
    raw_stdin: &str,
    stable_env: Option<&str>,
    subagent_env: bool,
    lsp_summary: Option<&str>,
) -> String {
    let trimmed = raw_stdin.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }

    let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(trimmed) else {
        return "{}".to_string();
    };

    let Some(resolved) = workspace::resolve_session_workspaces(&payload) else {
        return "{}".to_string();
    };

    let options = resolve_snapshot_options(&payload, stable_env, subagent_env);
    let host = if payload.get("hook_event_name").and_then(Value::as_str) == Some("SessionStart") {
        HostKind::Codex
    } else {
        HostKind::Antigravity
    };

    let Some(mut snapshot) = build_workspace_snapshot_inner(
        &resolved.primary,
        &resolved.additional,
        MAX_SNAPSHOT_BYTES,
        DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS,
        options,
        lsp_summary,
        Some(host),
    )
    .await
    else {
        return "{}".to_string();
    };

    if snapshot.len() > MAX_SNAPSHOT_BYTES {
        snapshot = truncate_with_byte_notice(&snapshot, MAX_SNAPSHOT_BYTES);
    }

    format_hook_response(snapshot)
}

/// Processes SessionStart hook stdin JSON and always returns valid fail-open Antigravity JSON (`{}` on failure).
pub async fn run_session_start_from_stdin(raw_stdin: &str) -> String {
    run_session_start_with_lsp(raw_stdin, None).await
}

pub async fn run_session_start_with_lsp(raw_stdin: &str, summary: Option<&str>) -> String {
    let stable_env = std::env::var("AGYRS_STABLE_PREFIX_ONLY").ok();
    let subagent_env = std::env::var("AGY_SUBAGENT")
        .ok()
        .as_deref()
        .and_then(|v| agyrs_core::env_flags::parse_env_bool("AGY_SUBAGENT", v).ok())
        == Some(true);
    run_session_start_with_env(raw_stdin, stable_env.as_deref(), subagent_env, summary).await
}

#[cfg(test)]
pub(crate) fn require_git_or_skip(test_name: &str) -> bool {
    let git_ok = std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !git_ok {
        if agyrs_core::env_flags::env_var_is_truthy("CI")
            || agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_ENV_TESTS")
        {
            panic!("{test_name}: `git` is required when CI or AGYRS_REQUIRE_ENV_TESTS is set");
        }
        eprintln!("[SKIP] {test_name}: `git` executable unavailable");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    mod host_tests;

    use super::*;
    use agyrs_core::paths::{get_home_dir, to_posix_path};
    use serde_json::json;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "agyrs-snapshot-{prefix}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self { path: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn extract_system_message(raw_json: &str) -> Option<String> {
        let parsed: Value = serde_json::from_str(raw_json).ok()?;
        parsed
            .get("injectSteps")?
            .as_array()?
            .first()?
            .get("systemMessage")?
            .get("systemMessage")?
            .as_str()
            .map(str::to_string)
    }

    fn path_to_file_uri(path: &Path) -> String {
        let posix = to_posix_path(&path.to_string_lossy()).replace(' ', "%20");
        format!("file:///{posix}")
    }

    #[tokio::test]
    async fn fails_open_on_empty_malformed_and_non_object_stdin() {
        let cases = [
            "",
            "   \n\t ",
            "{not-valid-json",
            "[]",
            "123",
            "null",
            "\"plain string\"",
            r#"{"cwd":"/nonexistent/path/for/agyrs-snapshot-test"}"#,
        ];

        for input in cases {
            let out = run_session_start_from_stdin(input).await;
            assert_eq!(out, "{}", "expected fail-open {{}} for input: {input:?}");
        }
    }

    #[tokio::test]
    async fn rejects_filesystem_root_home_and_installed_plugin_dirs() {
        let fs_root = std::env::temp_dir()
            .ancestors()
            .last()
            .expect("filesystem root")
            .to_path_buf();

        let root_cwd_in = json!({ "cwd": fs_root }).to_string();
        assert_eq!(run_session_start_from_stdin(&root_cwd_in).await, "{}");

        let root_ws_in = json!({ "workspacePaths": [fs_root] }).to_string();
        assert_eq!(run_session_start_from_stdin(&root_ws_in).await, "{}");

        if let Some(home) = get_home_dir()
            && home.is_dir()
        {
            let home_cwd_in = json!({ "cwd": home }).to_string();
            assert_eq!(run_session_start_from_stdin(&home_cwd_in).await, "{}");

            let home_ws_in = json!({ "workspace_roots": [home] }).to_string();
            assert_eq!(run_session_start_from_stdin(&home_ws_in).await, "{}");
        }

        let sandbox = TempDirGuard::new("plugin-reject");
        let plugin_dir = sandbox
            .path()
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agyrs");
        std::fs::create_dir_all(&plugin_dir).expect("create fake plugin dir");
        std::fs::write(plugin_dir.join("plugin.json"), r#"{"name":"agyrs"}"#)
            .expect("write plugin.json");

        let plugin_in = json!({ "cwd": plugin_dir }).to_string();
        assert_eq!(run_session_start_from_stdin(&plugin_in).await, "{}");

        // When an unsafe root is followed by a valid project directory, skips unsafe and picks valid.
        let valid_proj = sandbox.path().join("my-app");
        std::fs::create_dir_all(&valid_proj).expect("create valid project");
        std::fs::write(valid_proj.join("README.md"), "# My App\n").expect("write readme");

        let mixed_in = json!({
            "cwd": plugin_dir,
            "workspacePaths": [fs_root, path_to_file_uri(&valid_proj)],
        })
        .to_string();
        let mixed_out = run_session_start_from_stdin(&mixed_in).await;
        let msg = extract_system_message(&mixed_out).expect("expected valid snapshot");
        assert!(msg.contains("Docs: README.md"), "snapshot: {msg}");
    }

    #[tokio::test]
    async fn builds_project_snapshot_with_manifests_tree_and_ignores_noisy_dirs() {
        let ws = TempDirGuard::new("project");
        let root = ws.path();

        std::fs::create_dir_all(root.join("src").join("utils")).expect("mkdir src/utils");
        std::fs::create_dir_all(root.join("node_modules").join("noisy"))
            .expect("mkdir node_modules");
        std::fs::create_dir_all(root.join("target").join("debug")).expect("mkdir target");
        std::fs::create_dir_all(root.join("tmp")).expect("mkdir tmp");

        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"sample-rust-app\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"sample-web","scripts":{"build":"vite build","test":"vitest"}}"#,
        )
        .expect("write package.json");
        std::fs::write(root.join("Dockerfile"), "FROM scratch\n").expect("write Dockerfile");
        std::fs::write(root.join("AGENTS.md"), "# Agent rules\n").expect("write AGENTS.md");
        std::fs::write(root.join("README.md"), "# Sample\n").expect("write README.md");
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("write main.rs");
        std::fs::write(
            root.join("src").join("utils").join("helper.rs"),
            "pub fn ok() {}\n",
        )
        .expect("write helper.rs");
        std::fs::write(
            root.join("node_modules").join("noisy").join("junk.js"),
            "module.exports = {};\n",
        )
        .expect("write junk.js");
        std::fs::write(
            root.join("target").join("debug").join("artifact.bin"),
            "bin",
        )
        .expect("write artifact");
        std::fs::write(root.join("tmp").join("scratch.txt"), "x\n").expect("write scratch");

        let payload = json!({
            "workspace_paths": [root],
            "cwd": root,
        })
        .to_string();
        let raw_out = run_session_start_from_stdin(&format!("\u{feff}{payload}")).await;
        let msg = extract_system_message(&raw_out).expect("expected snapshot json");

        assert!(msg.len() <= MAX_SNAPSHOT_BYTES);
        assert!(msg.starts_with("[agyrs startup snapshot] Workspace: "));
        assert!(msg.contains("Cargo.toml (sample-rust-app)"), "msg: {msg}");
        assert!(
            msg.contains("package.json (sample-web) scripts: build, test"),
            "msg: {msg}"
        );
        assert!(msg.contains("Dockerfile"), "msg: {msg}");
        assert!(msg.contains("Docs: AGENTS.md, README.md"), "msg: {msg}");
        assert!(msg.contains("Layout (2 levels):"), "msg: {msg}");
        assert!(msg.contains("src/ (utils/, main.rs)"), "msg: {msg}");
        assert!(msg.contains("tmp/ (1 entries)"), "msg: {msg}");
        assert!(
            !msg.contains("node_modules"),
            "must ignore node_modules: {msg}"
        );
        let layout = msg
            .split_once("Layout (2 levels):")
            .map_or(msg.as_str(), |(_, rest)| rest);
        assert!(!layout.contains("target/"), "must ignore target/: {msg}");
    }

    #[tokio::test]
    async fn snapshot_honors_workspace_ignore_files_in_precedence_order() {
        let ws = TempDirGuard::new("standard-ignore");
        let root = ws.path();
        std::fs::create_dir(root.join("体检报告")).expect("mkdir reports");
        std::fs::write(root.join("体检报告/old.md"), "archived").expect("write archived report");
        std::fs::create_dir(root.join("app")).expect("mkdir app");
        for file in ["hidden.log", "keep.log", "omit.log"] {
            std::fs::write(root.join("app").join(file), "").expect("write fixture");
        }
        std::fs::write(root.join(".gitignore"), "*.log\n").expect("write .gitignore");
        std::fs::write(root.join(".ignore"), "体检报告/\n!keep.log\n!omit.log\n")
            .expect("write .ignore");
        let stable = || {
            build_workspace_snapshot_with_options(
                root,
                MAX_SNAPSHOT_BYTES,
                2_000,
                SnapshotOptions {
                    stable_prefix_only: true,
                },
            )
        };
        let snapshot = stable().await.expect("stable snapshot");
        assert!(snapshot.contains("app/ (keep.log, omit.log)"), "{snapshot}");
        assert!(!snapshot.contains("体检报告"), "{snapshot}");

        std::fs::write(root.join(".antigravityignore"), "omit.log\n")
            .expect("write .antigravityignore");
        let snapshot = stable().await.expect("snapshot with custom ignore");
        assert!(snapshot.contains("app/ (keep.log)"), "{snapshot}");
    }

    #[tokio::test]
    async fn enforces_utf8_byte_budget_under_heavy_cjk_and_emoji_filenames() {
        let ws = TempDirGuard::new("cjk-budget");
        let root = ws.path();

        std::fs::write(
            root.join("package.json"),
            r#"{"name":"中文项目🚀测试名称","scripts":{"build":"tsc","test":"cargo test","lint":"clippy"}}"#,
        )
        .expect("write package.json");

        for d in 0..16 {
            let sub = root.join(format!("中文目录模块_{d:02}_🚀"));
            std::fs::create_dir_all(&sub).expect("mkdir cjk sub");
            for f in 0..12 {
                std::fs::write(
                    sub.join(format!("超长中文业务文件名称_{f:02}_🚀数据.rs")),
                    "pub const X: usize = 1;\n",
                )
                .expect("write cjk file");
            }
        }
        for i in 0..25 {
            std::fs::write(
                root.join(format!("顶层中文配置文件名称很长_{i:02}_🚀.toml")),
                "k = 1\n",
            )
            .expect("write top cjk file");
        }

        let payload = json!({ "workspacePaths": [root] }).to_string();
        let raw_out = run_session_start_from_stdin(&payload).await;
        let msg = extract_system_message(&raw_out).expect("expected cjk snapshot");

        assert!(
            msg.len() <= MAX_SNAPSHOT_BYTES,
            "snapshot exceeded {MAX_SNAPSHOT_BYTES} UTF-8 bytes: got {}",
            msg.len()
        );
        assert!(msg.contains("[agyrs startup snapshot] Workspace: "));
        assert!(
            msg.contains("Project:"),
            "Project section should survive budget cap: {msg}"
        );

        // Small and zero byte ceilings must also stay strictly within budget.
        let small = build_workspace_snapshot_with_options(
            root,
            120,
            DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS,
            SnapshotOptions::default(),
        )
        .await
        .expect("small budget snapshot");
        assert!(small.len() <= 120, "small len={}", small.len());

        let tiny = build_workspace_snapshot_with_options(
            root,
            40,
            DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS,
            SnapshotOptions::default(),
        )
        .await
        .expect("tiny budget snapshot");
        assert!(tiny.len() <= 40, "tiny len={}", tiny.len());

        assert!(
            build_workspace_snapshot_with_options(
                root,
                0,
                DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS,
                SnapshotOptions::default(),
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn collects_git_summary_in_real_repo_when_git_available() {
        if !require_git_or_skip("collects_git_summary_in_real_repo_when_git_available") {
            return;
        }

        let ws = TempDirGuard::new("git-repo");
        let root = ws.path();
        std::fs::write(root.join("init.rs"), "fn main() {}\n").expect("write init.rs");

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["add", "init.rs"]);
        run_git(&["commit", "-q", "-m", "feat: initial snapshot test"]);

        std::fs::write(root.join("中文改动.rs"), "pub fn zh() {}\n").expect("write cjk dirty");

        let snap_untracked = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions::default(),
        )
        .await
        .expect("git repo snapshot");
        assert!(
            snap_untracked.contains("Git: branch `main`"),
            "snap: {snap_untracked}"
        );
        assert!(
            snap_untracked.contains("Untracked (1): 中文改动.rs"),
            "expected untracked CJK path separated from Modified: {snap_untracked}"
        );
        assert!(
            !snap_untracked.contains("Modified ("),
            "untracked-only repo must not report Modified: {snap_untracked}"
        );
        assert!(
            snap_untracked.contains("feat: initial snapshot test"),
            "snap: {snap_untracked}"
        );

        std::fs::write(root.join("init.rs"), "fn main() { let _ = 1; }\n")
            .expect("modify tracked init.rs");
        let snap_both = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions::default(),
        )
        .await
        .expect("git repo snapshot with modified and untracked");
        assert!(
            snap_both.contains("Modified (1): M init.rs | Untracked (1): 中文改动.rs"),
            "expected separated Modified and Untracked: {snap_both}"
        );
    }

    #[tokio::test]
    async fn warns_only_when_workspace_rule_files_exceed_24kb_cap() {
        let ws = TempDirGuard::new("rule-cap");
        let root = ws.path();
        std::fs::create_dir_all(root.join(".agent/rules")).expect("mkdir .agent/rules");
        std::fs::create_dir_all(root.join(".gemini/rules")).expect("mkdir .gemini/rules");

        // 1. Exactly at 24,000 B cap -> zero warning bytes emitted.
        std::fs::write(root.join("AGENTS.md"), "a".repeat(24_000)).expect("write AGENTS.md");
        std::fs::write(root.join(".agent/rules/style.md"), "b".repeat(24_000))
            .expect("write style.md");
        let under = build_workspace_snapshot_inner(
            root,
            &[],
            MAX_SNAPSHOT_BYTES,
            500,
            SnapshotOptions::default(),
            None,
            Some(HostKind::Antigravity),
        )
        .await
        .expect("snapshot at exact cap");
        assert!(
            !under.contains("Warning: rule file exceeds"),
            "must not warn at or below 24,000 B: {under}"
        );

        // 2. Exceeding 24,000 B triggers descending size-ordered warning within byte budget.
        std::fs::write(root.join("AGENTS.md"), "a".repeat(24_001)).expect("write oversized AGENTS");
        std::fs::write(root.join(".gemini/rules/big.md"), "c".repeat(30_000))
            .expect("write oversized big.md");
        let over = build_workspace_snapshot_inner(
            root,
            &[],
            MAX_SNAPSHOT_BYTES,
            500,
            SnapshotOptions::default(),
            None,
            Some(HostKind::Antigravity),
        )
        .await
        .expect("snapshot above cap");
        assert!(over.len() <= MAX_SNAPSHOT_BYTES);
        assert!(
            over.contains(
                "Warning: rule file exceeds 24,000 B Antigravity truncation cap: .gemini/rules/big.md (30,000 B), AGENTS.md (24,001 B)"
            ),
            "expected descending oversized rule-file warning: {over}"
        );
    }

    #[tokio::test]
    async fn snapshot_orders_static_prefix_before_git_and_skips_git_for_subagents() {
        if !require_git_or_skip(
            "snapshot_orders_static_prefix_before_git_and_skips_git_for_subagents",
        ) {
            return;
        }

        let ws = TempDirGuard::new("prefix-order");
        let root = ws.path();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
            .expect("write Cargo.toml");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/lib.rs"), "pub fn hi() {}\n").expect("write lib.rs");

        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["add", "."],
            &["commit", "-q", "-m", "init"],
        ] {
            let ok = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("git")
                .success();
            assert!(ok, "git {args:?} failed");
        }

        let full = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions::default(),
        )
        .await
        .expect("full snapshot");
        let proj_pos = full.find("Project:").expect("Project section");
        let layout_pos = full.find("Layout (2 levels):").expect("Layout section");
        let git_pos = full.find("Git: branch").expect("Git section");
        assert!(
            proj_pos < layout_pos && layout_pos < git_pos,
            "static sections must precede volatile Git section:\n{full}"
        );

        let stable = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions {
                stable_prefix_only: true,
            },
        )
        .await
        .expect("stable snapshot");
        assert!(
            !stable.contains("Git: branch"),
            "stable prefix must omit volatile Git:\n{stable}"
        );
        assert!(
            full.starts_with(&stable),
            "full snapshot must share byte-identical static prefix with stable snapshot"
        );

        for mut payload in [
            json!({"parent_session_id": "parent-123"}),
            json!({"conversationId": "child", "rootConversationId": "root"}),
            json!({"conversation_id": "child", "parent_conversation_id": "parent"}),
        ] {
            payload["workspacePaths"] = json!([root]);
            let raw = run_session_start_with_env(&payload.to_string(), None, false, None).await;
            let message = extract_system_message(&raw).expect("subagent snapshot");
            assert!(!message.contains("Git: branch"), "{payload}: {message}");
        }
    }

    #[tokio::test]
    async fn snapshot_full_starts_with_stable_prefix_when_capped() {
        if !require_git_or_skip("snapshot_full_starts_with_stable_prefix_when_capped") {
            return;
        }

        let ws = TempDirGuard::new("capped-prefix");
        let root = ws.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"capped-prefix-demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::write(root.join("README.md"), "# Capped Prefix Demo\n").expect("write README.md");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        for i in 0..16 {
            std::fs::write(
                root.join("src").join(format!("module_component_{i:02}.rs")),
                format!("pub fn f_{i}() -> usize {{ {i} }}\n"),
            )
            .expect("write module file");
        }
        std::fs::create_dir_all(root.join("crates/core")).expect("mkdir crates/core");
        std::fs::write(
            root.join("crates/core/Cargo.toml"),
            "[package]\nname = \"demo-core\"\n",
        )
        .expect("write crates/core/Cargo.toml");

        let run_git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("git")
                .success();
            assert!(ok, "git {args:?} failed");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "t@example.com"]);
        run_git(&["config", "user.name", "T"]);
        run_git(&["add", "."]);
        run_git(&[
            "commit",
            "-q",
            "-m",
            "feat: initial commit with sufficiently detailed message for git summary length",
        ]);

        // Create multiple dirty/untracked paths so git summary is substantial.
        std::fs::write(root.join("README.md"), "# Modified Demo\n").expect("modify README");
        for i in 0..6 {
            std::fs::write(
                root.join(format!("untracked_extra_file_for_git_status_{i}.txt")),
                "dirty\n",
            )
            .expect("write untracked");
        }

        let stable_unbounded = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions {
                stable_prefix_only: true,
            },
        )
        .await
        .expect("unbounded stable snapshot");
        let full_unbounded = build_workspace_snapshot_with_options(
            root,
            MAX_SNAPSHOT_BYTES,
            2_000,
            SnapshotOptions::default(),
        )
        .await
        .expect("unbounded full snapshot");

        let static_only = stable_unbounded.len();
        let static_plus_git = full_unbounded.len();
        assert!(
            static_plus_git > static_only + 80,
            "expected sizable git section: static_only={static_only}, full={static_plus_git}"
        );

        let mid_budget = static_only + (static_plus_git - static_only) / 2;
        let test_caps = [
            // static_only <= max_bytes < static_only + git
            static_only,
            mid_budget,
            static_plus_git - 1,
            // static_only > max_bytes (both section-capped and tiny notice-capped regimes)
            static_only.saturating_sub(24),
            static_only.saturating_sub(140),
            120,
        ];

        for cap in test_caps {
            let full =
                build_workspace_snapshot_with_options(root, cap, 2_000, SnapshotOptions::default())
                    .await
                    .expect("capped full snapshot");
            let stable = build_workspace_snapshot_with_options(
                root,
                cap,
                2_000,
                SnapshotOptions {
                    stable_prefix_only: true,
                },
            )
            .await
            .expect("capped stable snapshot");

            assert!(
                full.len() <= cap,
                "cap={cap}: full exceeded budget ({} B)",
                full.len()
            );
            assert!(
                stable.len() <= cap,
                "cap={cap}: stable exceeded budget ({} B)",
                stable.len()
            );
            assert!(
                full.starts_with(&stable),
                "cap={cap}: full must start with stable!\n--- stable ({} B) ---\n{stable}\n--- full ({} B) ---\n{full}",
                stable.len(),
                full.len()
            );
        }

        // Verify compute_static_cap stays monotonic and never truncates large headers unnecessarily.
        for header_len in [60usize, 200, 620, 2850] {
            let mut prev = 0usize;
            for mb in 0..=4000usize {
                let cap = compute_static_cap(header_len, mb);
                assert!(cap <= mb, "header={header_len}, mb={mb}: cap={cap} > mb");
                assert!(
                    cap >= prev,
                    "header={header_len}, mb={mb}: non-monotonic cap {cap} < {prev}"
                );
                assert!(
                    cap >= header_len.min(mb),
                    "header={header_len}, mb={mb}: cap={cap} truncated header"
                );
                prev = cap;
            }
        }
    }

    #[tokio::test]
    async fn snapshot_respects_antigravityignore_and_multi_subrepo_balance() {
        let ws = TempDirGuard::new("multi-subrepo");
        let root = ws.path();
        std::fs::write(
            root.join(".antigravityignore"),
            "secret_dir/\n*.secret\nservices/Cargo.toml\n",
        )
        .expect("write .antigravityignore");
        std::fs::create_dir_all(root.join("secret_dir")).expect("mkdir secret_dir");
        std::fs::write(root.join("secret_dir/hidden.txt"), "x").expect("write hidden");
        std::fs::write(root.join("token.secret"), "x").expect("write token.secret");

        for sub in ["apps", "services", "web"] {
            std::fs::create_dir_all(root.join(sub)).expect("mkdir sub");
            std::fs::write(
                root.join(sub).join("package.json"),
                format!(r#"{{"name":"{sub}-pkg"}}"#),
            )
            .expect("write pkg");
        }
        // Extra manifests in `apps/` must not crowd out `services/` and `web/`
        std::fs::write(root.join("apps/Cargo.toml"), "[package]\nname=\"a-rs\"\n").expect("cargo");
        std::fs::write(root.join("apps/go.mod"), "module example.com/a\n").expect("go.mod");
        // Ignored subdir manifest must not leak into `Project:` either.
        std::fs::write(
            root.join("services/Cargo.toml"),
            "[package]\nname=\"hidden-svc\"\n",
        )
        .expect("write ignored subdir cargo");

        let agy_in = json!({ "workspacePaths": [root] }).to_string();
        let agy_out = run_session_start_with_env(&agy_in, None, false, None).await;
        let ctx = extract_system_message(&agy_out).expect("systemMessage");
        assert!(ctx.contains("apps/"), "missing apps: {ctx}");
        assert!(ctx.contains("services/"), "missing services: {ctx}");
        assert!(ctx.contains("web/"), "missing web: {ctx}");
        assert!(!ctx.contains("secret_dir"), "leaked secret_dir: {ctx}");
        assert!(!ctx.contains("token.secret"), "leaked token.secret: {ctx}");
        assert!(
            !ctx.contains("hidden-svc"),
            "leaked ignored subdir manifest: {ctx}"
        );
    }

    #[tokio::test]
    async fn codex_guidance_is_part_of_the_stable_prefix() {
        let ws = TempDirGuard::new("codex-guidance");
        std::fs::write(ws.path().join("README.md"), "# Sample").unwrap();
        let input = json!({"cwd": ws.path(), "hook_event_name": "SessionStart"}).to_string();
        let stable = run_session_start_with_env(&input, Some("1"), false, None).await;
        let full = run_session_start_with_env(&input, Some("0"), false, None).await;
        let prefix = extract_system_message(&stable).unwrap();
        assert!(prefix.contains("text(r.structuredContent?.text ?? r.content)"));
        assert!(prefix.contains("root cause unknown"));
        assert!(extract_system_message(&full).unwrap().starts_with(&prefix));

        let other = json!({"workspacePaths": [ws.path()]}).to_string();
        let raw = run_session_start_from_stdin(&other).await;
        let other_prefix = extract_system_message(&raw).unwrap();
        assert!(!other_prefix.contains("structuredContent"));
        assert!(!other_prefix.contains("action=task_context"));
        assert!(!other_prefix.contains("root cause unknown"));
    }

    #[tokio::test]
    async fn multi_root_session_start_lists_other_workspaces_in_static_header() {
        let ws = TempDirGuard::new("multi-root-header");
        let root_a = ws.path().join("repo-a");
        let root_b = ws.path().join("repo-b");
        std::fs::create_dir_all(&root_a).expect("mkdir a");
        std::fs::create_dir_all(&root_b).expect("mkdir b");
        std::fs::write(root_a.join("README.md"), "# A\n").expect("write readme a");
        std::fs::write(root_b.join("README.md"), "# B\n").expect("write readme b");

        let single_in = json!({ "workspacePaths": [root_a] }).to_string();
        let single_msg = extract_system_message(&run_session_start_from_stdin(&single_in).await)
            .expect("single-root snapshot");
        assert!(
            !single_msg.contains("Other workspaces:"),
            "single-root snapshot should omit Other workspaces: {single_msg}"
        );

        let multi_in = json!({ "workspacePaths": [root_a, root_b] }).to_string();
        let multi_msg = extract_system_message(&run_session_start_from_stdin(&multi_in).await)
            .expect("multi-root snapshot");
        let other_idx = multi_msg
            .find("Other workspaces:")
            .expect("multi-root snapshot should list Other workspaces");
        let layout_idx = multi_msg
            .find("Layout (2 levels):")
            .expect("layout present");
        assert!(
            other_idx < layout_idx,
            "Other workspaces must precede Layout: {multi_msg}"
        );
        assert!(
            multi_msg.contains("repo-b"),
            "Other workspaces should include sibling root: {multi_msg}"
        );
    }

    #[test]
    fn antigravity_subagents_need_a_distinct_current_conversation() {
        for payload in [
            json!({"conversationId": " root ", "rootConversationId": "root"}),
            json!({"conversationId": " ", "rootConversationId": "root"}),
            json!({"conversationId": "main", "parentConversationId": " ", "rootConversationId": 7}),
        ] {
            assert!(
                !payload_is_subagent(payload.as_object().unwrap()),
                "{payload}"
            );
        }
        for payload in [
            json!({"parentConversationId": "parent"}),
            json!({"parent_conversation_id": "parent"}),
        ] {
            assert!(
                payload_is_subagent(payload.as_object().unwrap()),
                "{payload}"
            );
        }
        assert!(!payload_is_subagent(
            json!({"rootConversationId": "root"}).as_object().unwrap()
        ));
        let child = json!({"conversationId": " ", "conversation_id": "child", "parentConversationId": "parent"});
        let child = child.as_object().unwrap();
        assert!(payload_is_subagent(child));
        assert!(!resolve_snapshot_options(child, Some("off"), false).stable_prefix_only);
    }

    #[test]
    fn resolve_snapshot_options_accepts_canonical_on_off_and_fails_open_on_invalid() {
        let empty = Map::new();
        assert!(resolve_snapshot_options(&empty, Some("on"), false).stable_prefix_only);
        assert!(resolve_snapshot_options(&empty, Some(" ON "), false).stable_prefix_only);
        assert!(!resolve_snapshot_options(&empty, Some("off"), true).stable_prefix_only);
        assert!(!resolve_snapshot_options(&empty, Some("Off"), true).stable_prefix_only);
        assert!(resolve_snapshot_options(&empty, Some("banana"), true).stable_prefix_only);
        assert!(!resolve_snapshot_options(&empty, Some("   "), false).stable_prefix_only);
    }

    #[tokio::test]
    async fn dirty_repo_emits_diff_after_layout_and_subagent_keeps_cli_deterministic() {
        if !require_git_or_skip(
            "dirty_repo_emits_diff_after_layout_and_subagent_keeps_cli_deterministic",
        ) {
            return;
        }

        let ws = TempDirGuard::new("diff-and-cli");
        let root = ws.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"diff-cli-demo\"\nversion = \"0.1.0\"\n",
        )
        .expect("write Cargo.toml");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(root.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").expect("write lib.rs");

        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "T"],
            &["add", "."],
            &["commit", "-q", "-m", "init"],
        ] {
            let ok = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("git")
                .success();
            assert!(ok, "git {args:?} failed");
        }

        // Dirty tracked file so Diff: is emitted in main-session snapshot.
        std::fs::write(root.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").expect("dirty lib.rs");

        let main_in = json!({ "workspacePaths": [root] }).to_string();
        let main_raw = run_session_start_with_env(&main_in, None, false, None).await;
        let main_msg = extract_system_message(&main_raw).expect("main snapshot");
        let cli_pos = main_msg.find("\nCLI: ").expect("CLI line in static header");
        let proj_pos = main_msg.find("Project:").expect("Project section");
        let layout_pos = main_msg.find("Layout (2 levels):").expect("Layout section");
        let git_pos = main_msg.find("Git:").expect("Git section");
        let diff_pos = main_msg
            .find("\nDiff: ")
            .expect("Diff line in dirty snapshot");
        assert!(
            cli_pos < proj_pos
                && proj_pos < layout_pos
                && layout_pos < git_pos
                && git_pos < diff_pos,
            "unexpected section order:\n{main_msg}"
        );

        let sub_in = json!({
            "workspacePaths": [root],
            "parent_session_id": "parent-sub-1"
        })
        .to_string();
        let sub_raw_1 = run_session_start_with_env(&sub_in, None, false, None).await;
        let sub_raw_2 = run_session_start_with_env(&sub_in, None, false, None).await;
        let sub_msg_1 = extract_system_message(&sub_raw_1).expect("subagent snapshot 1");
        let sub_msg_2 = extract_system_message(&sub_raw_2).expect("subagent snapshot 2");
        assert_eq!(
            sub_msg_1, sub_msg_2,
            "subagent snapshots must be byte-identical"
        );
        assert!(
            sub_msg_1.contains("\nCLI: "),
            "subagent must include CLI: {sub_msg_1}"
        );
        assert!(
            !sub_msg_1.contains("Git:"),
            "subagent must omit Git: {sub_msg_1}"
        );
        assert!(
            !sub_msg_1.contains("Diff:"),
            "subagent must omit Diff: {sub_msg_1}"
        );
        assert!(
            main_msg.starts_with(&sub_msg_1),
            "main snapshot must share byte-identical static prefix with subagent snapshot"
        );
    }
}
