//! Checkpoint command request parsing and execution (`mark`, `list`, `diff`, `rollback`).

use super::{CHECKPOINT_KEYS, Session, parse_id, registry, resolve_scope, restore};
use crate::commit::transaction::commit_mutex;
use crate::lock_diagnostics::LockConflicts;
use crate::services::LockDiagnostics;
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

#[cfg(test)]
use super::registry::with_session_in;

fn deserialize_null_default_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) struct Request {
    pub(super) action: Action,
    #[serde(rename = "cwd")]
    pub(super) _cwd: Option<String>,
    pub(super) label: Option<String>,
    pub(super) target: Option<String>,
    pub(super) paths: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    pub(super) dry_run: bool,
    #[serde(default, deserialize_with = "deserialize_null_default_bool")]
    pub(super) force: bool,
    pub(super) session_id: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action {
    Mark,
    List,
    Diff,
    Rollback,
}

pub(super) fn mark_label_in_session(
    s: &mut Session,
    canon_root: &Path,
    label: Option<String>,
) -> Result<String, String> {
    let label = label
        .filter(|s| {
            !s.trim().is_empty()
                && s.len() <= 128
                && !s.chars().any(char::is_control)
                && parse_id(s).is_none()
                && !matches!(s.as_str(), "initial" | "last")
        })
        .ok_or_else(|| {
            "mark requires a label of 1-128 bytes distinct from a transaction ID or reserved target (\"initial\" or \"last\")"
                .to_string()
        })?;
    if s.labels.len() >= 1024 {
        return Err("Session checkpoint label limit reached".into());
    }
    let key = (canon_root.to_owned(), label.clone());
    if s.labels.contains_key(&key) {
        return Err(format!("Checkpoint '{label}' already exists"));
    }
    let id = s
        .records
        .iter()
        .rev()
        .find(|r| r.root == canon_root && !s.pending.contains(&r.id))
        .map_or(s.floor, |r| r.id.max(s.floor));
    s.labels.insert(key, id);
    s.write_meta_locked().map_err(|e| e.to_string())?;
    Ok(format!("Marked {label} at t{id:03}"))
}

enum PreparedCheckpointWork {
    Early(String),
    Snapshot(restore::SessionSnapshot),
}

impl Request {
    fn validate_shape(&self) -> Result<(), String> {
        if self.action != Action::Rollback && (self.force || self.dry_run) {
            return Err("dry_run and force apply only to rollback".into());
        }
        if !matches!(self.action, Action::Rollback | Action::Diff) && self.paths.is_some() {
            return Err("paths applies only to diff or rollback".into());
        }
        if self.action != Action::Mark && self.label.is_some() {
            return Err("label applies only to mark".into());
        }
        if matches!(self.action, Action::List | Action::Mark) && self.target.is_some() {
            return Err("target applies only to diff or rollback".into());
        }
        if let Some(ref sid) = self.session_id
            && (sid.trim().is_empty() || sid.chars().any(char::is_control))
        {
            return Err("session_id must be a non-empty string without control characters".into());
        }
        Ok(())
    }

    fn execute_detached(
        self,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.validate_shape()?;
        let canon_root = scope.canon_root;
        let explicit_sid = self.session_id.as_deref().map(str::trim);
        let ckpt_scope = resolve_scope(canon_root, explicit_sid);
        match self.action {
            Action::Mark => {
                let label = self.label;
                registry::with_session_for_scope(canon_root, explicit_sid, |s| {
                    mark_label_in_session(s, canon_root, label)
                })
            }
            Action::List => registry::with_session_for_scope(canon_root, explicit_sid, |s| {
                Ok(s.list(canon_root))
            }),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .as_deref()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                let is_rollback = self.action == Action::Rollback;
                let force = self.force;
                // Extract the snapshot while briefly holding SESSIONS, then release locks before
                // waiting on cross-process file locks, reading disk files, or writing commits.
                let prepared = registry::with_session_for_scope(canon_root, explicit_sid, |s| {
                    let id = s.resolve(canon_root, target)?;
                    let (changes, range) =
                        restore::since_selected(s, canon_root, id, selected, force, is_rollback)?;
                    if changes.is_empty()
                        && let Some(hint) = s.previous_baseline_hint(canon_root, id)
                    {
                        return Ok(PreparedCheckpointWork::Early(if !is_rollback {
                            format!("No changes since t{id:03}. {hint}")
                        } else {
                            format!("No changes to restore. {hint}")
                        }));
                    }
                    Ok(PreparedCheckpointWork::Snapshot(
                        restore::snapshot_from_session(s, changes, range),
                    ))
                })?;

                let snapshot = match prepared {
                    PreparedCheckpointWork::Early(msg) => return Ok(msg),
                    PreparedCheckpointWork::Snapshot(snap) => snap,
                };
                if !is_rollback {
                    restore::summarize_snapshot(
                        &snapshot.dir,
                        snapshot.limit,
                        &snapshot.changes,
                        max_bytes,
                    )
                } else {
                    match restore::execute_rollback_snapshot(
                        &snapshot,
                        scope,
                        restore::RollbackOptions {
                            force: self.force,
                            dry_run: self.dry_run,
                            range: snapshot.range,
                        },
                        config,
                        locks,
                    )? {
                        restore::RollbackExecOutcome::NoOp(msg)
                        | restore::RollbackExecOutcome::DryRun(msg) => Ok(msg),
                        restore::RollbackExecOutcome::Committed(committed) => {
                            let suffix = registry::record_rollback_for_scope(
                                &ckpt_scope,
                                &snapshot.dir,
                                canon_root,
                                &committed.plans,
                                &committed.created_dirs,
                                &committed.remove_dirs,
                            );
                            Ok(restore::format_rollback_committed(committed, &suffix))
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn execute_detached_in(
        self,
        store: &parking_lot::Mutex<Option<Session>>,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.validate_shape()?;
        let canon_root = scope.canon_root;
        match self.action {
            Action::Mark => {
                let label = self.label;
                with_session_in(store, Some(canon_root), |s| {
                    mark_label_in_session(s, canon_root, label)
                })
            }
            Action::List => with_session_in(store, Some(canon_root), |s| Ok(s.list(canon_root))),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .as_deref()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                let is_rollback = self.action == Action::Rollback;
                let force = self.force;
                let prepared = with_session_in(store, Some(canon_root), |s| {
                    let id = s.resolve(canon_root, target)?;
                    let (changes, range) =
                        restore::since_selected(s, canon_root, id, selected, force, is_rollback)?;
                    if changes.is_empty()
                        && let Some(hint) = s.previous_baseline_hint(canon_root, id)
                    {
                        return Ok(PreparedCheckpointWork::Early(if !is_rollback {
                            format!("No changes since t{id:03}. {hint}")
                        } else {
                            format!("No changes to restore. {hint}")
                        }));
                    }
                    Ok(PreparedCheckpointWork::Snapshot(
                        restore::snapshot_from_session(s, changes, range),
                    ))
                })?;
                let snapshot = match prepared {
                    PreparedCheckpointWork::Early(msg) => return Ok(msg),
                    PreparedCheckpointWork::Snapshot(snap) => snap,
                };
                if !is_rollback {
                    restore::summarize_snapshot(
                        &snapshot.dir,
                        snapshot.limit,
                        &snapshot.changes,
                        max_bytes,
                    )
                } else {
                    match restore::execute_rollback_snapshot(
                        &snapshot,
                        scope,
                        restore::RollbackOptions {
                            force: self.force,
                            dry_run: self.dry_run,
                            range: snapshot.range,
                        },
                        config,
                        locks,
                    )? {
                        restore::RollbackExecOutcome::NoOp(msg)
                        | restore::RollbackExecOutcome::DryRun(msg) => Ok(msg),
                        restore::RollbackExecOutcome::Committed(committed) => {
                            let suffix = {
                                let mut guard = store.lock();
                                match guard.as_mut() {
                                    Some(session) if session.dir == snapshot.dir => {
                                        match session.record(
                                            canon_root,
                                            &committed.plans,
                                            &committed.created_dirs,
                                            &committed.remove_dirs,
                                        ) {
                                            Ok(id) => format!(" [tx: t{id:03}]"),
                                            Err(e) => format!(" [checkpoint unavailable: {e}]"),
                                        }
                                    }
                                    _ => " [checkpoint unavailable: Checkpoint session changed]"
                                        .to_string(),
                                }
                            };
                            Ok(restore::format_rollback_committed(committed, &suffix))
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn execute(
        self,
        s: &mut Session,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        self.validate_shape()?;
        let canon_root = scope.canon_root;
        match self.action {
            Action::Mark => mark_label_in_session(s, canon_root, self.label),
            Action::List => Ok(s.list(canon_root)),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .as_deref()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                let id = s.resolve(canon_root, target)?;
                let (changes, range) = restore::since_selected(
                    s,
                    canon_root,
                    id,
                    selected,
                    self.force,
                    self.action == Action::Rollback,
                )?;
                if changes.is_empty()
                    && let Some(hint) = s.previous_baseline_hint(canon_root, id)
                {
                    return Ok(if self.action == Action::Diff {
                        format!("No changes since t{id:03}. {hint}")
                    } else {
                        format!("No changes to restore. {hint}")
                    });
                }
                let snapshot = restore::snapshot_from_session(s, changes, range);
                if self.action == Action::Diff {
                    restore::summarize_snapshot(
                        &snapshot.dir,
                        snapshot.limit,
                        &snapshot.changes,
                        max_bytes,
                    )
                } else {
                    match restore::execute_rollback_snapshot(
                        &snapshot,
                        scope,
                        restore::RollbackOptions {
                            force: self.force,
                            dry_run: self.dry_run,
                            range: snapshot.range,
                        },
                        config,
                        locks,
                    )? {
                        restore::RollbackExecOutcome::NoOp(msg)
                        | restore::RollbackExecOutcome::DryRun(msg) => Ok(msg),
                        restore::RollbackExecOutcome::Committed(committed) => {
                            let suffix = match s.record(
                                canon_root,
                                &committed.plans,
                                &committed.created_dirs,
                                &committed.remove_dirs,
                            ) {
                                Ok(id) => format!(" [tx: t{id:03}]"),
                                Err(e) => format!(" [checkpoint unavailable: {e}]"),
                            };
                            Ok(restore::format_rollback_committed(committed, &suffix))
                        }
                    }
                }
            }
        }
    }
}

/// Executes a checkpoint action in the same resident session as apply_edits.
pub async fn run_checkpoint(args: Value, base_cwd: &Path, config: ToolRuntimeConfig) -> ToolOutput {
    run_checkpoint_with_services(args, base_cwd, config, &[], None).await
}

/// Executes a checkpoint action with additional authorized writable roots and optional host lock diagnostics.
pub async fn run_checkpoint_with_services(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
    lock_diagnostics: Option<&dyn LockDiagnostics>,
) -> ToolOutput {
    run_checkpoint_inner(
        args,
        base_cwd,
        config,
        crate::commit::fs_ops::is_outside_cwd_write_allowed(),
        extra_writable_dirs.to_vec(),
        lock_diagnostics,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_checkpoint_with_outside_cwd(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
) -> ToolOutput {
    run_checkpoint_inner(args, base_cwd, config, allow_outside_cwd, Vec::new(), None).await
}

async fn run_checkpoint_inner(
    mut args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
    extra_writable_dirs: Vec<PathBuf>,
    lock_diagnostics: Option<&dyn LockDiagnostics>,
) -> ToolOutput {
    if let Some(obj) = args.as_object_mut() {
        for key in agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS {
            obj.remove(*key);
        }
        let unknown =
            agyrs_core::args::collect_unknown_key_errors(obj, CHECKPOINT_KEYS, &[], &[], "");
        if !unknown.is_empty() {
            return ToolOutput::err(format!(
                "Invalid checkpoint request: {}",
                unknown.join("; ")
            ));
        }
    }
    let req = match serde_json::from_value::<Request>(args) {
        Ok(req) => req,
        Err(e) => return ToolOutput::err(format!("Invalid checkpoint request: {e}")),
    };
    if config.workspace_engine.is_none() {
        return ToolOutput::err(
            "Checkpoint requires a resident MCP session. Connect with agyrs mcp --ipc.",
        );
    }
    let (norm_cwd, canon_cwd) = crate::commit::fs_ops::anchor_workspace_boundary(base_cwd);
    let max_bytes = config.inline_max_bytes;
    let conflicts = LockConflicts::default();
    let conflicts_bg = conflicts.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _commit = commit_mutex().blocking_lock();
        let scope = restore::RestoreScope {
            norm_root: &norm_cwd,
            canon_root: &canon_cwd,
            allow_outside_cwd,
            extra_writable_dirs: &extra_writable_dirs,
        };
        req.execute_detached(scope, max_bytes, config, &conflicts_bg)
    })
    .await;
    let out = match result {
        Ok(Ok(msg)) => ToolOutput::ok(msg),
        Ok(Err(err)) => ToolOutput::err(err),
        Err(e) => ToolOutput::err(format!("Checkpoint task failed: {e}")),
    };
    let out = clamp_output_to_bytes(out, max_bytes);
    conflicts.annotate(out, lock_diagnostics, max_bytes).await
}
