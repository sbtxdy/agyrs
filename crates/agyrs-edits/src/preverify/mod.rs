//! Explicit preverification for resident MCP sessions. A candidate carries exactly
//! the planned bytes that passed the test, including any formatter output.
mod cache;
mod evidence;
mod images;
mod input;
mod runner;
mod scratch;
mod tap;

pub use cache::cached_candidate_base;

use crate::commit::formatter::prepare_preverified_format;
use crate::types::{PlannedWrite, PreparedBatch};
use crate::{ApplyEditsRequest, EditServices, parse_apply_edits_from_json, plan};
use agyrs_core::limits::{DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_TIMEOUT_MS};
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use evidence::Proof;
use images::Frozen;
use parking_lot::Mutex;
use scratch::Scratch;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const PREVERIFY_KEYS: &[&str] = &["test", "inputs", "timeout_ms"];
pub const RESIDENT_EDIT_KEYS: &[&str] = &["preverify", "candidate_id"];
pub const MAX_PREVERIFY_FILES: usize = 24;
const BYTE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    test: String,
    inputs: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}

fn default_timeout() -> u64 {
    DEFAULT_VERIFY_TIMEOUT_MS
}

fn validate_timeout(timeout_ms: u64) -> Result<(), String> {
    if !(MIN_VERIFY_TIMEOUT_MS..=MAX_VERIFY_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(format!(
            "preverify.timeout_ms must be between {MIN_VERIFY_TIMEOUT_MS} and {MAX_VERIFY_TIMEOUT_MS}."
        ));
    }
    Ok(())
}

fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<(), String> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("Preverification cancelled.".into());
    }
    Ok(())
}

// Keep scratch handles scoped to the request and allow another MCP worker to
// run while file I/O or bounded Windows sharing retries would block this one.
fn disk<T>(work: impl FnOnce() -> T) -> T {
    if matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    ) {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

pub(super) struct Baseline(Scratch);

enum Mode {
    Preview {
        spec: Spec,
        request: Vec<u8>,
        frozen: Option<Frozen>,
    },
    Commit(Option<Box<cache::Candidate>>),
}

pub(super) struct State {
    mode: Mode,
    proof: Proof,
    id: Option<String>,
    rejection: Arc<Mutex<cache::Rejection>>,
}

pub(super) fn open(
    args: &mut Value,
    cwd: &Path,
    config: ToolRuntimeConfig,
    services: EditServices<'_>,
) -> Result<(ApplyEditsRequest, Box<State>), ToolOutput> {
    if !services.command_execution_allowed {
        return Err(ToolOutput::err(
            "Command execution is disabled for this tool selection. Preverification requires both write and execution access.",
        ));
    }
    if !services.mcp_response || config.workspace_engine.is_none() {
        return Err(ToolOutput::err(
            "Preverification requires a resident MCP session.",
        ));
    }
    check_cancelled(services.cancel).map_err(ToolOutput::err)?;
    let obj = args
        .as_object_mut()
        .ok_or_else(|| ToolOutput::err("Invalid preverification request."))?;
    let explicit = match obj.get("session_id") {
        None => None,
        Some(Value::String(id))
            if !id.trim().is_empty() && id.len() <= 4096 && !id.chars().any(char::is_control) =>
        {
            Some(id.trim())
        }
        _ => return Err(ToolOutput::err("Invalid preverification session_id.")),
    };
    let rejection = Arc::default();
    if let Some(id) = obj.get("candidate_id") {
        if obj.keys().any(|k| {
            !matches!(k.as_str(), "candidate_id" | "cwd" | "session_id")
                && !agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS.contains(&k.as_str())
        }) {
            return Err(ToolOutput::err(
                "Commit candidate_id alone with the same cwd and session_id.",
            ));
        }
        let id = id
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| ToolOutput::err("Expected a 64-hex candidate_id."))?
            .to_ascii_lowercase();
        let saved = cache::take(&id, cwd, explicit, services).map_err(|err| {
            let mut out = ToolOutput::err(err);
            out.structured_content = Some(serde_json::json!({"preverify":{"status":"expired"}}));
            out
        })?;
        let raw: Value = serde_json::from_slice(&saved.request)
            .map_err(|err| ToolOutput::err(err.to_string()))?;
        let mut request = parse_apply_edits_from_json(&raw, config.inline_max_bytes)?;
        request.dry_run = false;
        request.preview_format = false;
        // The diff was shown at preview time. Resident plans omit diff text.
        request.show_diff = false;
        request.session_id = explicit.map(str::to_owned);
        let mut proof = saved.proof.clone();
        proof.status = "blocked";
        return Ok((
            request,
            Box::new(State {
                mode: Mode::Commit(Some(Box::new(saved))),
                proof,
                id: Some(id),
                rejection,
            }),
        ));
    }
    if obj
        .keys()
        .any(|k| k == "plan_id" || k.contains("verify") && k != "preverify")
    {
        return Err(ToolOutput::err(
            "Preverification cannot be combined with plan_id or post-commit verification.",
        ));
    }
    let spec: Spec = serde_json::from_value(obj.remove("preverify").unwrap_or_default())
        .map_err(|err| ToolOutput::err(format!("Invalid preverify: {err}")))?;
    runner::validate_test(&spec.test).map_err(ToolOutput::err)?;
    if !(1..=MAX_PREVERIFY_FILES).contains(&spec.inputs.len()) {
        return Err(ToolOutput::err(format!(
            "preverify.inputs must contain 1 to {MAX_PREVERIFY_FILES} paths."
        )));
    }
    if !spec.inputs.contains(&spec.test) {
        return Err(ToolOutput::err(
            "Include the exact preverify.test path in preverify.inputs.",
        ));
    }
    validate_timeout(spec.timeout_ms).map_err(ToolOutput::err)?;
    obj.remove("toolSummary");
    let parsed = parse_apply_edits_from_json(args, config.inline_max_bytes)?;
    if !parsed.dry_run
        || parsed.best_effort
        || parsed.format != parsed.preview_format
        || parsed.edits.is_empty()
    {
        return Err(ToolOutput::err(
            "Preverification requires an atomic dry_run with edits and preview_format for formatting.",
        ));
    }
    for edit in &parsed.edits {
        for name in std::iter::once(&edit.path).chain(edit.rename_to.iter()) {
            input::validate_path(name).map_err(ToolOutput::err)?;
        }
    }
    let request = serde_json::to_vec(args).map_err(|err| ToolOutput::err(err.to_string()))?;
    if request.len() > BYTE_LIMIT {
        return Err(ToolOutput::err("Preverification request exceeds 16 MiB."));
    }
    let proof = Proof::new(&spec);
    Ok((
        parsed,
        Box::new(State {
            mode: Mode::Preview {
                spec,
                request,
                frozen: None,
            },
            proof,
            id: None,
            rejection,
        }),
    ))
}

impl State {
    pub(super) fn begin(
        &mut self,
        batch: &PreparedBatch,
        auto_mark: bool,
        services: EditServices<'_>,
        max_bytes: usize,
    ) -> Result<Option<(Vec<PlannedWrite>, cache::Guard)>, String> {
        match &mut self.mode {
            Mode::Preview {
                spec,
                frozen,
                request,
            } => {
                let captured = disk(|| Frozen::capture(batch, spec, services))?;
                self.proof.files = captured.evidence();
                // Reject impossible budgets before running a formatter or test. The
                // final check also counts candidate bytes and both test reports.
                cache::candidate_size(&self.proof, request.len(), max_bytes)?;
                *frozen = Some(captured);
                Ok(None)
            }
            Mode::Commit(candidate) => candidate
                .take()
                .ok_or("Missing candidate.")?
                .bind(batch, auto_mark, services, Arc::clone(&self.rejection))
                .map(Some),
        }
    }

    /// Stage the unmodified baseline once. Formatting runs against this copy.
    /// Syntax preflight on the formatted bytes runs before either Node command.
    pub(super) async fn prepare(
        &self,
        batch: &PreparedBatch,
        plans: &mut [PlannedWrite],
        cancel: Option<&CancellationToken>,
    ) -> Result<(Baseline, bool), String> {
        let Mode::Preview {
            frozen: Some(frozen),
            ..
        } = &self.mode
        else {
            return Err("Missing preverification inputs.".into());
        };
        check_cancelled(cancel)?;
        let root = &batch.canon_base;
        let mut baseline = disk(|| Scratch::new(&frozen.roots))?;
        let result = async {
            disk(|| baseline.seed(frozen.before()))?;
            let formatted = if batch.format {
                let dependencies = frozen.dependencies();
                let mut changed = false;
                for plan in plans.iter_mut() {
                    if let Some(job) =
                        prepare_preverified_format(plan, baseline.path(), &dependencies)?
                    {
                        let bytes = runner::run_formatter(
                            root,
                            baseline.path(),
                            job.label,
                            &job.args,
                            job.text(),
                            cancel,
                        )
                        .await?;
                        changed |= job.finish(plan, &bytes)?;
                    }
                }
                disk(|| baseline.check(frozen.before()))?;
                changed
            } else {
                false
            };
            Ok::<_, String>(formatted)
        }
        .await;
        match result {
            Ok(changed) => Ok((Baseline(baseline), changed)),
            Err(error) => {
                disk(|| baseline.close())?;
                Err(error)
            }
        }
    }

    pub(super) async fn verify(
        &mut self,
        batch: &PreparedBatch,
        plans: &[PlannedWrite],
        Baseline(baseline): Baseline,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), String> {
        let Mode::Preview {
            spec,
            frozen: Some(frozen),
            ..
        } = &self.mode
        else {
            return Err("Missing preverification inputs.".into());
        };
        let root = &batch.canon_base;
        let result = async {
            check_cancelled(cancel)?;
            self.proof
                .baseline
                .run(root, baseline.path(), spec, cancel)
                .await?;
            disk(|| baseline.check(frozen.before()))
                .inspect_err(|_| self.proof.baseline.status = "incomplete")
        }
        .await;
        disk(|| baseline.close())?;
        result.inspect_err(|_| self.proof.status = self.proof.baseline.status)?;
        check_cancelled(cancel)?;
        let images = disk(|| frozen.candidate(root, plans, &mut self.proof.files))?;
        let mut candidate = disk(|| Scratch::new(&frozen.roots))?;
        let result = async {
            disk(|| candidate.seed(images.iter().copied()))?;
            self.proof
                .candidate
                .run(root, candidate.path(), spec, cancel)
                .await?;
            disk(|| candidate.check(images))
                .inspect_err(|_| self.proof.candidate.status = "incomplete")
        }
        .await;
        disk(|| candidate.close())?;
        result.inspect_err(|_| self.proof.status = self.proof.candidate.status)?;
        self.proof.compare()?;
        self.proof.status = "stale";
        disk(|| {
            input::check_workspace(root)?;
            images::check_inputs(
                root,
                &self.proof.files,
                images::Expected::Original,
                &mut self.proof.changed,
                cancel,
            )?;
            images::check_node(root, &self.proof.candidate.tool)
        })?;
        check_cancelled(cancel)?;
        self.proof.status = "unavailable";
        Ok(())
    }

    pub(super) fn remember(
        &mut self,
        batch: &PreparedBatch,
        plans: &[PlannedWrite],
        auto_mark: bool,
        max_bytes: usize,
    ) -> Result<(), String> {
        let Mode::Preview {
            request,
            frozen: Some(frozen),
            ..
        } = &mut self.mode
        else {
            return Err("Missing preverification inputs.".into());
        };
        let binding = plan::binding::plan_id(batch, auto_mark, false, plans, None)?;
        self.proof.status = "passed";
        self.id = Some(
            cache::remember(
                batch,
                frozen.scope,
                std::mem::take(request),
                plans,
                binding,
                &self.proof,
                max_bytes,
            )
            .inspect_err(|_| self.proof.status = "unavailable")?,
        );
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        output: ToolOutput,
        dry_run: bool,
        services: EditServices<'_>,
        max_bytes: usize,
    ) -> ToolOutput {
        if !dry_run {
            // begin() consumes the candidate before locking. Only an earlier
            // validation failure leaves it here, never a commit lock timeout.
            if output.is_error
                && let Mode::Commit(Some(candidate)) = &self.mode
            {
                candidate.reject_preflight(services, &self.rejection);
            }
            let mut rejection = self.rejection.lock();
            self.proof.status = rejection.status();
            self.proof.changed = std::mem::take(&mut rejection.changed);
        }
        if output.is_error && services.cancel.is_some_and(CancellationToken::is_cancelled) {
            self.proof.status = "cancelled";
        }
        self.proof.attach(output, self.id, dry_run, max_bytes)
    }
}
