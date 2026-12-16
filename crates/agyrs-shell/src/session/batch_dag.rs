//! Lightweight DAG validation, Kahn cycle detection, upstream stdout/file env passing
//! (`OUT_<id>` inline up to 16 KiB / 24 KiB total; `FILE_<id>` when `raw_file: true` or
//! stdout spills >4 KiB / total `OUT_*` >24 KiB — read as `$OUT_<id>` / `$FILE_<id>` in bash
//! and `$env:OUT_<id>` / `$env:FILE_<id>` in pwsh), and concurrent worker scheduling for `exec_batch`.

use crate::exec::ExecOptions;
use crate::jobs::JobRegistry;
use crate::output::{
    OutputChannel, RawReader, decode_bytes_with_loss, has_ansi_introducer, strip_ansi,
};
use crate::session::batch::{BatchCommandItem, PreparedBatchItem};
use crate::shared::limits::MAX_BATCH_COMMANDS;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

mod inputs;
pub(super) use inputs::{InputRefs, append_warning, inherited_env};

pub(super) const INPUT_WARNING_PREFIX: &str = "Batch input ";
pub(crate) const MAX_DAG_ID_LEN: usize = 32;
pub(crate) const DAG_OUT_ENV_MAX_BYTES: usize = 16_384;
pub(crate) const DAG_FILE_SPILL_THRESHOLD_BYTES: usize = 4_096;
pub(crate) const DAG_TOTAL_OUT_ENV_CAP_BYTES: usize = 24_576;

/// Validated DAG metadata computed by [`validate_dag_graph`].
#[derive(Debug, Clone)]
pub(crate) struct ValidatedDag {
    pub(crate) after: Vec<Vec<usize>>,
    pub(crate) after_any: Vec<Vec<usize>>,
    pub(crate) inputs: Vec<Vec<usize>>,
    pub(crate) input_refs: Vec<InputRefs>,
}

/// Only small text stays in the scheduler after a producer settles.
#[derive(Debug, Clone)]
pub(crate) struct DagNodeOutput {
    inline: Option<Box<str>>,
    stripped_nul: bool,
    decode_loss: bool,
    file: DagFile,
}

#[derive(Debug, Clone)]
enum DagFile {
    Small(Box<str>),
    Spilled(PathBuf),
}

#[derive(Clone)]
pub(crate) struct DagCapture {
    node_idx: usize,
    id: String,
    raw_file: bool,
    spill: Arc<Mutex<DagTempDir>>,
}

impl DagCapture {
    pub(super) fn capture(
        &self,
        ch: &OutputChannel,
        opts: &ExecOptions,
    ) -> Result<DagNodeOutput, String> {
        // Limit full-stream decoding to one producer per batch. Persist large values once,
        // before result rendering or registry eviction can discard the channel's spill.
        if !ch.reached_eof() {
            return Err(format!(
                "Cannot pass complete stdout for dependency '{}': capture ended before stdout reached EOF.",
                self.id
            ));
        }
        let mut spill = self.spill.lock();
        let mut reader = RawReader::new(ch);
        let total = ch.total_bytes();
        let mut bytes = Vec::new();
        let retained = if reader.readable() >= total {
            reader.read_into(0, total as usize, &mut bytes);
            bytes.len() as u64
        } else {
            reader.readable()
        };
        if retained != total {
            return Err(format!(
                "Cannot pass complete stdout for dependency '{}': retained {retained} of {total} bytes ({}).",
                self.id,
                reader.error().unwrap_or("retention limit or short read")
            ));
        }

        let encoding = opts.encoding.unwrap_or_else(|| ch.encoding());
        let (mut text, decode_loss) =
            decode_bytes_with_loss(&bytes, encoding, true, encoding.fallback_encoding());
        let raw_file = self.raw_file.then_some(bytes);
        if opts.effective_strip_ansi() && has_ansi_introducer(&text) {
            text = strip_ansi(&text);
        }
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let inline = (trimmed
            .bytes()
            .filter(|&b| b != 0)
            .take(DAG_OUT_ENV_MAX_BYTES + 1)
            .count()
            <= DAG_OUT_ENV_MAX_BYTES)
            .then(|| trimmed.replace('\0', "").into_boxed_str());
        let stripped_nul = inline
            .as_ref()
            .is_some_and(|value| value.len() < trimmed.len());
        let file = if self.raw_file || text.len() > DAG_FILE_SPILL_THRESHOLD_BYTES {
            let contents = raw_file.as_deref().unwrap_or(text.as_bytes());
            DagFile::Spilled(
                spill
                    .ensure_spill_file(self.node_idx, &self.id, contents)?
                    .to_owned(),
            )
        } else {
            DagFile::Small(text.into_boxed_str())
        };
        Ok(DagNodeOutput {
            inline,
            stripped_nul,
            decode_loss,
            file,
        })
    }
}

/// Settlement outcome of a single DAG node used to drive downstream gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DagOutcome {
    Succeeded,
    Failed,
    /// A process is still outstanding and retains its tag until a verified resume.
    HandedOff,
    /// No process started, but dependents must wait for a later dispatch.
    Deferred,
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
    guard: Option<DagTempDirGuard>,
    files: HashMap<usize, PathBuf>,
}

impl DagTempDir {
    pub(crate) fn ensure_spill_file(
        &mut self,
        node_idx: usize,
        id: &str,
        stdout: &[u8],
    ) -> Result<&Path, String> {
        if !self.files.contains_key(&node_idx) {
            let dir = match self.guard {
                Some(ref existing) => existing.0.clone(),
                None => {
                    let created =
                        std::env::temp_dir().join(format!("agyrs-dag-{}", Uuid::new_v4().simple()));
                    std::fs::create_dir(&created)
                        .map_err(|e| format!("Cannot create DAG spill directory: {e}"))?;
                    self.guard = Some(DagTempDirGuard(created.clone()));
                    created
                }
            };
            let path = dir.join(format!("node-{id}.out"));
            std::fs::write(&path, stdout)
                .map_err(|e| format!("Cannot write DAG file for dependency '{id}': {e}"))?;
            self.files.insert(node_idx, path);
        }
        Ok(self.files[&node_idx].as_path())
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
    let minimum = usize::from(field != "inputs");
    if entries.len() < minimum || entries.len() >= MAX_BATCH_COMMANDS {
        return Err(format!(
            "commands[{index}]: {field} must contain {minimum} to {} entries.",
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

pub(crate) fn validate_dag_graph(items: &[BatchCommandItem]) -> Result<ValidatedDag, String> {
    let n = items.len();
    if n > MAX_BATCH_COMMANDS {
        return Err(format!(
            "A DAG supports up to {MAX_BATCH_COMMANDS} commands."
        ));
    }
    for (idx, item) in items.iter().enumerate() {
        if item
            .mutex
            .as_deref()
            .is_some_and(|tag| !is_valid_dag_id(tag))
        {
            return Err(format!(
                "commands[{idx}]: mutex must be a 1 to {MAX_DAG_ID_LEN} character ASCII identifier ([A-Za-z_][A-Za-z0-9_]*)."
            ));
        }
        if item.raw_file == Some(true) && item.id.is_none() {
            return Err(format!(
                "commands[{idx}]: raw_file requires 'id' and at least one downstream dependent."
            ));
        }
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
    let mut inputs = Vec::with_capacity(n);
    let mut input_refs = Vec::with_capacity(n);

    for (idx, item) in items.iter().enumerate() {
        let req_deps = resolve_dep_list(item.after.as_deref(), idx, "after", &id_map)?;
        let mut any_deps = resolve_dep_list(item.after_any.as_deref(), idx, "after_any", &id_map)?;
        for &u in &any_deps {
            if req_deps.contains(&u) {
                let dep_name = items[u].id.as_deref().unwrap_or("?");
                return Err(format!(
                    "commands[{idx}]: '{dep_name}' cannot appear in both after and after_any."
                ));
            }
        }
        let refs = inputs::scan(item, &id_map);
        let sources = if item.inputs.is_some() {
            resolve_dep_list(item.inputs.as_deref(), idx, "inputs", &id_map)?
        } else {
            req_deps
                .iter()
                .chain(&any_deps)
                .copied()
                .filter(|&source| refs[source].mentioned)
                .collect()
        };
        for &source in &sources {
            if !req_deps.contains(&source) && !any_deps.contains(&source) {
                any_deps.push(source);
            }
        }
        if item.finally == Some(true) {
            if !req_deps.is_empty() {
                return Err(format!(
                    "commands[{idx}]: finally cannot require success via after."
                ));
            }
            for (source, upstream) in items.iter().enumerate() {
                if upstream.finally != Some(true) && !any_deps.contains(&source) {
                    any_deps.push(source);
                }
            }
            if any_deps.is_empty() {
                return Err(format!(
                    "commands[{idx}]: finally requires a non-final node."
                ));
            }
        }
        in_degree[idx] = req_deps.len() + any_deps.len();
        for &source in req_deps.iter().chain(&any_deps) {
            if items[source].finally == Some(true) {
                return Err(format!("commands[{idx}]: cannot depend on a finally node."));
            }
            dependents[source].push(idx);
        }
        inputs.push(sources);
        input_refs.push(refs);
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

    for (idx, item) in items.iter().enumerate() {
        let has_potential_consumer = dependents[idx]
            .iter()
            .any(|&dep| items[dep].inputs.is_none() || inputs[dep].contains(&idx));
        if item.raw_file == Some(true) && !has_potential_consumer {
            let id = item.id.as_deref().unwrap_or("?");
            return Err(format!(
                "commands[{idx}]: raw_file has no effect because no downstream command depends on '{id}'."
            ));
        }
    }

    Ok(ValidatedDag {
        after,
        after_any,
        inputs,
        input_refs,
    })
}

/// Materialize `OUT_<id>` / `FILE_<id>` environment pairs for direct upstream dependencies.
pub(crate) fn materialize_dep_env(
    dep_indices: &[usize],
    outputs: &[Option<Result<DagNodeOutput, String>>],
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
            return Err(format!(
                "No complete stdout for dependency '{id}'. Check its status and timeout, or use after_any with inputs:[] for ordering only."
            ));
        };
        let out = out.as_ref().map_err(String::clone)?;
        let inline = out
            .inline
            .as_ref()
            .filter(|v| total_out_bytes + v.len() <= DAG_TOTAL_OUT_ENV_CAP_BYTES);
        if let Some(value) = inline {
            total_out_bytes += value.len();
            env.push((format!("OUT_{id}"), value.to_string()));
        }
        let path = match &out.file {
            DagFile::Spilled(path) => path.as_path(),
            DagFile::Small(_) if inline.is_some() => continue,
            DagFile::Small(text) => spill.ensure_spill_file(u, id, text.as_bytes())?,
        };
        env.push((format!("FILE_{id}"), path.to_string_lossy().into_owned()));
    }
    Ok(env)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DagSkip {
    DependencyFailed,
    WaitingUpstream,
    WaitingMutex,
}

impl DagSkip {
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::DependencyFailed => "Skipped because an upstream dependency did not succeed.",
            Self::WaitingUpstream => {
                "Waiting for an upstream exit. Resume this batch once the job settles."
            }
            Self::WaitingMutex => "Waiting for a command with the same mutex to exit.",
        }
    }
}

enum MutexOwner {
    Running,
    HandedOff,
}

struct DagState {
    mutexes: HashMap<Arc<str>, MutexOwner>,
    remaining_deps: Vec<usize>,
    ready: VecDeque<usize>,
    dep_skip: Vec<Option<DagSkip>>,
    outputs: Vec<Option<Result<DagNodeOutput, String>>>,
    settled_count: usize,
    total: usize,
}

impl DagState {
    /// Claim a tag under the ready-queue lock. A busy tag must not occupy a worker
    /// or create an ordering edge that could conflict with an explicit dependency.
    fn take_ready(&mut self, items: &[PreparedBatchItem]) -> Option<(usize, Option<DagSkip>)> {
        for (pos, &idx) in self.ready.iter().enumerate() {
            if self.dep_skip[idx].is_none()
                && let Some(tag) = &items[idx].mutex
            {
                match self.mutexes.get(tag) {
                    Some(MutexOwner::Running) => continue,
                    Some(MutexOwner::HandedOff) => self.dep_skip[idx] = Some(DagSkip::WaitingMutex),
                    None => {
                        self.mutexes.insert(Arc::clone(tag), MutexOwner::Running);
                    }
                }
            }
            self.ready.remove(pos);
            return Some((idx, self.dep_skip[idx]));
        }
        None
    }
}

/// Concurrent DAG work scheduler driving `exec_batch` workers without lost wakeups.
pub(crate) struct DagScheduler {
    items: Arc<[PreparedBatchItem]>,
    dependents: Vec<Vec<(usize, bool)>>,
    state: Mutex<DagState>,
    spill: Arc<Mutex<DagTempDir>>,
    seq_tx: watch::Sender<u64>,
    seq_rx: watch::Receiver<u64>,
}

impl DagScheduler {
    pub(crate) fn from_prepared(items: Arc<[PreparedBatchItem]>) -> Self {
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
                mutexes: HashMap::new(),
                remaining_deps,
                ready,
                dep_skip: vec![None; n],
                outputs: (0..n).map(|_| None).collect(),
                settled_count: 0,
                total: n,
            }),
            spill: Arc::default(),
            seq_tx,
            seq_rx,
        }
    }

    pub(super) async fn pop_ready(&self) -> Option<(usize, Option<DagSkip>)> {
        let mut rx = self.seq_rx.clone();
        loop {
            let next = {
                let mut st = self.state.lock();
                if let Some(next) = st.take_ready(&self.items) {
                    Some(Some(next))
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
        let outputs = self.state.lock().outputs.clone();
        materialize_dep_env(&item.inputs, &outputs, &self.items, &mut self.spill.lock())
    }

    pub(super) fn resume_outputs(&self) -> Vec<Option<Result<DagNodeOutput, String>>> {
        std::mem::take(&mut self.state.lock().outputs)
    }

    pub(super) fn spill_guard(&self) -> Arc<Mutex<DagTempDir>> {
        Arc::clone(&self.spill)
    }

    pub(super) fn use_spill(&mut self, spill: Arc<Mutex<DagTempDir>>) {
        self.spill = spill;
    }

    pub(super) fn capture_for(&self, idx: usize) -> Option<DagCapture> {
        let item = &self.items[idx];
        if !item.capture_stdout {
            return None;
        }
        Some(DagCapture {
            id: item.id.clone()?,
            node_idx: idx,
            raw_file: item.raw_file,
            spill: Arc::clone(&self.spill),
        })
    }

    pub(crate) fn finish_node(
        &self,
        idx: usize,
        outcome: DagOutcome,
        stdout: Option<Result<DagNodeOutput, String>>,
    ) {
        let mut st = self.state.lock();
        if st.dep_skip[idx].is_none()
            && let Some(tag) = &self.items[idx].mutex
        {
            if outcome == DagOutcome::HandedOff {
                st.mutexes.insert(Arc::clone(tag), MutexOwner::HandedOff);
            } else {
                st.mutexes.remove(tag);
            }
        }
        st.outputs[idx] = stdout;
        st.settled_count += 1;
        for &(dep, require_success) in &self.dependents[idx] {
            // A confirmed failure on `after` permanently blocks the dependent, even
            // when another upstream hands off later. Keep the reason order-independent.
            if matches!(outcome, DagOutcome::HandedOff | DagOutcome::Deferred)
                && st.dep_skip[dep].is_none()
            {
                st.dep_skip[dep] = Some(DagSkip::WaitingUpstream);
            } else if require_success
                && matches!(outcome, DagOutcome::Failed | DagOutcome::NotStarted)
            {
                st.dep_skip[dep] = Some(DagSkip::DependencyFailed);
            }
            st.remaining_deps[dep] -= 1;
            if st.remaining_deps[dep] == 0 {
                st.ready.push_back(dep);
            }
        }
        self.seq_tx.send_modify(|n| *n += 1);
    }
}

pub(crate) async fn build_node_dep_env(
    scheduler: Option<&Arc<DagScheduler>>,
    idx: usize,
) -> Result<Vec<(String, String)>, String> {
    let Some(scheduler) = scheduler else {
        return Ok(Vec::new());
    };
    let item = &scheduler.items[idx];
    if item.inputs.is_empty() {
        return Ok(Vec::new());
    }
    let scheduler = Arc::clone(scheduler);
    tokio::task::spawn_blocking(move || scheduler.build_dep_env(idx))
        .await
        .map_err(|err| format!("DAG input preparation failed: {err}"))?
}

pub(crate) fn settle_dag_node_outcome(
    scheduler: Option<&Arc<DagScheduler>>,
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
        if has_dep_env
            && let Some(sched) = scheduler
            && let Some(job) = registry.get_job(job_id)
        {
            let guard = Arc::clone(&sched.spill);
            job.attach_runtime_guard(guard);
        }
        return DagOutcome::HandedOff;
    }
    // A synchronous stop can fail without a reachable job handle.
    if tagged["still_running"] == true {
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
