use agyrs_core::paths::{canonicalize_best_effort, is_windows_unc_path, rel_posix_under};
use agyrs_edits::verify_delta::{ExecInputs, Recording};
use agyrs_mcp::edit_services::{
    diagnostic_files, diagnostic_files_for_run, ensure_verify_delta_snapshot_provider,
};
use agyrs_shell::output::{CheckBackend, CheckCapture, CheckFuture, CheckRequest, PendingCheck};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::sync::watch;

#[derive(Clone)]
struct CheckLink {
    audit_id: String,
    root: PathBuf,
    run: Option<(String, String)>,
    rerun: Option<String>,
    go_test_listing: bool,
}

#[derive(Default)]
pub(crate) struct AgyrsVerifyCompactor {
    roots: OnceLock<(watch::Receiver<Vec<PathBuf>>, Option<PathBuf>)>,
    sessions: OnceLock<Arc<agyrs_edits::WorkspaceSessions>>,
    links: Mutex<VecDeque<CheckLink>>,
}

impl AgyrsVerifyCompactor {
    pub(crate) fn bind_roots(
        &self,
        roots: watch::Receiver<Vec<PathBuf>>,
        default: Option<PathBuf>,
        sessions: Arc<agyrs_edits::WorkspaceSessions>,
    ) {
        let _ = self.sessions.set(sessions);
        let _ = self.roots.set((roots, default));
    }

    fn workspace(&self, cwd: &Path) -> PathBuf {
        let canonical_cwd = canonicalize_best_effort(cwd);
        let Some((roots, default)) = self.roots.get() else {
            return canonical_cwd;
        };
        // Release the watch borrow before resolving junctions. Skip unrelated network roots.
        let roots = roots.borrow().clone();
        roots
            .iter()
            .chain(default)
            .filter(|root| {
                !is_windows_unc_path(&root.to_string_lossy())
                    || rel_posix_under(root, cwd).is_some()
                    || rel_posix_under(root, &canonical_cwd).is_some()
            })
            .map(|root| canonicalize_best_effort(root))
            .filter(|root| rel_posix_under(root, &canonical_cwd).is_some())
            .max_by_key(|root| root.components().count())
            .unwrap_or(canonical_cwd)
    }
}

fn auto_record(root: &Path, request: &CheckRequest<'_>) -> bool {
    // A workspace selects exact Bash checks. Extra inputs or a different runtime require
    // explicit recording, even when the command happens to have the same display text.
    if request.runtime != "bash"
        || request.login
        || request.stdin.is_some()
        || request.args.is_some()
    {
        return false;
    }
    let Ok(raw) = std::env::var("AGYRS_VERIFY_COMMANDS") else {
        return false;
    };
    let Ok(config) = serde_json::from_str::<BTreeMap<PathBuf, Vec<String>>>(&raw) else {
        return false;
    };
    config.iter().any(|(dir, commands)| {
        dir.is_absolute()
            && canonicalize_best_effort(dir) == root
            && commands.iter().any(|command| command == request.command)
    })
}

async fn begin_recording(
    sessions: &agyrs_edits::WorkspaceSessions,
    root: &Path,
    request: &CheckRequest<'_>,
) -> Result<(String, Recording), String> {
    let session = sessions.resolve(root, None)?;
    ensure_verify_delta_snapshot_provider();
    let run = Recording::begin_exec(
        root,
        Some(&session),
        request.command,
        request.runtime,
        request.cwd,
        ExecInputs {
            args: request.args,
            stdin: request.stdin,
            login: request.login,
        },
    )
    .await?;
    Ok((session, run))
}

// A redacted or partial command can do something different from the original check.
fn rerun_command(request: &CheckRequest<'_>) -> Option<String> {
    if request.args.is_some()
        || request.stdin.is_some()
        || request.login
        || request.command.chars().nth(384).is_some()
    {
        return None;
    }
    let preview = agyrs_shell::audit::redact_command(request.command, request.runtime);
    (preview == request.command).then_some(preview)
}

impl CheckBackend for AgyrsVerifyCompactor {
    fn start<'a>(&'a self, request: CheckRequest<'a>) -> CheckFuture<'a, Option<PendingCheck>> {
        Box::pin(async move {
            let root = self.workspace(request.cwd);
            let record = request
                .record
                .unwrap_or_else(|| auto_record(&root, &request));
            let scope = record.then(|| self.sessions.get_or_init(Arc::default).for_request());
            let pending = if let Some(sessions) = &scope {
                Some(begin_recording(sessions, &root, &request).await)
            } else {
                None
            };
            let run = pending
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .map(|(session, run)| (session.clone(), run.id().to_owned()));
            let rerun = rerun_command(&request);
            let go_test_listing =
                agyrs_verify::runner::go_test_listing(request.command, request.args);
            let mut links = self.links.lock();
            if links.len() == 128 {
                links.pop_front();
            }
            links.push_back(CheckLink {
                audit_id: request.audit_id.into(),
                root,
                run,
                rerun,
                go_test_listing,
            });
            let Ok((_, run)) = pending? else {
                return Some(PendingCheck {
                    id: String::new(),
                    finish: Box::new(|_| Box::pin(async { "unavailable".into() })),
                });
            };
            Some(PendingCheck {
                id: run.id().to_owned(),
                finish: Box::new(move |capture| {
                    Box::pin(async move {
                        // The job observer owns the reservation through the final journal write.
                        let _scope = scope;
                        let mut executed =
                            agyrs_verify::prepare_executed_verify("exec", capture.output, 0, 3600);
                        if go_test_listing {
                            executed.mark_test_listing();
                        }
                        let observation =
                            agyrs_verify::delta::observe(&executed, capture.truncated);
                        run.finish_status(observation)
                            .await
                            .unwrap_or_else(|_| "unavailable".into())
                    })
                }),
            })
        })
    }

    fn failure_context<'a>(
        &'a self,
        cwd: &'a Path,
        audit_id: Option<&'a str>,
        capture: CheckCapture,
        budget: usize,
    ) -> CheckFuture<'a, Value> {
        Box::pin(async move {
            let link = self
                .links
                .lock()
                .iter()
                .find(|link| Some(link.audit_id.as_str()) == audit_id)
                .cloned();
            let mut executed =
                agyrs_verify::prepare_executed_verify("exec", capture.output, 0, 3600);
            if link.as_ref().is_some_and(|link| link.go_test_listing) {
                executed.mark_test_listing();
            }
            let (observation, errors) =
                agyrs_verify::delta::observe_with_samples(&executed, capture.truncated);
            let mut context = json!({"state":observation.status,"tests":observation.tests,
                "distinct":observation.fingerprints.len(),"truncated":capture.truncated,
                "errors":errors,"verification":"unavailable"});
            let (root, run) = if let Some(link) = link {
                if let Some(command) = link.rerun {
                    context["rerun"] = json!(command);
                }
                (link.root, link.run)
            } else {
                (self.workspace(cwd), None)
            };
            let cwd = cwd.to_owned();
            let (files, report, summary) = tokio::task::spawn_blocking(move || {
                let (files, report) = match run {
                    Some((session, id)) => {
                        diagnostic_files_for_run(&root, &cwd, &errors, &session, &id)
                    }
                    None => (diagnostic_files(&root, &cwd, &errors), None),
                };
                let mut prepared = executed.prepared;
                prepared.attach_source_context_with_budget(&cwd, 2400);
                (
                    files,
                    report,
                    agyrs_verify::render_prepared_to_bytes(&prepared, 2400, 2400),
                )
            })
            .await
            .unwrap_or_default();
            if let Some(report) = report {
                context["verification"] = json!(report);
            }
            context["current_source"] = files;
            context["summary"] = json!(summary);
            for key in ["summary", "current_source", "rerun", "errors"] {
                if context.to_string().len() <= budget {
                    return context;
                }
                context["omitted"] = json!(true);
                context
                    .as_object_mut()
                    .expect("failure context")
                    .remove(key);
            }
            if let Some(state) = context["verification"].get("state")
                && context.to_string().len() > budget
            {
                context["verification"] = json!({"state":state});
            }
            context
        })
    }
}

#[cfg(test)]
#[path = "../../../../tests/isolated_plugin_data.rs"]
mod isolated_plugin_data;

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::process::ExecOutput;
    use agyrs_core::rev::sha256_hex;
    use std::env;
    use std::fs;

    struct LogWorkspace {
        root: PathBuf,
        cwd: PathBuf,
    }

    impl LogWorkspace {
        fn new(root: PathBuf) -> Self {
            let cwd = root.join("src");
            fs::create_dir(&root).expect("create workspace");
            let workspace = Self { root, cwd };
            fs::create_dir(&workspace.cwd).expect("create src");
            fs::write(workspace.cwd.join("lib.rs"), "missing();").expect("seed");
            workspace
        }
    }

    impl Drop for LogWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn check_request<'a>(cwd: &'a Path, audit_id: &'a str, record: bool) -> CheckRequest<'a> {
        CheckRequest {
            cwd,
            audit_id,
            runtime: "bash",
            command: "cargo check",
            args: None,
            stdin: None,
            login: false,
            record: Some(record),
        }
    }

    #[test]
    fn rerun_requires_a_complete_unredacted_command() {
        let args = ["check.js".to_owned()];
        let long = "x".repeat(385);
        let mut request = check_request(Path::new("."), "preview", false);
        assert_eq!(rerun_command(&request).as_deref(), Some("cargo check"));
        request.command = &long;
        assert!(rerun_command(&request).is_none());
        request.command = "node";
        request.args = Some(&args);
        assert!(rerun_command(&request).is_none());
        request.args = None;
        request.stdin = Some("input");
        assert!(rerun_command(&request).is_none());
        request.stdin = None;
        request.runtime = "python";
        assert!(rerun_command(&request).is_none());
    }

    fn failed_capture() -> CheckCapture {
        CheckCapture {
            output: ExecOutput {
                stdout: String::new(),
                stderr: "error[E0425]: missing name\n --> src/lib.rs:1:1\n".into(),
                exit_code: Some(101),
                timed_out: false,
                error: None,
            },
            truncated: false,
        }
    }

    #[tokio::test]
    async fn recorded_exec_test_selector_cannot_resolve_a_replaced_failure() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let ws = LogWorkspace::new(env::temp_dir().join("workspace"));
        let checks = AgyrsVerifyCompactor::default();
        let args =
            ["--test", "--test-reporter=tap", "--test-name-pattern=smoke"].map(str::to_owned);
        for (command, args, login, filtered) in [
            ("node.exe", Some(&args[..]), false, true),
            ("node.exe", Some(&args[..2]), false, false),
            ("node --test --test-name-pattern=smoke", None, true, true),
            ("node --test", None, false, false),
        ] {
            let record = async |audit_id: &str, failed: bool| {
                let pending = checks
                    .start(CheckRequest {
                        command,
                        runtime: if args.is_some() { "native" } else { "bash" },
                        args,
                        login,
                        stdin: (!filtered).then_some("unrelated --test-only input"),
                        ..check_request(&ws.root, audit_id, true)
                    })
                    .await
                    .expect("start recording");
                let (item, pass, fail) = if failed {
                    ("not ok 1 - smokeOld", 0, 1)
                } else if filtered {
                    ("ok 1 - smokeNew", 1, 0)
                } else {
                    ("ok 1 - smokeOld", 1, 0)
                };
                let capture = CheckCapture {
                    output: ExecOutput {
                        stdout: format!(
                            "TAP version 13\n{item}\n1..1\n# tests 1\n# pass {pass}\n# fail {fail}\n# cancelled 0\n# skipped 0\n# todo 0\n"
                        ),
                        stderr: String::new(),
                        exit_code: Some(fail),
                        timed_out: false,
                        error: None,
                    },
                    truncated: false,
                };
                let status = (pending.finish)(capture).await;
                assert_eq!(status, if failed { "failed" } else { "passed" });
                pending.id
            };
            let baseline = record("before", true).await;
            let current = record("after", false).await;
            let report = agyrs_edits::verify_delta::report_selected(
                &ws.root,
                Some("default"),
                None,
                Some(baseline),
                Some(current),
            )
            .await
            .expect("compare recorded checks");
            assert_eq!(report.test_count, Some(1));
            if filtered {
                assert_eq!(report.state, "incomplete");
                assert!(report.summary.is_none());
            } else {
                assert_eq!(report.state, "compared");
                assert_eq!(report.summary.expect("complete comparison").resolved, 1);
            }
        }
    }

    #[tokio::test]
    async fn only_pending_recordings_hold_default_scopes() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let ws = LogWorkspace::new(env::temp_dir().join("workspace"));
        let checks = AgyrsVerifyCompactor::default();
        let (_, roots) = watch::channel(vec![ws.root.clone()]);
        let sessions = Arc::new(agyrs_edits::WorkspaceSessions::default());
        let leases = Arc::new(());
        let probe = Arc::downgrade(&leases);
        sessions.set_default_scope_guard(Some(Arc::new(move |_| {
            Ok(Some(Box::new(Arc::clone(&leases))))
        })));
        checks.bind_roots(roots, None, sessions);
        let start = |record| checks.start(check_request(&ws.cwd, "check", record));
        assert!(start(false).await.is_none());
        assert_eq!(probe.strong_count(), 1);
        let pending = start(true).await.expect("recorded check");
        assert_eq!(probe.strong_count(), 2);
        assert_eq!((pending.finish)(failed_capture()).await, "failed");
        assert_eq!(probe.strong_count(), 1);
        drop(start(true).await.expect("cancelled check"));
        assert_eq!(probe.strong_count(), 1);
    }

    #[tokio::test]
    async fn failure_context_refreshes_the_linked_run_and_diagnostic_digest_together() {
        if !isolated_plugin_data::in_child() {
            return;
        }
        let ws = LogWorkspace::new(env::temp_dir().join("workspace"));
        let checks = AgyrsVerifyCompactor::default();
        let (_, roots) = watch::channel(vec![ws.root.clone()]);
        checks.bind_roots(roots, None, Arc::default());
        let record = async |audit_id: &str| {
            let pending = checks
                .start(check_request(&ws.cwd, audit_id, true))
                .await
                .expect("start recording");
            assert_eq!((pending.finish)(failed_capture()).await, "failed");
            pending.id
        };
        let baseline = record("baseline").await;
        let current = record("selected").await;
        record("later").await;
        let read =
            |budget| checks.failure_context(&ws.cwd, Some("selected"), failed_capture(), budget);
        let small_before = read(180).await;
        let before = read(9800).await;
        assert!(before.get("omitted").is_none());
        assert_eq!(before["verification"]["state"], "compared");
        assert_eq!(before["verification"]["current"], current);
        assert_eq!(before["verification"]["baseline"], baseline);
        assert_eq!(before["verification"]["summary"]["complete"], true);
        let initial = &before["current_source"]["files"][0];
        assert_eq!(initial["path"], "src/lib.rs");
        assert_eq!(initial["sha256"], sha256_hex(b"missing();"));

        fs::write(ws.cwd.join("lib.rs"), "changed();").expect("external edit");
        let after = read(9800).await;
        assert!(after.get("omitted").is_none());
        assert_eq!(after["verification"]["state"], "stale");
        assert_eq!(after["verification"]["current"], current);
        let changed = &after["current_source"]["files"][0];
        assert_eq!(changed["path"], "src/lib.rs");
        assert_eq!(changed["sha256"], sha256_hex(b"changed();"));

        let small_after = read(180).await;

        for (small, state) in [(small_before, "compared"), (small_after, "stale")] {
            assert_eq!(small["omitted"], true);
            assert_eq!(small["verification"]["state"], state);
            assert!(small.to_string().len() <= 180, "{small}");
        }
    }

    #[tokio::test]
    async fn failure_context_only_attributes_unique_diagnostic_paths() {
        let root = env::temp_dir().join(format!("agyrs-log-diagnostic-{}", std::process::id()));
        let ws = LogWorkspace::new(root);
        let checks = AgyrsVerifyCompactor::default();
        let (_, roots) = watch::channel(vec![ws.root.clone()]);
        checks.bind_roots(roots, None, Arc::default());
        let read = |path: &Path| {
            let mut capture = failed_capture();
            capture.output.stderr =
                format!("error[E0425]: missing name\n --> {}:1:1\n", path.display());
            checks.failure_context(&ws.cwd, None, capture, 9800)
        };
        let relative = Path::new("lib.rs");
        let unique = read(relative).await;
        assert_eq!(unique["current_source"]["files"][0]["path"], "src/lib.rs");

        fs::write(ws.root.join(relative), "unrelated();").expect("same basename at root");
        let ambiguous = read(relative).await;
        assert_eq!(ambiguous["current_source"]["files"], json!([]));
        let absolute = read(&ws.cwd.join(relative)).await;
        assert_eq!(
            absolute["current_source"]["files"],
            unique["current_source"]["files"]
        );
        let outside = read(&ws.root.parent().unwrap().join(relative)).await;
        assert_eq!(outside["current_source"]["files"], json!([]));
    }

    #[tokio::test]
    async fn failure_context_without_record_uses_linked_or_current_root_and_honors_budget() {
        let root = env::temp_dir().join(format!("agyrs-log-unrecorded-{}", std::process::id()));
        let ws = LogWorkspace::new(root);
        fs::write(ws.root.join("lib.rs"), "unrelated();").expect("same basename at root");
        let checks = AgyrsVerifyCompactor::default();
        let (sender, roots) = watch::channel(vec![ws.root.clone()]);
        checks.bind_roots(roots, None, Arc::default());
        let pending = checks
            .start(check_request(&ws.cwd, "unrecorded", false))
            .await;
        assert!(pending.is_none());
        sender.send(vec![ws.cwd.clone()]).expect("change roots");
        let linked = checks
            .failure_context(&ws.cwd, Some("unrecorded"), failed_capture(), 9800)
            .await;
        assert_eq!(linked["verification"], "unavailable");
        assert_eq!(linked["rerun"], "cargo check");
        assert_eq!(
            linked["current_source"]["files"].as_array().unwrap().len(),
            1
        );
        assert_eq!(linked["current_source"]["files"][0]["path"], "src/lib.rs");
        // The relative path in the original error is now outside the inventory
        // of the selected root. A basename alone cannot identify the source.
        let missing = checks
            .failure_context(&ws.cwd, None, failed_capture(), 9800)
            .await;
        assert_eq!(missing["current_source"]["files"], json!([]));
        let mut absolute = failed_capture();
        absolute.output.stderr = format!(
            "error[E0425]: missing name\n --> {}:1:1\n",
            ws.cwd.join("lib.rs").display()
        );
        let unlinked = checks.failure_context(&ws.cwd, None, absolute, 9800).await;
        assert_eq!(unlinked["verification"], "unavailable");
        assert!(unlinked.get("rerun").is_none());
        assert_eq!(unlinked["current_source"]["files"][0]["path"], "lib.rs");
        let small = checks
            .failure_context(&ws.cwd, None, failed_capture(), 180)
            .await;
        assert_eq!(small["omitted"], true);
        assert!(small.get("current_source").is_none());
        assert!(small.to_string().len() <= 180);
    }

    #[test]
    fn selected_verification_root_matches_the_canonical_command_directory() {
        let dir = std::env::temp_dir();
        let root = dir.join("nested").join("..");
        let checks = AgyrsVerifyCompactor::default();
        assert_eq!(checks.workspace(&root), canonicalize_best_effort(&dir));

        let declared = PathBuf::from(dir.as_os_str().to_ascii_lowercase());
        let (_, roots) = watch::channel(vec![declared]);
        checks.bind_roots(roots, dir.parent().map(Path::to_owned), Arc::default());
        assert_eq!(
            checks.workspace(&dir.join("src")),
            canonicalize_best_effort(&dir)
        );
    }
}
