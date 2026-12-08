//! Lightweight DAG validation, Kahn cycle detection, upstream stdout/file env passing
//! (`$OUT_<id>` / `$FILE_<id>`), and concurrent worker scheduling for `exec_batch`.

use crate::jobs::JobRegistry;
use crate::session::batch::{BatchCommandItem, PreparedBatchItem};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::MAX_BATCH_COMMANDS;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

pub(crate) const MAX_DAG_ID_LEN: usize = 32;
pub(crate) const DAG_OUT_ENV_MAX_BYTES: usize = 16_384;
pub(crate) const DAG_FILE_SPILL_THRESHOLD_BYTES: usize = 4_096;
pub(crate) const DAG_TOTAL_OUT_ENV_CAP_BYTES: usize = 24_576;

/// Validated DAG metadata computed by [`validate_dag_graph`].
#[derive(Debug, Clone)]
pub(crate) struct ValidatedDag {
    pub(crate) after: Vec<Vec<usize>>,
    pub(crate) after_any: Vec<Vec<usize>>,
    pub(crate) has_dependents: Vec<bool>,
}

/// Captured decoded stdout of a settled upstream DAG node.
#[derive(Debug, Clone)]
pub(crate) struct DagNodeOutput {
    pub(crate) stdout: String,
}

/// Settlement outcome of a single DAG node used to drive downstream gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DagOutcome {
    Succeeded,
    Failed,
    HandedOff,
    NotStarted,
}

/// RAII temporary spill directory guard deleted once all `Arc` holders drop.
#[derive(Debug)]
pub(crate) struct DagTempDirGuard(PathBuf);

impl Drop for DagTempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII temporary spill directory created lazily on first `FILE_<id>` spill and removed on drop.
#[derive(Debug, Default)]
pub(crate) struct DagTempDir {
    guard: Option<Arc<DagTempDirGuard>>,
    files: HashMap<usize, PathBuf>,
}

impl DagTempDir {
    pub(crate) fn ensure_spill_file(
        &mut self,
        node_idx: usize,
        id: &str,
        raw_stdout: &str,
    ) -> std::io::Result<&Path> {
        if !self.files.contains_key(&node_idx) {
            let dir = match self.guard {
                Some(ref existing) => existing.0.clone(),
                None => {
                    let created =
                        std::env::temp_dir().join(format!("agyrs-dag-{}", Uuid::new_v4().simple()));
                    std::fs::create_dir_all(&created)?;
                    self.guard = Some(Arc::new(DagTempDirGuard(created.clone())));
                    created
                }
            };
            let path = dir.join(format!("{id}.out"));
            std::fs::write(&path, raw_stdout.as_bytes())?;
            self.files.insert(node_idx, path);
        }
        Ok(self.files[&node_idx].as_path())
    }

    pub(crate) fn guard_handle(&self) -> Option<Arc<DagTempDirGuard>> {
        self.guard.as_ref().map(Arc::clone)
    }

    #[cfg(test)]
    pub(crate) fn dir_path(&self) -> Option<&Path> {
        self.guard.as_ref().map(|g| g.0.as_path())
    }
}

pub(crate) fn is_valid_dag_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_DAG_ID_LEN
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn resolve_dep_list(
    raw: Option<&[String]>,
    index: usize,
    field: &str,
    id_map: &HashMap<String, (usize, String)>,
) -> Result<Vec<usize>, String> {
    let Some(entries) = raw else {
        return Ok(Vec::new());
    };
    if entries.is_empty() || entries.len() >= MAX_BATCH_COMMANDS {
        return Err(format!(
            "commands[{index}]: {field} must contain 1 to {} entries.",
            MAX_BATCH_COMMANDS - 1
        ));
    }
    let mut resolved = Vec::with_capacity(entries.len());
    let mut seen = HashSet::with_capacity(entries.len());
    for dep in entries {
        let key = dep.to_ascii_lowercase();
        let Some((dep_idx, declared_id)) = id_map.get(&key) else {
            return Err(format!(
                "commands[{index}]: {field} references unknown id '{dep}'."
            ));
        };
        if declared_id != dep {
            return Err(format!(
                "commands[{index}]: {field} references unknown id '{dep}' (case mismatch with '{declared_id}')."
            ));
        }
        if *dep_idx == index {
            return Err(format!(
                "commands[{index}]: cannot depend on itself ('{dep}')."
            ));
        }
        if seen.insert(*dep_idx) {
            resolved.push(*dep_idx);
        }
    }
    Ok(resolved)
}

/// Validate `id`, `after`, and `after_any` declarations across a batch and run Kahn cycle detection.
pub(crate) fn validate_dag_graph(items: &[BatchCommandItem]) -> Result<ValidatedDag, String> {
    let n = items.len();
    let has_dag = items
        .iter()
        .any(|it| it.id.is_some() || it.after.is_some() || it.after_any.is_some());

    if !has_dag {
        return Ok(ValidatedDag {
            after: vec![Vec::new(); n],
            after_any: vec![Vec::new(); n],
            has_dependents: vec![false; n],
        });
    }

    let mut id_map: HashMap<String, (usize, String)> = HashMap::with_capacity(n);
    for (idx, item) in items.iter().enumerate() {
        let Some(ref id) = item.id else {
            continue;
        };
        if !is_valid_dag_id(id) {
            return Err(format!(
                "commands[{idx}]: id must be 1 to {MAX_DAG_ID_LEN} ASCII identifier characters ([A-Za-z_][A-Za-z0-9_]*)."
            ));
        }
        let lower = id.to_ascii_lowercase();
        if let Some((prev, _)) = id_map.insert(lower, (idx, id.clone())) {
            return Err(format!(
                "commands[{idx}]: duplicate id '{id}' (case-insensitive collision with commands[{prev}])."
            ));
        }
    }

    let mut after = Vec::with_capacity(n);
    let mut after_any = Vec::with_capacity(n);
    let mut dependents = vec![Vec::new(); n];
    let mut in_degree = vec![0usize; n];
    let mut has_dependents = vec![false; n];

    for (idx, item) in items.iter().enumerate() {
        let req_deps = resolve_dep_list(item.after.as_deref(), idx, "after", &id_map)?;
        let any_deps = resolve_dep_list(item.after_any.as_deref(), idx, "after_any", &id_map)?;
        for &u in &any_deps {
            if req_deps.contains(&u) {
                let dep_name = items[u].id.as_deref().unwrap_or("?");
                return Err(format!(
                    "commands[{idx}]: '{dep_name}' cannot appear in both after and after_any."
                ));
            }
        }
        in_degree[idx] = req_deps.len() + any_deps.len();
        for &u in &req_deps {
            dependents[u].push(idx);
            has_dependents[u] = true;
        }
        for &u in &any_deps {
            dependents[u].push(idx);
            has_dependents[u] = true;
        }
        after.push(req_deps);
        after_any.push(any_deps);
    }

    // Kahn's topological sort for cycle detection.
    let mut queue: VecDeque<usize> = in_degree
        .iter()
        .enumerate()
        .filter_map(|(i, &deg)| (deg == 0).then_some(i))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        for &v in &dependents[u] {
            in_degree[v] -= 1;
            if in_degree[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    if visited < n {
        let cycle_nodes: Vec<String> = in_degree
            .iter()
            .enumerate()
            .filter(|&(_, &deg)| deg > 0)
            .map(|(i, _)| {
                items[i]
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("commands[{i}]"))
            })
            .collect();
        return Err(format!(
            "commands dependency cycle detected involving: {}.",
            cycle_nodes.join(", ")
        ));
    }

    Ok(ValidatedDag {
        after,
        after_any,
        has_dependents,
    })
}

/// Materialize `OUT_<id>` / `FILE_<id>` environment pairs for direct upstream dependencies.
pub(crate) fn materialize_dep_env(
    dep_indices: &[usize],
    outputs: &[Option<DagNodeOutput>],
    items: &[PreparedBatchItem],
    spill: &mut DagTempDir,
) -> Result<Vec<(String, String)>, String> {
    let mut env = Vec::new();
    let mut total_out_bytes = 0usize;
    for &u in dep_indices {
        let Some(ref id) = items[u].id else {
            continue;
        };
        let Some(ref out) = outputs[u] else {
            continue;
        };
        let raw = &out.stdout;
        let trimmed = raw.trim_end_matches(['\r', '\n']).replace('\0', "");
        let mut need_file = raw.len() > DAG_FILE_SPILL_THRESHOLD_BYTES;
        if trimmed.len() <= DAG_OUT_ENV_MAX_BYTES
            && total_out_bytes.saturating_add(trimmed.len()) <= DAG_TOTAL_OUT_ENV_CAP_BYTES
        {
            total_out_bytes += trimmed.len();
            env.push((format!("OUT_{id}"), trimmed));
        } else {
            need_file = true;
        }
        if need_file {
            let path = spill.ensure_spill_file(u, id, raw).map_err(|err| {
                format!("Failed to write DAG spill file for dependency '{id}': {err}")
            })?;
            env.push((format!("FILE_{id}"), path.to_string_lossy().into_owned()));
        }
    }
    Ok(env)
}

struct DagState {
    remaining_deps: Vec<usize>,
    ready: VecDeque<usize>,
    dep_skip: Vec<Option<(ErrorCode, &'static str)>>,
    outputs: Vec<Option<DagNodeOutput>>,
    spill: DagTempDir,
    settled_count: usize,
    total: usize,
}

/// Concurrent DAG work scheduler driving `exec_batch` workers without lost wakeups.
pub(crate) struct DagScheduler {
    items: Arc<Vec<PreparedBatchItem>>,
    dependents: Vec<Vec<(usize, bool)>>,
    state: Mutex<DagState>,
    seq_tx: watch::Sender<u64>,
    seq_rx: watch::Receiver<u64>,
}

impl DagScheduler {
    pub(crate) fn from_prepared(items: Arc<Vec<PreparedBatchItem>>) -> Self {
        let n = items.len();
        let mut dependents = vec![Vec::new(); n];
        let mut remaining_deps = vec![0usize; n];
        let mut ready = VecDeque::new();

        for (idx, item) in items.iter().enumerate() {
            let deg = item.after.len() + item.after_any.len();
            remaining_deps[idx] = deg;
            if deg == 0 {
                ready.push_back(idx);
            }
            for &u in &item.after {
                dependents[u].push((idx, true));
            }
            for &u in &item.after_any {
                dependents[u].push((idx, false));
            }
        }

        let (seq_tx, seq_rx) = watch::channel(0u64);
        Self {
            items,
            dependents,
            state: Mutex::new(DagState {
                remaining_deps,
                ready,
                dep_skip: vec![None; n],
                outputs: (0..n).map(|_| None).collect(),
                spill: DagTempDir::default(),
                settled_count: 0,
                total: n,
            }),
            seq_tx,
            seq_rx,
        }
    }

    pub(crate) async fn pop_ready(&self) -> Option<(usize, Option<(ErrorCode, &'static str)>)> {
        let mut rx = self.seq_rx.clone();
        loop {
            let next = {
                let mut st = self.state.lock();
                if let Some(idx) = st.ready.pop_front() {
                    Some(Some((idx, st.dep_skip[idx])))
                } else if st.settled_count == st.total {
                    Some(None)
                } else {
                    let _ = *rx.borrow_and_update();
                    None
                }
            };
            match next {
                Some(res) => return res,
                None => {
                    if rx.changed().await.is_err() {
                        return None;
                    }
                }
            }
        }
    }

    pub(crate) fn build_dep_env(&self, idx: usize) -> Result<Vec<(String, String)>, String> {
        let item = &self.items[idx];
        if item.after.is_empty() && item.after_any.is_empty() {
            return Ok(Vec::new());
        }
        let deps: Vec<usize> = item
            .after
            .iter()
            .chain(item.after_any.iter())
            .copied()
            .collect();
        let mut st = self.state.lock();
        let DagState {
            ref outputs,
            ref mut spill,
            ..
        } = *st;
        materialize_dep_env(&deps, outputs, &self.items, spill)
    }

    pub(crate) fn finish_node(&self, idx: usize, outcome: DagOutcome, stdout: Option<String>) {
        let mut st = self.state.lock();
        if let Some(text) = stdout
            && self.items[idx].has_dependents
        {
            st.outputs[idx] = Some(DagNodeOutput { stdout: text });
        }
        st.settled_count += 1;
        for &(dep, require_success) in &self.dependents[idx] {
            if require_success && outcome != DagOutcome::Succeeded {
                st.dep_skip[dep].get_or_insert((
                    ErrorCode::BatchDepFailed,
                    "Skipped because an upstream dependency did not succeed.",
                ));
            } else if !require_success && outcome == DagOutcome::HandedOff {
                st.dep_skip[dep].get_or_insert((
                    ErrorCode::BatchDepFailed,
                    "Skipped because an upstream dependency handed off and is still running.",
                ));
            }
            st.remaining_deps[dep] -= 1;
            if st.remaining_deps[dep] == 0 {
                st.ready.push_back(dep);
            }
        }
        self.seq_tx.send_modify(|n| *n += 1);
    }
}

pub(crate) fn build_node_dep_env(
    scheduler: Option<&DagScheduler>,
    idx: usize,
) -> Result<Vec<(String, String)>, String> {
    match scheduler {
        Some(s) => s.build_dep_env(idx),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn settle_dag_node_outcome(
    scheduler: Option<&DagScheduler>,
    registry: &JobRegistry,
    has_dep_env: bool,
    is_not_started: bool,
    clean_success: bool,
    tagged: &Value,
) -> DagOutcome {
    if is_not_started {
        return DagOutcome::NotStarted;
    }
    if let Some(job_id) = tagged.get("job_id").and_then(Value::as_str) {
        if has_dep_env && let Some(sched) = scheduler {
            let guard = sched.state.lock().spill.guard_handle();
            if let (Some(guard), Some(job)) = (guard, registry.get_job(job_id)) {
                job.attach_runtime_guard(guard);
            }
        }
        return DagOutcome::HandedOff;
    }
    if clean_success {
        DagOutcome::Succeeded
    } else {
        DagOutcome::Failed
    }
}

#[cfg(test)]
#[path = "batch_dag_tests.rs"]
mod tests;
