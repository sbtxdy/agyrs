//! Resident, single-use candidates. No command or stage file survives a preview.
use super::evidence::{CheckedFile, Proof};
use super::{BYTE_LIMIT, images, input, runner};
use crate::commit::fs_ops::anchor_workspace_boundary;
use crate::types::{PlannedWrite, PreparedBatch};
use crate::{EditServices, FileIdentity, journal, plan};
use agyrs_core::rev::sha256_hex;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;

const TTL: Duration = Duration::from_secs(300);
const MAX_CANDIDATES: usize = 8;
const MAX_EVIDENCE_BYTES: usize = 10_000;
const RECEIPT_RESERVE: usize = 1024;
const MISS: &str =
    "No matching resident candidate_id. Preverify again in the same workspace and session.";

pub(super) struct Candidate {
    pub id: String,
    root: PathBuf,
    scope: images::Scope,
    checkpoint: PathBuf,
    session: String,
    saved: Instant,
    size: usize,
    binding: String,
    pub request: Vec<u8>,
    plans: Vec<PlannedWrite>,
    pub proof: Proof,
}

static CANDIDATES: Mutex<VecDeque<Candidate>> = Mutex::new(VecDeque::new());

pub fn cached_candidate_base(id: &str) -> Option<PathBuf> {
    let mut entries = CANDIDATES.lock();
    entries.retain(|entry| entry.saved.elapsed() < TTL);
    entries
        .iter()
        .find(|entry| entry.id.eq_ignore_ascii_case(id))
        .map(|e| e.root.clone())
}

pub(super) fn take(
    id: &str,
    cwd: &Path,
    explicit: Option<&str>,
    services: EditServices<'_>,
) -> Result<Candidate, String> {
    let root = anchor_workspace_boundary(cwd).1;
    let checkpoint = {
        let mut entries = CANDIDATES.lock();
        entries.retain(|entry| entry.saved.elapsed() < TTL);
        entries
            .iter()
            .find(|e| e.id == id && e.root == root)
            .ok_or(MISS)?
            .checkpoint
            .clone()
    };
    let session = match services.sessions {
        Some(sessions) => sessions.resolve(&checkpoint, explicit)?,
        None => journal::checked_session_id(&checkpoint, explicit)?,
    };
    // Do not hold the cache lock during session resolution or any filesystem I/O.
    let mut entries = CANDIDATES.lock();
    let i = entries
        .iter()
        .position(|e| e.id == id && e.session == session && e.saved.elapsed() < TTL)
        .ok_or(MISS)?;
    entries.remove(i).ok_or_else(|| MISS.to_owned())
}

pub(super) fn candidate_size(
    proof: &Proof,
    request_bytes: usize,
    max_bytes: usize,
) -> Result<usize, String> {
    let evidence = serde_json::to_vec(proof)
        .map_err(|err| err.to_string())?
        .len();
    let size = proof.files.iter().map(|f| f.size).sum::<usize>() + evidence + request_bytes;
    if size > BYTE_LIMIT {
        return Err(format!(
            "Candidate needs {size} bytes, exceeding 16 MiB. Reduce input scope."
        ));
    }
    if evidence > MAX_EVIDENCE_BYTES {
        return Err(format!(
            "Preverification evidence needs {evidence} bytes, exceeding {MAX_EVIDENCE_BYTES}. Reduce input scope or test output."
        ));
    }
    let needed = evidence + RECEIPT_RESERVE;
    if needed > max_bytes {
        return Err(format!(
            "Preverification needs at least {needed} inline bytes (limit {max_bytes}). If the client supports it, raise AGYRS_MAX_INLINE_BYTES and restart the MCP server."
        ));
    }
    Ok(size)
}

pub(super) fn remember(
    batch: &PreparedBatch,
    scope: images::Scope,
    request: Vec<u8>,
    plans: &[PlannedWrite],
    binding: String,
    proof: &Proof,
    max_bytes: usize,
) -> Result<String, String> {
    let size = candidate_size(proof, request.len(), max_bytes)?;
    let mut stored = plans.to_vec();
    for plan in &mut stored {
        plan.diff_new_text = None;
        plan.diff_old_text = None;
        plan.match_notes.clear();
    }
    // A random id is distinct for two previews of exactly the same byte images.
    let id = sha256_hex(uuid::Uuid::new_v4().as_bytes());
    let candidate = Candidate {
        id: id.clone(),
        root: batch.canon_base.clone(),
        scope,
        checkpoint: batch.checkpoint_root.clone(),
        session: batch
            .session_id
            .clone()
            .ok_or("Missing resident session.")?,
        saved: Instant::now(),
        size,
        binding,
        request,
        plans: stored,
        proof: proof.clone(),
    };
    let mut entries = CANDIDATES.lock();
    entries.retain(|e| e.saved.elapsed() < TTL);
    let mut used = entries.iter().map(|entry| entry.size).sum::<usize>();
    while entries.len() >= MAX_CANDIDATES || used + size > BYTE_LIMIT {
        if let Some(old) = entries.pop_front() {
            used -= old.size;
        }
    }
    entries.push_back(candidate);
    Ok(id)
}

#[derive(Default)]
pub(super) enum Cause {
    #[default]
    Blocked,
    Stale,
    Expired,
}

#[derive(Default)]
pub(super) struct Rejection {
    cause: Cause,
    pub changed: Vec<String>,
}

impl Rejection {
    pub fn status(&self) -> &'static str {
        match self.cause {
            Cause::Blocked => "blocked",
            Cause::Stale => "stale",
            Cause::Expired => "expired",
        }
    }

    fn stale(&mut self, paths: impl IntoIterator<Item = String>) {
        if !matches!(self.cause, Cause::Expired) {
            self.cause = Cause::Stale;
        }
        for path in paths {
            if !self.changed.contains(&path) {
                self.changed.push(path);
            }
        }
    }
}

/// Only the dependency paths are added to the existing ordered lock set.
/// They must never be journaled, written, or sent as workspace mutations.
pub(crate) struct Guard {
    root: PathBuf,
    identity: FileIdentity,
    saved: Instant,
    files: Vec<CheckedFile>,
    tool: String,
    pub dependencies: Vec<PathBuf>,
    rejection: Arc<Mutex<Rejection>>,
}

pub(crate) struct Pins {
    _root: File,
    _node: runner::NodePin,
    _inputs: Vec<input::Pin>,
}

// A redirected target can fail path preparation before the normal locked
// check. Only inspect the original, still-authorized workspace on this path.
fn preflight_changes(
    root: &Path,
    scope: images::Scope,
    files: &[CheckedFile],
    services: EditServices<'_>,
) -> Vec<String> {
    let mut changed = Vec::new();
    if !services.cancel.is_some_and(CancellationToken::is_cancelled)
        && images::workspace_allowed(root, services, scope.declared)
        && let Ok((_pin, identity)) = images::pin_workspace(root)
        && identity == scope.identity
    {
        let _ = images::check_inputs(
            root,
            files,
            images::Expected::Original,
            &mut changed,
            services.cancel,
        );
    }
    changed
}

impl Candidate {
    pub(super) fn reject_preflight(
        &self,
        services: EditServices<'_>,
        rejection: &Mutex<Rejection>,
    ) {
        let changed = if self.saved.elapsed() < TTL {
            super::disk(|| preflight_changes(&self.root, self.scope, &self.proof.files, services))
        } else {
            Vec::new()
        };
        let mut rejection = rejection.lock();
        if self.saved.elapsed() >= TTL {
            rejection.cause = Cause::Expired;
        } else {
            rejection.stale(changed);
        }
    }

    pub(super) fn bind(
        self,
        batch: &PreparedBatch,
        auto_mark: bool,
        services: EditServices<'_>,
        rejection: Arc<Mutex<Rejection>>,
    ) -> Result<(Vec<PlannedWrite>, Guard), String> {
        images::check_scope(batch, services, self.scope.declared)
            .inspect_err(|_| rejection.lock().stale([]))?;
        if plan::binding::plan_id(batch, auto_mark, false, &self.plans, None)? != self.binding {
            self.reject_preflight(services, &rejection);
            return Err(
                "Candidate scope, target paths, or permissions changed. Preverify again.".into(),
            );
        }
        let dependencies = self
            .proof
            .files
            .iter()
            .filter(|f| !f.target)
            .map(|f| self.root.join(&f.path))
            .collect();
        let guard = Guard {
            root: self.root,
            identity: self.scope.identity,
            saved: self.saved,
            files: self.proof.files,
            tool: self.proof.candidate.tool,
            dependencies,
            rejection,
        };
        let mut plans = self.plans;
        plan::binding::require_byte_cas(&mut plans);
        Ok((plans, guard))
    }
}

impl Guard {
    pub(crate) fn require_fresh(&self) -> Result<(), String> {
        if self.saved.elapsed() >= TTL {
            self.rejection.lock().cause = Cause::Expired;
            return Err("Candidate expired. Preverify again.".into());
        }
        Ok(())
    }

    pub(crate) fn pin(&self, cancel: &CancellationToken) -> Result<Pins, String> {
        self.require_fresh()?;
        let stale = |_: &String| self.rejection.lock().stale([]);
        let (root, identity) = images::pin_workspace(&self.root).inspect_err(stale)?;
        if identity != self.identity {
            self.rejection.lock().stale([]);
            return Err("Workspace replaced. Preverify again.".into());
        }
        let node = images::check_node(&self.root, &self.tool).inspect_err(stale)?;
        let mut inputs = Vec::new();
        let mut errors = Vec::new();
        for file in self.files.iter().filter(|f| !f.target) {
            super::check_cancelled(Some(cancel))?;
            match input::pin_dependency(&self.root, &file.path) {
                Ok(pin) => inputs.push(pin),
                Err(error) => {
                    self.rejection.lock().stale([file.path.clone()]);
                    errors.push(error);
                }
            }
        }
        // Recheck targets too, even when a dependency disappeared during pinning.
        let checked = self.check(false, cancel);
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
        checked?;
        Ok(Pins {
            _root: root,
            _node: node,
            _inputs: inputs,
        })
    }

    pub(crate) fn check(&self, after: bool, cancel: &CancellationToken) -> Result<(), String> {
        let mut changed = Vec::new();
        let result = images::check_inputs(
            &self.root,
            &self.files,
            if after {
                images::Expected::Published
            } else {
                images::Expected::Original
            },
            &mut changed,
            Some(cancel),
        );
        if !changed.is_empty() {
            self.rejection.lock().stale(changed);
        }
        self.require_fresh()?;
        result?;
        super::check_cancelled(Some(cancel))
    }

    // Keep the original root and locks pinned through failure attribution.
    // Incomplete rollback can leave our own writes behind.
    pub(crate) fn record_drift(&self, cancel: &CancellationToken, uncertain: bool) {
        let expected = if uncertain {
            images::Expected::Either
        } else {
            images::Expected::Original
        };
        let mut changed = Vec::new();
        let _ = images::check_inputs(
            &self.root,
            &self.files,
            expected,
            &mut changed,
            Some(cancel),
        );
        if !changed.is_empty() {
            self.rejection.lock().stale(changed);
        }
    }
}
