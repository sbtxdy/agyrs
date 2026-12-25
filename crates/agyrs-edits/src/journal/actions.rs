//! Checkpoint command request parsing and execution (`mark`, `list`, `diff`, `rollback`).

use super::{CHECKPOINT_KEYS, Session, parse_id, registry, resolve_scope, restore};
use crate::commit::file_lock::{CommitGuard, CommitReservation, dispatch_commit, exclusive_commit};
use crate::lock_diagnostics::LockConflicts;
use crate::services::LockDiagnostics;
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

type MarkCapture = fn(&Path) -> Vec<u8>;

fn cancelled_rollback() -> (ToolOutput, crate::MutationSet) {
    let out = ToolOutput::err("Checkpoint rollback cancelled before commit. [effects: none]");
    (
        crate::without_edits(out, false),
        crate::MutationSet::default(),
    )
}

const FIRST_WRITE: &str = "first-write";

/// Capture outside the commit/file locks, then publish under the commit guard. A competing
/// writer can establish the label first; never move an existing restore point.
pub(crate) struct AutoMark {
    starting_tx: Option<u64>,
    inventory: Vec<u8>,
    baseline: Option<super::delta::Mark>,
}

impl AutoMark {
    pub(crate) fn prepare(
        root: &Path,
        sid: Option<&str>,
        capture: Option<MarkCapture>,
    ) -> Result<Self, String> {
        let starting_tx = registry::with_session_for_scope(root, sid, |session| {
            let exists = session
                .labels
                .contains_key(&(root.to_owned(), FIRST_WRITE.into()));
            Ok((!exists && session.pending.lock().is_empty()).then_some(session.latest))
        })?;
        let inventory = starting_tx
            .and(capture)
            .map(|capture| capture(root))
            .unwrap_or_default();
        let baseline =
            starting_tx.and_then(|_| super::delta::Mark::prepare(root, sid, FIRST_WRITE));
        Ok(Self {
            starting_tx,
            inventory,
            baseline,
        })
    }

    pub(crate) fn publish(self, root: &Path, sid: Option<&str>) -> Result<String, String> {
        registry::with_session_for_scope(root, sid, |session| {
            let label = FIRST_WRITE.to_owned();
            if let Some(id) = session.labels.get(&(root.to_owned(), label.clone())) {
                if *id < session.floor {
                    return Err(format!("existing {FIRST_WRITE} anchor t{id:03} expired"));
                }
                return Ok(format!("existing {FIRST_WRITE} at t{id:03}"));
            }
            let consistent =
                self.starting_tx == Some(session.latest) && session.pending.lock().is_empty();
            let inventory = if consistent {
                self.inventory
            } else {
                Vec::new()
            };
            let text = mark_with_proof(session, root, Some(label), inventory)?;
            let pinned = consistent
                && self
                    .baseline
                    .is_some_and(|mark| mark.pin(session, root).unwrap_or(false));
            Ok(format!("{text} {}", baseline_status(pinned)))
        })
    }
}

fn baseline_status(pinned: bool) -> &'static str {
    if pinned {
        "[verify_baseline=pinned]"
    } else {
        "[verify_baseline=unavailable]"
    }
}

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
    pub(super) plan_rev: Option<String>,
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

#[cfg(test)]
pub(super) fn mark_label_in_session(
    s: &mut Session,
    canon_root: &Path,
    label: Option<String>,
) -> Result<String, String> {
    mark_with_proof(s, canon_root, label, Vec::new())
}

pub(super) fn mark_with_proof(
    s: &mut Session,
    canon_root: &Path,
    label: Option<String>,
    evidence: Vec<u8>,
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
        .find(|r| r.root == canon_root && !s.pending.lock().contains(&r.id))
        .map_or(s.floor, |r| r.id.max(s.floor));
    let previous_proofs = s.proofs.clone();
    s.labels.insert(key.clone(), id);
    let inventory = s.store_proof(&label, id, &evidence);
    if let Err(err) = s.write_meta_locked() {
        s.labels.remove(&key);
        s.proofs = previous_proofs;
        return Err(err.to_string());
    }
    Ok(format!(
        "Marked {label} at t{id:03} [rollback=retained, inventory={inventory}]"
    ))
}

enum PreparedCheckpointWork {
    Early(String),
    Snapshot(restore::SessionSnapshot),
}

enum PreparedInputs {
    Mark(Option<String>, Vec<u8>),
    List,
    Inspect {
        target: String,
        selected: Option<BTreeSet<String>>,
        is_rollback: bool,
        force: bool,
    },
}

impl PreparedInputs {
    fn into_work(
        self,
        s: &mut Session,
        canon_root: &Path,
    ) -> Result<PreparedCheckpointWork, String> {
        match self {
            Self::Mark(label, evidence) => {
                mark_with_proof(s, canon_root, label, evidence).map(PreparedCheckpointWork::Early)
            }
            Self::List => Ok(PreparedCheckpointWork::Early(s.list(canon_root))),
            Self::Inspect {
                target,
                selected,
                is_rollback,
                force,
            } => {
                let id = s.resolve(canon_root, &target)?;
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
            }
        }
    }
}

#[cfg(test)]
fn format_record_suffix(
    session: &mut Session,
    canon_root: &Path,
    committed: &restore::RollbackCommitted,
) -> String {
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

impl Request {
    fn validate_shape(&self) -> Result<(), String> {
        if self.plan_rev.is_some() && (self.action != Action::Rollback || self.dry_run) {
            return Err("plan_rev applies only to a rollback after dry_run".into());
        }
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

    fn prepare_inputs(
        &mut self,
        scope: restore::RestoreScope<'_>,
    ) -> Result<PreparedInputs, String> {
        self.validate_shape()?;
        match self.action {
            Action::Mark => Ok(PreparedInputs::Mark(self.label.take(), Vec::new())),
            Action::List => Ok(PreparedInputs::List),
            Action::Rollback | Action::Diff => {
                let target = self
                    .target
                    .clone()
                    .ok_or("target must name a checkpoint or transaction")?;
                let selected = restore::resolve_selected_keys(scope, self.paths.as_deref())?;
                Ok(PreparedInputs::Inspect {
                    target,
                    selected,
                    is_rollback: self.action == Action::Rollback,
                    force: self.force,
                })
            }
        }
    }

    fn finish_prepared(
        &self,
        scope: restore::RestoreScope<'_>,
        cancel: Option<&CancellationToken>,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
        prepared: PreparedCheckpointWork,
        record_committed: impl FnOnce(&Path, &restore::RollbackCommitted) -> String,
    ) -> Result<(ToolOutput, crate::MutationSet), String> {
        let snapshot = match prepared {
            PreparedCheckpointWork::Early(_) if self.plan_rev.is_some() => {
                return Err(restore::STALE_PLAN.into());
            }
            PreparedCheckpointWork::Early(msg) => {
                return Ok((ToolOutput::ok(msg), crate::MutationSet::default()));
            }
            PreparedCheckpointWork::Snapshot(snap) => snap,
        };
        if self.action == Action::Diff {
            restore::summarize_snapshot(&snapshot, config.inline_max_bytes)
                .map(|text| (ToolOutput::ok(text), crate::MutationSet::default()))
        } else {
            let mut changed_paths = Vec::new();
            let mut committed_details = None;
            let (out, effects, rollback) = match restore::execute_rollback_snapshot(
                &snapshot,
                scope,
                restore::RollbackOptions {
                    force: self.force,
                    dry_run: self.dry_run,
                    range: snapshot.range,
                    request: Some(self),
                },
                config,
                locks,
                &mut changed_paths,
                cancel,
            ) {
                Ok(restore::RollbackExecOutcome::Cancelled) => return Ok(cancelled_rollback()),
                Ok(restore::RollbackExecOutcome::NoOp(msg)) => (
                    ToolOutput::ok(msg),
                    crate::types::EditEffects::None,
                    crate::RollbackState::NotRun,
                ),
                Ok(restore::RollbackExecOutcome::DryRun(msg, rev)) => {
                    let mut out = ToolOutput::ok(format!("plan_rev: {rev}\n{msg}"));
                    out.structured_content = Some(serde_json::json!({ "plan_rev": rev }));
                    (
                        out,
                        crate::types::EditEffects::None,
                        crate::RollbackState::NotRun,
                    )
                }
                Ok(restore::RollbackExecOutcome::Committed(committed)) => {
                    // Preserve the operation-level facts before formatting consumes
                    // the commit receipt. `for_paths` alone cannot describe a
                    // rollback rename, deletion, or newly restored entry.
                    committed_details = Some(crate::MutationSet::from_plans(
                        &committed.plans,
                        &crate::commit::fs_ops::collect_writable_roots(
                            (scope.norm_root, scope.canon_root),
                            scope.extra_writable_dirs,
                        )
                        .unwrap_or_default(),
                        scope.canon_root,
                        crate::types::EditEffects::Applied,
                        crate::RollbackState::Completed,
                    ));
                    let suffix = record_committed(&snapshot.dir, &committed);
                    (
                        ToolOutput::ok(restore::format_rollback_committed(committed, &suffix)),
                        crate::types::EditEffects::Applied,
                        crate::RollbackState::Completed,
                    )
                }
                Err(err) => {
                    // A conflict or validation failure before commit has no
                    // disk effect. Do not advertise unknown dirty state unless
                    // the rollback engine reported paths it may have touched.
                    let mutated = !changed_paths.is_empty();
                    (
                        ToolOutput::err(err),
                        if mutated {
                            crate::types::EditEffects::Unknown
                        } else {
                            crate::types::EditEffects::None
                        },
                        if mutated {
                            crate::RollbackState::Unknown
                        } else {
                            crate::RollbackState::NotRun
                        },
                    )
                }
            };
            let writable_roots = crate::commit::fs_ops::collect_writable_roots(
                (scope.norm_root, scope.canon_root),
                scope.extra_writable_dirs,
            )
            .unwrap_or_default();
            let mut mutation = crate::MutationSet::for_paths(
                changed_paths,
                &writable_roots,
                scope.canon_root,
                effects,
                rollback,
            );
            if let Some(details) = committed_details {
                mutation.created_paths = details.created_paths;
                mutation.deleted_paths = details.deleted_paths;
                mutation.renamed_paths = details.renamed_paths;
                mutation.applied_edit_indices = details.applied_edit_indices;
            }
            Ok((out, mutation))
        }
    }

    fn execute_detached(
        mut self,
        scope: restore::RestoreScope<'_>,
        cancel: Option<&CancellationToken>,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
        capture: Option<MarkCapture>,
    ) -> Result<(ToolOutput, crate::MutationSet), String> {
        let exclusive = || CommitGuard::Exclusive {
            _gate: exclusive_commit(),
        };
        let mut commit = if let Some(cancel) = cancel {
            let Some(guard) = CommitReservation::Exclusive.enter(cancel) else {
                return Ok(cancelled_rollback());
            };
            if cancel.is_cancelled() {
                return Ok(cancelled_rollback());
            }
            Some(guard)
        } else {
            (self.action != Action::Mark).then(exclusive)
        };
        let mut inputs = self.prepare_inputs(scope)?;
        let canon_root = scope.canon_root;
        let session_id = registry::checked_session_id(canon_root, self.session_id.as_deref())?;
        self.session_id = Some(session_id.clone());
        let explicit_sid = Some(session_id.as_str());
        let mut starting_tx = None;
        if let PreparedInputs::Mark(_, ref mut evidence) = inputs
            && let Some(capture) = capture
        {
            starting_tx = registry::with_session_for_scope(canon_root, explicit_sid, |session| {
                Ok(session.pending.lock().is_empty().then_some(session.latest))
            })?;
            *evidence = capture(canon_root);
        }
        let mark = match &inputs {
            PreparedInputs::Mark(Some(label), _) => {
                super::delta::Mark::prepare(canon_root, explicit_sid, label)
            }
            _ => None,
        };
        commit.get_or_insert_with(exclusive);
        let ckpt_scope = resolve_scope(canon_root, explicit_sid);
        // Extract the snapshot while briefly holding SESSIONS, then release locks before
        // waiting on cross-process file locks, reading disk files, or writing commits.
        let prepared = registry::with_session_for_scope(canon_root, explicit_sid, |s| {
            if let PreparedInputs::Mark(_, ref mut evidence) = inputs
                && (starting_tx != Some(s.latest) || !s.pending.lock().is_empty())
            {
                evidence.clear();
            }
            let mut work = inputs.into_work(s, canon_root)?;
            if self.action == Action::Mark
                && let PreparedCheckpointWork::Early(text) = &mut work
            {
                let pinned = mark.is_some_and(|mark| mark.pin(s, canon_root).unwrap_or(false));
                text.push(' ');
                text.push_str(baseline_status(pinned));
            }
            Ok(work)
        })?;
        let (mut output, mutation) =
            self.finish_prepared(scope, cancel, config, locks, prepared, |dir, committed| {
                registry::record_rollback_for_scope(
                    &ckpt_scope,
                    dir,
                    canon_root,
                    &committed.plans,
                    &committed.created_dirs,
                    &committed.remove_dirs,
                )
            })?;
        let receipt = registry::scope_receipt(canon_root, &session_id);
        let first_line = output.text.find('\n').unwrap_or(output.text.len());
        output.text.insert_str(first_line, &format!("\n{receipt}"));
        Ok((output, mutation))
    }

    #[cfg(test)]
    pub(super) fn execute_detached_in(
        mut self,
        store: &parking_lot::Mutex<Option<Session>>,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        let inputs = self.prepare_inputs(scope)?;
        let canon_root = scope.canon_root;
        let prepared =
            with_session_in(store, Some(canon_root), |s| inputs.into_work(s, canon_root))?;
        self.finish_prepared(
            scope,
            None,
            ToolRuntimeConfig {
                inline_max_bytes: max_bytes,
                ..config
            },
            locks,
            prepared,
            |dir, committed| {
                let mut guard = store.lock();
                match guard.as_mut() {
                    Some(session) if session.dir == dir => {
                        format_record_suffix(session, canon_root, committed)
                    }
                    _ => " [checkpoint unavailable: Checkpoint session changed]".to_string(),
                }
            },
        )
        .and_then(|(out, _)| checkpoint_text(out))
    }

    #[cfg(test)]
    pub(super) fn execute(
        mut self,
        s: &mut Session,
        scope: restore::RestoreScope<'_>,
        max_bytes: usize,
        config: ToolRuntimeConfig,
        locks: &LockConflicts,
    ) -> Result<String, String> {
        let inputs = self.prepare_inputs(scope)?;
        let canon_root = scope.canon_root;
        let prepared = inputs.into_work(s, canon_root)?;
        self.finish_prepared(
            scope,
            None,
            ToolRuntimeConfig {
                inline_max_bytes: max_bytes,
                ..config
            },
            locks,
            prepared,
            |_, committed| format_record_suffix(s, canon_root, committed),
        )
        .and_then(|(out, _)| checkpoint_text(out))
    }
}

#[cfg(test)]
fn checkpoint_text(out: ToolOutput) -> Result<String, String> {
    if out.is_error {
        Err(out.text)
    } else {
        Ok(out.text)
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
    run_checkpoint_with_evidence(
        args,
        base_cwd,
        config,
        extra_writable_dirs,
        lock_diagnostics,
        None,
    )
    .await
}

/// Executes a checkpoint action and returns the rollback mutation fact together
/// with the human-readable receipt.
pub async fn run_checkpoint_with_services_and_mutation(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
    lock_diagnostics: Option<&dyn LockDiagnostics>,
) -> (ToolOutput, crate::MutationSet) {
    run_checkpoint_with_evidence_and_mutation(
        args,
        base_cwd,
        config,
        extra_writable_dirs,
        lock_diagnostics,
        None,
    )
    .await
}

pub async fn run_checkpoint_with_evidence(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
    lock_diagnostics: Option<&dyn LockDiagnostics>,
    capture: Option<MarkCapture>,
) -> ToolOutput {
    run_checkpoint_with_evidence_and_mutation(
        args,
        base_cwd,
        config,
        extra_writable_dirs,
        lock_diagnostics,
        capture,
    )
    .await
    .0
}

pub async fn run_checkpoint_with_evidence_and_mutation(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    extra_writable_dirs: &[PathBuf],
    lock_diagnostics: Option<&dyn LockDiagnostics>,
    capture: Option<MarkCapture>,
) -> (ToolOutput, crate::MutationSet) {
    crate::EditServices {
        extra_writable_dirs,
        lock_diagnostics,
        capture_inventory: capture,
        ..Default::default()
    }
    .run_checkpoint_with_mutation(args, base_cwd, config)
    .await
}

impl crate::EditServices<'_> {
    pub async fn run_checkpoint_with_mutation(
        self,
        args: Value,
        base_cwd: &Path,
        config: ToolRuntimeConfig,
    ) -> (ToolOutput, crate::MutationSet) {
        run_checkpoint_inner(
            args,
            base_cwd,
            config,
            crate::commit::fs_ops::is_outside_cwd_write_allowed(),
            self,
        )
        .await
    }
}

#[cfg(test)]
pub(crate) async fn run_checkpoint_with_outside_cwd(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
) -> ToolOutput {
    run_checkpoint_inner(
        args,
        base_cwd,
        config,
        allow_outside_cwd,
        crate::EditServices::default(),
    )
    .await
    .0
}

async fn run_checkpoint_inner(
    mut args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
    services: crate::EditServices<'_>,
) -> (ToolOutput, crate::MutationSet) {
    if let Some(obj) = args.as_object_mut() {
        for key in agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS {
            obj.remove(*key);
        }
        let unknown =
            agyrs_core::args::collect_unknown_key_errors(obj, CHECKPOINT_KEYS, &[], &[], "");
        if !unknown.is_empty() {
            return (
                ToolOutput::err(format!(
                    "Invalid checkpoint request: {}",
                    unknown.join("; ")
                )),
                crate::MutationSet::default(),
            );
        }
    }
    let req = match serde_json::from_value::<Request>(args) {
        Ok(req) => req,
        Err(e) => {
            return (
                ToolOutput::err(format!("Invalid checkpoint request: {e}")),
                crate::MutationSet::default(),
            );
        }
    };
    if config.workspace_engine.is_none() {
        return (
            ToolOutput::err(
                "Checkpoint requires a resident MCP session. Connect with agyrs mcp --ipc.",
            ),
            crate::MutationSet::default(),
        );
    }
    let (norm_cwd, canon_cwd) = crate::commit::fs_ops::anchor_workspace_boundary(base_cwd);
    let max_bytes = config.inline_max_bytes;
    let bound_rollback = req.plan_rev.is_some();
    let conflicts = LockConflicts::default();
    let conflicts_bg = conflicts.clone();
    let extra_writable_dirs = services.extra_writable_dirs.to_vec();
    let capture = services.capture_inventory;
    let writes = req.action == Action::Rollback && !req.dry_run;
    let execute = move |cancel: Option<CancellationToken>| {
        let scope = restore::RestoreScope {
            norm_root: &norm_cwd,
            canon_root: &canon_cwd,
            allow_outside_cwd,
            extra_writable_dirs: &extra_writable_dirs,
        };
        req.execute_detached(scope, cancel.as_ref(), config, &conflicts_bg, capture)
    };
    let result = if writes {
        let Some(result) =
            dispatch_commit(services.cancel, move |token| execute(Some(token))).await
        else {
            return cancelled_rollback();
        };
        result
    } else {
        tokio::task::spawn_blocking(move || execute(None)).await
    };
    let (mut out, mutation) = match result {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => (ToolOutput::err(err), crate::MutationSet::default()),
        Err(e) => (
            ToolOutput::err(format!("Checkpoint task failed: {e}")),
            crate::MutationSet::default(),
        ),
    };
    if bound_rollback && out.is_error && !out.text.starts_with(restore::STALE_PLAN) {
        out.text.push_str(
            "\nRecheck the current state and obtain a fresh plan_rev with dry_run before retrying.",
        );
    }
    let out = clamp_output_to_bytes(out, max_bytes);
    (
        conflicts
            .annotate(out, services.lock_diagnostics, max_bytes)
            .await,
        mutation,
    )
}
