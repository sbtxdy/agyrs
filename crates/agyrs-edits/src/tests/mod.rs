mod audit_regressions;
mod diagnostics_and_regex;
mod hardening;
#[path = "../../../../tests/isolated_plugin_data.rs"]
pub(super) mod isolated_plugin_data;
mod planning;
mod precise_edits;
mod proptest_invariants;
mod regressions;
mod revision_patch;
mod structural;
mod symbol_and_format;
mod transactions;
mod validation;
mod verify_and_syntax;
mod verify_runner;
mod windows_locking;

use crate::run_apply_edits_with_provider;
use agyrs_core::{
    AstAnalyzer, OutlineSymbol, SyntaxCheckReport, SyntaxIssue, ToolOutput, ToolRuntimeConfig,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub(super) fn new(label: &str) -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::BuildHasher;
        use std::time::{SystemTime, UNIX_EPOCH};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let salt = RandomState::new().hash_one((std::process::id(), id, nanos, label));
        let path = std::env::temp_dir().join(format!(
            "agyrs-edits-test-{label}-{}-{id}-{salt:016x}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        crate::journal::cleanup_test_workspace_checkpoints(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(super) fn default_cfg() -> ToolRuntimeConfig {
    ToolRuntimeConfig::default()
}

async fn run_with_ast(dir: &TestDir, args: Value) -> ToolOutput {
    run_apply_edits_with_provider(
        args,
        dir.path(),
        default_cfg(),
        Some(Arc::new(agyrs_outline::TreeSitterAstAnalyzer)),
    )
    .await
}

pub(crate) fn require_symlink_or_skip(name: &str, err: &std::io::Error) -> bool {
    let env_truthy = |key: &str| {
        std::env::var(key).is_ok_and(|raw| {
            let trimmed = raw.trim();
            !trimmed.is_empty()
                && trimmed != "0"
                && !trimmed.eq_ignore_ascii_case("false")
                && !trimmed.eq_ignore_ascii_case("no")
                && !trimmed.eq_ignore_ascii_case("off")
        })
    };
    let require = env_truthy("CI") || env_truthy("AGYRS_REQUIRE_SYMLINKS");
    let is_win_priv_err =
        err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314);
    assert!(
        !require && is_win_priv_err,
        "{name}: symlink creation failed: {err}"
    );
    eprintln!("[SKIP] {name}: {err}");
    false
}

pub(super) struct MockSyntaxAstAnalyzer;

impl AstAnalyzer for MockSyntaxAstAnalyzer {
    fn is_supported_path(&self, path: &Path) -> bool {
        matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "ts" | "js")
        )
    }

    fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
        Vec::new()
    }

    fn check_syntax(&self, path: &Path, source: &str) -> SyntaxCheckReport {
        if !self.is_supported_path(path) {
            return SyntaxCheckReport::unsupported();
        }
        let mut issues = Vec::new();
        let mut brace_depth: isize = 0;
        let mut last_open_line: Option<(usize, &str)> = None;

        for (idx, raw_line) in source.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.contains("SYNTAX_ERR") {
                issues.push(SyntaxIssue {
                    line: line_no,
                    column: 1,
                    kind: "syntax_error".to_string(),
                    snippet: trimmed.to_string(),
                });
            }
            for ch in raw_line.chars() {
                if ch == '{' {
                    brace_depth += 1;
                    last_open_line = Some((line_no, trimmed));
                } else if ch == '}' {
                    brace_depth -= 1;
                }
            }
        }

        if brace_depth > 0
            && let Some((line_no, snippet)) = last_open_line
        {
            issues.push(SyntaxIssue {
                line: line_no,
                column: 1,
                kind: "missing }".to_string(),
                snippet: snippet.to_string(),
            });
        }

        SyntaxCheckReport {
            supported: true,
            issues,
        }
    }
}

pub(super) fn mock_syntax_analyzer() -> Option<Arc<dyn AstAnalyzer>> {
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(MockSyntaxAstAnalyzer);
    Some(analyzer)
}

pub(super) async fn run_with_syntax(
    args: Value,
    dir: &TestDir,
    cfg: ToolRuntimeConfig,
) -> ToolOutput {
    run_apply_edits_with_provider(args, dir.path(), cfg, mock_syntax_analyzer()).await
}
