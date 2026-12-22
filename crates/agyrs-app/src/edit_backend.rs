//! Windows edit backend bridging `agyrs-edits` verification and lock diagnostics
//! onto the unified `agyrs-shell` execution service and `agyrs-win32` Restart Manager.

use crate::session_helpers::one_shot_execution_config;
use agyrs_edits::{LockOwner, VerifyLogHandle, VerifyRequest, VerifyResult};
use agyrs_mcp::edit_services::{EditServices, EditSessionBackend};
use agyrs_shell::session::{
    BuildOutputCompactor, CompactCommandInput, ExecutionService, InlineVerifyRequest,
    PendingRetainedLog,
};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

struct PendingShellLog(PendingRetainedLog);

impl VerifyLogHandle for PendingShellLog {
    fn retain(self: Box<Self>) -> String {
        self.0.retain()
    }
}

struct WindowsEditBackend {
    execution: Arc<ExecutionService>,
}

/// Deferred one-shot `ExecutionService` handle for CLI `apply`/`verify` so IPC hits, dry runs,
/// and non-verify edits avoid constructing a shell execution service altogether.
pub struct LazyExecutionSlot {
    execution: Arc<OnceLock<Arc<ExecutionService>>>,
}

impl LazyExecutionSlot {
    pub async fn close_if_initialized(&self) {
        if let Some(execution) = self.execution.get() {
            execution.close().await;
        }
    }
}

struct LazyWindowsEditBackend {
    execution: Arc<OnceLock<Arc<ExecutionService>>>,
}

impl LazyWindowsEditBackend {
    fn execution(&self) -> Arc<ExecutionService> {
        Arc::clone(
            self.execution
                .get_or_init(|| ExecutionService::with_config(one_shot_execution_config())),
        )
    }
}

mod checks;
pub(crate) use checks::AgyrsVerifyCompactor;

impl BuildOutputCompactor for AgyrsVerifyCompactor {
    fn checks(&self) -> Option<&dyn agyrs_shell::output::CheckBackend> {
        Some(self)
    }

    fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
        let mut prepared = agyrs_verify::prepare_compact_command_output(
            input.stdout,
            input.stderr,
            input.exit_code,
            input.timed_out,
            None,
        );
        prepared.attach_source_context_with_budget(input.cwd, input.max_bytes);
        let rendered =
            agyrs_verify::render_prepared_to_bytes(&prepared, input.max_bytes, input.max_bytes);
        (!rendered.is_empty()).then_some(rendered)
    }
}

pub fn windows_output_compactor() -> Arc<dyn BuildOutputCompactor> {
    Arc::new(AgyrsVerifyCompactor::default())
}

pub fn windows_edit_services(
    execution: Arc<ExecutionService>,
    can_execute: bool,
    can_read_log: bool,
) -> EditServices {
    EditServices::with_backend(
        Arc::new(WindowsEditBackend { execution }),
        can_execute,
        can_read_log,
    )
}

pub fn lazy_windows_edit_services(
    can_execute: bool,
    can_read_log: bool,
) -> (EditServices, LazyExecutionSlot) {
    let execution = Arc::new(OnceLock::new());
    let services = EditServices::with_backend(
        Arc::new(LazyWindowsEditBackend {
            execution: Arc::clone(&execution),
        }),
        can_execute,
        can_read_log,
    );
    (services, LazyExecutionSlot { execution })
}

async fn run_verify_with_execution(
    execution: Arc<ExecutionService>,
    req: VerifyRequest<'_>,
    standalone: bool,
    cancel: CancellationToken,
) -> VerifyResult {
    let started = Instant::now();
    let launch = InlineVerifyRequest {
        runtime: req.shell.map(|shell| match shell {
            agyrs_edits::VerifyShell::Bash => agyrs_shell::exec::Runtime::Bash,
            agyrs_edits::VerifyShell::Pwsh => agyrs_shell::exec::Runtime::Pwsh,
            agyrs_edits::VerifyShell::Python => agyrs_shell::exec::Runtime::Python,
        }),
        foreground_wait_ms: req.foreground_wait_ms,
        command: req.command.to_owned(),
        cwd: req.cwd.to_owned(),
        deadline: req.deadline,
        capture_bytes: agyrs_verify::VERIFY_MAX_CAPTURE_BYTES,
        retain_log: req.retain_log,
    };
    let runtime = launch.runtime.unwrap_or(agyrs_shell::exec::Runtime::Bash);
    let capture = if standalone {
        execution.execute_standalone_verify(launch, cancel).await
    } else {
        execution.execute_inline_verify(launch, cancel).await
    };
    let output = agyrs_core::process::ExecOutput {
        exit_code: capture.exit_code,
        stdout: capture.stdout,
        stderr: capture.stderr,
        timed_out: capture.timed_out,
        error: capture.error,
    };
    let pending_log = capture
        .pending_log
        .map(|pending| Box::new(PendingShellLog(pending)) as Box<dyn VerifyLogHandle>);
    let display = agyrs_shell::audit::redact_command(req.command, runtime.as_str());
    let mut executed = agyrs_verify::prepare_executed_verify_in_dir(
        &display,
        Some(req.cwd),
        output,
        started.elapsed().as_millis(),
        req.max_bytes,
    );
    add_verify_scrub_hint(&mut executed, capture.scrubbed_env_count);
    VerifyResult {
        job_id: capture.job_id,
        executed,
        log_id: None,
        pending_log,
        capture_truncated: capture.capture_truncated,
    }
}

fn add_verify_scrub_hint(executed: &mut agyrs_verify::ExecutedVerify, count: Option<usize>) {
    // Both renderers budget the status badge before compacting the original diagnostics.
    if let Some(count) = count {
        executed
            .status
            .push_str(&format!(", scrubbed_env_count={count}"));
    }
}

async fn lock_owners_with_execution(
    execution: Arc<ExecutionService>,
    path: std::path::PathBuf,
) -> Vec<LockOwner> {
    let jobs = Arc::clone(execution.jobs());
    tokio::task::spawn_blocking(move || {
        let Ok(info) = agyrs_win32::win32::query_file_locks(&path) else {
            return Vec::new();
        };
        info.owners
            .into_iter()
            .map(|owner| LockOwner {
                pid: owner.pid,
                process_name: owner.name,
                job_id: jobs.job_id_for_pid(owner.pid),
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

impl EditSessionBackend for WindowsEditBackend {
    fn can_handoff(&self) -> bool {
        self.execution.can_handoff()
    }

    fn run_verify<'a>(
        &'a self,
        req: VerifyRequest<'a>,
        standalone: bool,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
        let execution = Arc::clone(&self.execution);
        Box::pin(run_verify_with_execution(
            execution, req, standalone, cancel,
        ))
    }

    fn lock_owners<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
        let execution = Arc::clone(&self.execution);
        let path = path.to_owned();
        Box::pin(lock_owners_with_execution(execution, path))
    }
}

impl EditSessionBackend for LazyWindowsEditBackend {
    fn run_verify<'a>(
        &'a self,
        req: VerifyRequest<'a>,
        standalone: bool,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
        let execution = self.execution();
        Box::pin(run_verify_with_execution(
            execution, req, standalone, cancel,
        ))
    }

    fn lock_owners<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
        let execution = self.execution();
        let path = path.to_owned();
        Box::pin(lock_owners_with_execution(execution, path))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CancellationToken, EditSessionBackend, ExecutionService, Instant, WindowsEditBackend,
        one_shot_execution_config,
    };
    use agyrs_edits::VerifyRequest;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn inline_and_standalone_verify_use_shell_stream_decoding() {
        let service = ExecutionService::with_config(one_shot_execution_config());
        let cwd = std::env::temp_dir();
        let command = r"import sys
sys.stdout.buffer.write(b'\xef\xbb\xbf\xe4\xb8\xad\nlegacy: \xd6\xd0\n')
sys.stderr.buffer.write(b'\xfe\xff\x65\x87\x00\x0a')";
        for standalone in [false, true] {
            let result = super::run_verify_with_execution(
                Arc::clone(&service),
                VerifyRequest {
                    shell: Some(agyrs_edits::VerifyShell::Python),
                    foreground_wait_ms: None,
                    command,
                    cwd: &cwd,
                    deadline: Instant::now() + Duration::from_secs(10),
                    max_bytes: 9_800,
                    retain_log: false,
                },
                standalone,
                CancellationToken::new(),
            )
            .await;
            assert!(result.executed.passed);
            assert!(result.executed.output.stdout.starts_with("中\nlegacy: "));
            assert_eq!(result.executed.output.stderr, "文\n");
            assert!(!result.capture_truncated);
        }
        service.close().await;
    }

    #[tokio::test]
    async fn verify_display_omits_python_source_without_changing_execution() {
        let service = ExecutionService::with_config(one_shot_execution_config());
        let cwd = std::env::temp_dir();
        let result = super::run_verify_with_execution(
            Arc::clone(&service),
            VerifyRequest {
                shell: Some(agyrs_edits::VerifyShell::Python),
                foreground_wait_ms: None,
                command: "print(6 * 7)",
                cwd: &cwd,
                deadline: Instant::now() + Duration::from_secs(10),
                max_bytes: 9_800,
                retain_log: false,
            },
            false,
            CancellationToken::new(),
        )
        .await;
        service.close().await;
        assert_eq!(result.executed.display_cmd, "[python source omitted]");
        assert_eq!(result.executed.output.stdout.trim(), "42");
        assert!(result.executed.passed);
    }

    #[tokio::test]
    async fn windows_session_and_portable_verifier_render_the_same_capture() {
        let service = ExecutionService::with_config(one_shot_execution_config());
        let backend = WindowsEditBackend {
            execution: Arc::clone(&service),
        };
        let cwd = std::env::temp_dir();
        let filtered = agyrs_shell::env::build_child_env(None, None, false)
            .scrubbed_credentials
            .len();
        for (command, standalone) in [
            ("echo verified", false),
            ("echo fatal: fixture failed >&2; exit 17", false),
            ("exit 17", true),
        ] {
            let original =
                agyrs_verify::execute_and_prepare_verify(command, &cwd, 10_000, 9_800).await;
            let result = backend
                .run_verify(
                    VerifyRequest {
                        shell: None,
                        foreground_wait_ms: None,
                        command,
                        cwd: &cwd,
                        deadline: Instant::now() + Duration::from_secs(10),
                        max_bytes: 9_800,
                        retain_log: false,
                    },
                    standalone,
                    CancellationToken::new(),
                )
                .await;
            assert_eq!(result.executed.output.exit_code, original.output.exit_code);
            assert_eq!(result.executed.verify_status(), original.verify_status());
            let expected_status = if !original.passed && filtered > 0 {
                format!("{}, scrubbed_env_count={filtered}", original.status)
            } else {
                original.status
            };
            assert_eq!(result.executed.status, expected_status);
            assert_eq!(
                result.executed.prepared.body_text,
                original.prepared.body_text
            );
            assert!(result.log_id.is_none());
            assert!(result.pending_log.is_none());
        }
        service.close().await;
    }

    #[tokio::test]
    async fn verify_scrub_hint_fits_the_receipt_and_preserves_delta_evidence() {
        let cwd = std::env::temp_dir();
        let output = agyrs_core::process::ExecOutput {
            exit_code: Some(17),
            stdout: "输出".repeat(300),
            stderr: "error[E0425]: missing_fn\n --> src/main.rs:3:5\n".into(),
            timed_out: false,
            error: None,
        };
        let plain = agyrs_verify::prepare_executed_verify("check", output.clone(), 1, 4096);
        assert!(plain.prepared.body_text.len() > 256);
        let baseline = agyrs_verify::delta::observe(&plain, false);
        assert_eq!(baseline.status, "failed");
        assert_eq!(baseline.fingerprints.len(), 1);
        for (count, max_bytes) in [(None, 256), (Some(2), 256), (Some(17), 4096)] {
            let receipt = agyrs_verify::runner::run_standalone_verify_with(
                "check",
                &cwd,
                agyrs_verify::StandaloneVerifyConfig {
                    max_bytes,
                    ..Default::default()
                },
                async |command, _, _, budget| {
                    let mut executed =
                        agyrs_verify::prepare_executed_verify(command, output.clone(), 1, budget);
                    super::add_verify_scrub_hint(&mut executed, count);
                    assert_eq!(executed.output.stdout, output.stdout);
                    assert_eq!(executed.output.stderr, output.stderr);
                    assert_eq!(executed.prepared.body_text, plain.prepared.body_text);
                    let observed = agyrs_verify::delta::observe(&executed, false);
                    assert_eq!(observed.status, baseline.status);
                    assert_eq!(observed.fingerprints, baseline.fingerprints);
                    executed
                },
            )
            .await;
            assert!(receipt.is_error);
            assert!(receipt.text.len() <= max_bytes);
            assert!(receipt.text.contains("FAIL (exit 17)"));
            assert!(receipt.text.contains("missing_fn"), "{}", receipt.text);
            if let Some(count) = count {
                assert!(
                    receipt
                        .text
                        .contains(&format!("scrubbed_env_count={count}"))
                );
            } else {
                assert!(!receipt.text.contains("scrubbed_env_count"));
            }
        }
    }

    #[test]
    fn windows_verify_compactor_renders_compact_summary_and_source_context() {
        let dir = std::env::temp_dir().join(format!("agyrs-app-compactor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        std::fs::write(
            dir.join("src/main.rs"),
            "fn main() {\n    let ok = 1;\n    missing_fn();\n}\n",
        )
        .expect("write main.rs");

        let compactor = super::windows_output_compactor();
        let mut noisy = String::new();
        for i in 0..80 {
            noisy.push_str(&format!("   Compiling dep-{i} v0.1.0\n"));
        }
        noisy.push_str("error[E0425]: cannot find function `missing_fn`\n --> src/main.rs:3:5\n");

        let summary = compactor
            .compact(&super::CompactCommandInput {
                stdout: "",
                stderr: &noisy,
                exit_code: Some(101),
                timed_out: false,
                cwd: &dir,
                max_bytes: 2_400,
            })
            .expect("compacted summary");
        assert!(summary.contains("missing_fn"), "{summary}");
        assert!(
            summary.contains("Source context (src/main.rs:3):"),
            "{summary}"
        );
        assert!(summary.contains("> 3 |     missing_fn();"), "{summary}");
        assert!(!summary.contains("Compiling dep-50"), "{summary}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_reports_hardlink_identity_without_host_setup() {
        let dir = std::env::temp_dir().join(format!("agyrs-app-fs-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "hello").expect("write a");
        std::fs::hard_link(&a, &b).expect("hardlink");

        let id_a = agyrs_edits::query_file_identity(&a, true)
            .expect("query a")
            .expect("win32 identity");
        let id_b = agyrs_edits::query_file_identity(&b, true)
            .expect("query b")
            .expect("win32 identity");
        assert_eq!(id_a.device_id, id_b.device_id);
        assert_eq!(id_a.file_id, id_b.file_id);
        assert_eq!(id_a.n_links, 2);
        assert_eq!(id_b.n_links, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn apply_edits_refuses_hardlinked_modifications_until_unlinked() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-app-hardlink-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "hello = 1\n").expect("write a");
        std::fs::hard_link(&a, &b).expect("hardlink");

        let cfg = agyrs_core::ToolRuntimeConfig::default();

        // 1. Hunk edit on hardlinked file is rejected without breaking hard link.
        let edit_err = agyrs_edits::run_apply_edits(
            serde_json::json!({
                "edits": [{
                    "path": "a.txt",
                    "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
                }]
            }),
            &dir,
            cfg,
        )
        .await;
        assert!(
            edit_err.is_error,
            "hardlinked edit must fail: {}",
            edit_err.text
        );
        assert!(
            edit_err.text.contains("hardlinked file (2 links)"),
            "{}",
            edit_err.text
        );
        assert_eq!(
            std::fs::read_to_string(&a).expect("a intact"),
            "hello = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(&b).expect("b intact"),
            "hello = 1\n"
        );
        assert_eq!(
            agyrs_edits::query_file_identity(&a, true)
                .expect("id")
                .expect("some")
                .n_links,
            2
        );

        // 2. create + overwrite: true on hardlinked file is also rejected.
        let ow_err = agyrs_edits::run_apply_edits(
            serde_json::json!({
                "edits": [{ "path": "a.txt", "create": "replaced\n", "overwrite": true }]
            }),
            &dir,
            cfg,
        )
        .await;
        assert!(
            ow_err.is_error,
            "hardlinked overwrite must fail: {}",
            ow_err.text
        );
        assert!(
            ow_err.text.contains("hardlinked file (2 links)"),
            "{}",
            ow_err.text
        );

        // 3. rename_to on hardlinked source is rejected.
        let ren_err = agyrs_edits::run_apply_edits(
            serde_json::json!({
                "edits": [{ "path": "a.txt", "rename_to": "c.txt" }]
            }),
            &dir,
            cfg,
        )
        .await;
        assert!(
            ren_err.is_error,
            "hardlinked rename must fail: {}",
            ren_err.text
        );
        assert!(
            ren_err.text.contains("hardlinked file (2 links)"),
            "{}",
            ren_err.text
        );

        // 4. Delete is also rejected while the checkpoint cannot preserve the identity.
        let del_err = agyrs_edits::run_apply_edits(
            serde_json::json!({
                "edits": [{ "path": "b.txt", "delete": true }]
            }),
            &dir,
            cfg,
        )
        .await;
        assert!(
            del_err.is_error,
            "deleting a hardlinked name must fail: {}",
            del_err.text
        );
        assert!(
            del_err.text.contains("hardlinked file (2 links)"),
            "{}",
            del_err.text
        );
        assert_eq!(
            std::fs::read_to_string(&a).expect("a intact"),
            "hello = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(&b).expect("b intact"),
            "hello = 1\n"
        );
        assert_eq!(
            agyrs_edits::query_file_identity(&a, true)
                .expect("id")
                .expect("some")
                .n_links,
            2
        );
        // After an out-of-band unlink leaves one name, editing can preserve identity.
        std::fs::remove_file(&b).expect("unlink extra name");
        let edit_ok = agyrs_edits::run_apply_edits(
            serde_json::json!({
                "edits": [{
                    "path": "a.txt",
                    "hunks": [{ "target": "hello = 1", "replacement": "hello = 2" }]
                }]
            }),
            &dir,
            cfg,
        )
        .await;
        assert!(
            !edit_ok.is_error,
            "edit after unlink failed: {}",
            edit_ok.text
        );
        assert_eq!(
            std::fs::read_to_string(&a).expect("a updated"),
            "hello = 2\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
