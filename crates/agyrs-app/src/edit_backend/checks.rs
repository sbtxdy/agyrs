use agyrs_core::paths::{canonicalize_best_effort, is_windows_unc_path, rel_posix_under};
use agyrs_edits::verify_delta::{Recording, report_selected};
use agyrs_mcp::edit_services::{diagnostic_files, ensure_verify_delta_snapshot_provider};
use agyrs_shell::output::{CheckBackend, CheckCapture, CheckFuture, CheckRequest, PendingCheck};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::sync::watch;

#[derive(Clone)]
struct CheckLink {
    audit_id: String,
    root: PathBuf,
    session: String,
    current_id: Option<String>,
    rerun: String,
}

#[derive(Default)]
pub(crate) struct AgyrsVerifyCompactor {
    roots: OnceLock<(watch::Receiver<Vec<PathBuf>>, Option<PathBuf>)>,
    links: Mutex<VecDeque<CheckLink>>,
}

impl AgyrsVerifyCompactor {
    pub(crate) fn bind_roots(
        &self,
        roots: watch::Receiver<Vec<PathBuf>>,
        default: Option<PathBuf>,
    ) {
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

impl CheckBackend for AgyrsVerifyCompactor {
    fn start<'a>(&'a self, request: CheckRequest<'a>) -> CheckFuture<'a, Option<PendingCheck>> {
        Box::pin(async move {
            let root = self.workspace(request.cwd);
            let session = agyrs_edits::resolve_session_id(&root, None);
            let record = request
                .record
                .unwrap_or_else(|| auto_record(&root, &request));
            let pending = if record {
                ensure_verify_delta_snapshot_provider();
                let identity = if request.login || request.stdin.is_some() || request.args.is_some()
                {
                    // NUL cannot occur in a plain command. The journal stores just the hash.
                    format!(
                        "\0{}",
                        json!([request.command, request.args, request.stdin, request.login])
                    )
                } else {
                    request.command.to_owned()
                };
                Some(
                    Recording::begin(
                        &root,
                        Some(&session),
                        &identity,
                        request.runtime,
                        request.cwd,
                    )
                    .await,
                )
            } else {
                None
            };
            let current_id = pending
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .map(|run| run.id().to_string());
            let rerun = agyrs_shell::audit::redact_command(request.command, request.runtime);
            let mut links = self.links.lock();
            if links.len() == 128 {
                links.pop_front();
            }
            links.push_back(CheckLink {
                audit_id: request.audit_id.into(),
                root,
                session,
                current_id,
                rerun: rerun.chars().take(384).collect(),
            });
            let Ok(run) = pending? else {
                return Some(PendingCheck {
                    id: String::new(),
                    finish: Box::new(|_| Box::pin(async { "unavailable".into() })),
                });
            };
            Some(PendingCheck {
                id: run.id().to_owned(),
                finish: Box::new(move |capture| {
                    Box::pin(async move {
                        let executed =
                            agyrs_verify::prepare_executed_verify("exec", capture.output, 0, 3600);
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
            let executed = agyrs_verify::prepare_executed_verify("exec", capture.output, 0, 3600);
            let (observation, errors) =
                agyrs_verify::delta::observe_with_samples(&executed, capture.truncated);
            let mut context = json!({"state":observation.status,"tests":observation.tests,
                "distinct":observation.fingerprints.len(),"truncated":capture.truncated,
                "errors":errors,"verification":"unavailable"});
            if let Some(link) = &link {
                context["rerun"] = json!(link.rerun);
                if let Some(id) = &link.current_id
                    && let Ok(report) = report_selected(
                        &link.root,
                        Some(&link.session),
                        None,
                        None,
                        Some(id.clone()),
                    )
                    .await
                {
                    context["verification"] = json!(report);
                }
            }
            let root = link
                .map(|link| link.root)
                .unwrap_or_else(|| self.workspace(cwd));
            let cwd = cwd.to_owned();
            let (files, summary) = tokio::task::spawn_blocking(move || {
                let files = diagnostic_files(&root, &errors);
                let mut prepared = executed.prepared;
                prepared.attach_source_context_with_budget(&cwd, 2400);
                (
                    files,
                    agyrs_verify::render_prepared_to_bytes(&prepared, 2400, 2400),
                )
            })
            .await
            .unwrap_or_default();
            context["current_source"] = files;
            context["summary"] = json!(summary);
            for key in ["summary", "current_source", "rerun", "errors"] {
                if context.to_string().len() <= budget {
                    break;
                }
                context["omitted"] = json!(true);
                context
                    .as_object_mut()
                    .expect("failure context")
                    .remove(key);
            }
            context
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_verification_root_matches_the_canonical_command_directory() {
        let dir = std::env::temp_dir();
        let root = dir.join("nested").join("..");
        let checks = AgyrsVerifyCompactor::default();
        assert_eq!(checks.workspace(&root), canonicalize_best_effort(&dir));

        let declared = PathBuf::from(dir.as_os_str().to_ascii_lowercase());
        let (_, roots) = watch::channel(vec![declared]);
        checks.bind_roots(roots, dir.parent().map(Path::to_owned));
        assert_eq!(
            checks.workspace(&dir.join("src")),
            canonicalize_best_effort(&dir)
        );
    }
}
