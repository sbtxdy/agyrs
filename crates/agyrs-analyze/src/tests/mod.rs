//! Unit and real Tree-sitter integration tests for `diff_impact` and `dep_graph`.

mod affected_tests;
mod analyze_dispatch;
mod dep_graph;
mod dep_graph_ext;
mod dep_graph_fixes;
mod dep_resolve;
mod diff_impact;
mod diff_impact_ext;
mod diff_impact_fixes;
mod diff_impact_new;
mod diff_parse_props;
mod pack;
mod patch_impact;
mod refs;
mod repo_map;
mod slim;

use agyrs_core::git::NON_INTERACTIVE_GIT_ENV;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

pub(super) struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub(super) fn new(prefix: &str) -> Self {
        Self::under(std::env::temp_dir(), prefix)
    }

    pub(super) fn watched(prefix: &str) -> Self {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
        Self::under(target, prefix)
    }

    fn under(parent: PathBuf, prefix: &str) -> Self {
        let id = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = parent.join(format!("agyrs-analyze-{prefix}-{pid}-{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn write(&self, rel: &str, content: &str) {
        self.write_bytes(rel, content.as_bytes());
    }

    pub(super) fn write_bytes(&self, rel: &str, content: &[u8]) {
        let abs = self.path.join(rel);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&abs, content).expect("write test file");
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(super) fn run_git_sync(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args);
    for (k, v) in NON_INTERACTIVE_GIT_ENV {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("spawn git");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
