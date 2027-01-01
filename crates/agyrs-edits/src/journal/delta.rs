use super::{Session, evidence, now_ms, registry, storage};
use agyrs_core::ignore_rules::path_has_default_ignored_segment;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, resolve_plugin_data_dir};
use agyrs_core::rev::sha256_hex;
use agyrs_core::workspace::{read_snapshot_file, walk_snapshot};
use agyrs_verify::delta::Observation;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

mod selector;
use selector::has_partial_test_selector;

#[cfg(test)]
mod tests;

const FILE_NAME: &str = "verify-delta-v1.json";
const MAX_HISTORY: usize = 16;
const MAX_STATE: u64 = 448 * 1024;
const TTL_MS: u128 = 7 * 24 * 3600 * 1000;
const MAX_SNAPSHOT_FILES: usize = 4096;
const MAX_SNAPSHOT_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_SNAPSHOT_DEPTH: usize = 48;
const MAX_SNAPSHOT_FILE_BYTES: usize = 2 * 1024 * 1024;

type SnapshotProvider = fn(&Path) -> Option<BTreeMap<String, String>>;

static SNAPSHOT_PROVIDER: OnceLock<SnapshotProvider> = OnceLock::new();

/// Registers a host workspace inventory callback (such as `capture_worktree_evidence`) so
/// `verify_delta` shares the exact same tracked-hidden-file, ignore, and symlink rules as
/// `changes` (idempotent; first registration wins).
pub fn register_snapshot_provider(provider: SnapshotProvider) {
    let _ = SNAPSHOT_PROVIDER.set(provider);
}

/// Computes the canonical SHA-256 fingerprint for a POSIX-relative file digest inventory.
pub fn fingerprint_files(files: &BTreeMap<String, String>) -> Option<String> {
    Some(sha256_hex(&serde_json::to_vec(files).ok()?))
}

#[derive(Serialize, Deserialize)]
struct Run {
    id: String,
    command: String,
    #[serde(default)]
    partial_test_selector: Option<bool>,
    source: Option<String>,
    anchor: u64,
    time_ms: u128,
    status: String,
    tests: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_count: Option<u64>,
    #[serde(default)]
    fingerprint_version: u32,
    errors: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    skipped_tests: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    confirmed_baselines: BTreeSet<String>,
    #[serde(default)]
    ambiguous_test_names: bool,
    #[serde(default)]
    node_failed: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    node_failures: BTreeSet<String>,
    // None marks records that predate independent runner failure capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_test_failures: Option<BTreeSet<String>>,
    #[serde(default)]
    error_labels: Vec<String>,
}

impl Run {
    fn is_test_failure(&self, error: &str) -> bool {
        is_test_failure_identity(error)
            || is_labeled_test_failure(&self.error_labels, error)
            || self
                .runner_test_failures
                .as_ref()
                .is_some_and(|ids| ids.contains(error))
            || self.node_failures.contains(error)
    }

    fn tests_passed_in(&self, observation: &Observation, recording: &Recording) -> bool {
        if self.ambiguous_test_names {
            return false;
        }
        let mut failures = self
            .errors
            .iter()
            .filter(|id| self.is_test_failure(id))
            .peekable();
        failures.peek().is_some()
            && failures.all(|id| {
                if recording.uncaptured_libtest && id.contains(":cargo:") {
                    return false;
                }
                observation
                    .outcomes
                    .confirms_pass(id, recording.cargo_package.as_deref())
            })
    }

    fn complete(&self) -> bool {
        matches!(self.status.as_str(), "passed" | "failed")
            && self.source.is_some()
            && self.tests != "zero"
    }

    fn missing_skip_evidence(&self, base: &Self) -> bool {
        // Pre-v3 records retained Node skips only. Preserve comparisons for
        // ordinary compiler diagnostics and runs with no disappearing errors.
        self.fingerprint_version < 3
            && !base.errors.is_subset(&self.errors)
            && (self.tests == "ran"
                || base.tests == "ran"
                || base.node_failed
                || base
                    .error_labels
                    .iter()
                    .any(|label| label.starts_with("test:")))
    }

    fn expired(&self, floor: u64) -> bool {
        self.anchor < floor
            || now_ms()
                .checked_sub(self.time_ms)
                .is_none_or(|age| age > TTL_MS)
    }
}

#[derive(Serialize, Deserialize)]
struct History {
    owner: String,
    runs: Vec<Run>,
    #[serde(default)]
    marks: BTreeMap<String, String>,
}

impl History {
    fn empty(owner: &str) -> Self {
        Self {
            owner: owner.into(),
            runs: Vec::new(),
            marks: BTreeMap::new(),
        }
    }

    fn load(session: &Session, owner: &str) -> Result<Self, String> {
        let path = session.dir.join(FILE_NAME);
        let invalid = || "Invalid verify history".to_string();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_STATE => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::empty(owner));
            }
            _ => return Err(invalid()),
        };
        let file = fs::File::open(path).map_err(|_| invalid())?;
        let history: Self =
            serde_json::from_reader(file.take(meta.len())).map_err(|_| invalid())?;
        if history.owner != owner || history.runs.len() > MAX_HISTORY || history.marks.len() > 1024
        {
            return Err(invalid());
        }
        Ok(history)
    }

    fn select_baseline<'a>(
        &'a self,
        session: &Session,
        root: &Path,
        checkpoint: Option<&str>,
        baseline: Option<&'a str>,
    ) -> Result<(Option<u64>, Option<&'a str>), SelectorError> {
        let Some(target) = checkpoint else {
            return Ok((None, baseline));
        };
        let label = session.labels.get(&(root.to_owned(), target.to_owned()));
        let anchor = session.resolve(root, target).map_err(|_| {
            // Resolve errors include user-supplied labels. Only the retention floor
            // establishes expiry, including a failed `last` after history eviction.
            let requested = match target {
                "initial" | "last" => Some(0),
                _ => super::parse_id(target).or(label.copied()),
            };
            if requested.is_some_and(|id| id < session.floor) {
                SelectorError::CheckpointExpired
            } else {
                SelectorError::CheckpointNotFound
            }
        })?;
        if label.is_none() {
            return Ok((Some(anchor), baseline));
        }
        let pin = self
            .marks
            .get(&sha256_hex(target.as_bytes()))
            .ok_or(SelectorError::CheckpointUnpinned)?;
        if baseline.is_some_and(|id| id != pin) {
            return Err(SelectorError::BaselineMismatch);
        }
        Ok((Some(anchor), Some(pin)))
    }

    fn save(&self, session: &Session) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|err| err.to_string())?;
        if bytes.len() as u64 > MAX_STATE {
            return Err("Verify history exceeds storage budget".into());
        }
        storage::write_atomic_file(&session.dir, FILE_NAME, &bytes).map_err(|err| err.to_string())
    }
}

/// Scans visible regular files under `root` using the shared ignore, hidden-file, and symlink
/// policy (used when no Git-HEAD-aware inventory provider is registered).
pub fn scan_workspace_files(root: &Path) -> Option<BTreeMap<String, String>> {
    let root = canonicalize_best_effort(root);
    let started = Instant::now();
    let walk = walk_snapshot(&root, MAX_SNAPSHOT_DEPTH, BTreeSet::new());
    let mut budget = MAX_SNAPSHOT_TOTAL_BYTES;
    let mut files = BTreeMap::new();
    for item in walk {
        if started.elapsed() > Duration::from_secs(2)
            || files.len() >= MAX_SNAPSHOT_FILES
            || budget == 0
        {
            return None;
        }
        let Ok(entry) = item else {
            return None;
        };
        if entry.depth() == MAX_SNAPSHOT_DEPTH || entry.error().is_some() {
            return None;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let limit = budget.min(MAX_SNAPSHOT_FILE_BYTES);
        let (relative, bytes) = read_snapshot_file(&root, entry.path(), limit)?;
        budget -= bytes.len();
        files.insert(relative, sha256_hex(&bytes));
    }
    Some(files)
}

fn snapshot(root: &Path) -> Option<String> {
    let root = canonicalize_best_effort(root);
    let files = if let Some(provider) = SNAPSHOT_PROVIDER.get() {
        provider(&root)?
    } else {
        scan_workspace_files(&root)?
    };
    fingerprint_files(&files)
}

struct Scope {
    root: PathBuf,
    session_id: String,
    owner: String,
}

pub(super) struct Mark {
    owner: String,
    label: String,
    source: String,
}

impl Mark {
    pub(super) fn prepare(cwd: &Path, session_id: Option<&str>, label: &str) -> Option<Self> {
        let scope = Scope::new(cwd, session_id);
        let has_baseline = scope
            .with_history(|session, history| {
                Ok(history.runs.last().is_some_and(|run| {
                    run.complete()
                        && !run.expired(session.floor)
                        && session.advance_discarded(run.anchor) == session.latest
                }))
            })
            .ok()?;
        if !has_baseline {
            return None;
        }
        Some(Self {
            owner: scope.owner,
            label: label.into(),
            source: snapshot(&scope.root)?,
        })
    }

    pub(super) fn pin(self, session: &Session, root: &Path) -> Result<bool, String> {
        let mut history = History::load(session, &self.owner)?;
        let anchor = session.labels.get(&(root.to_owned(), self.label.clone()));
        if let Some(run) = history.runs.last()
            && run.complete()
            && anchor.is_some_and(|&a| {
                session.advance_discarded(a) == session.advance_discarded(run.anchor)
            })
            && run.source.as_ref() == Some(&self.source)
        {
            history
                .marks
                .insert(sha256_hex(self.label.as_bytes()), run.id.clone());
            history.save(session)?;
            return Ok(true);
        }
        Ok(false)
    }
}

impl Scope {
    fn new(cwd: &Path, session_id: Option<&str>) -> Self {
        let root = canonicalize_best_effort(cwd);
        let session_id = registry::resolve_session_id(&root, session_id);
        let owner = sha256_hex(format!("{}\0{session_id}", root.display()).as_bytes());
        Self {
            root,
            session_id,
            owner,
        }
    }

    fn with_history<T>(
        &self,
        action: impl FnOnce(&Session, History) -> Result<T, String>,
    ) -> Result<T, String> {
        registry::with_session_for_scope(&self.root, Some(&self.session_id), |session| {
            action(session, History::load(session, &self.owner)?)
        })
    }

    fn read_history<T>(&self, inspect: impl Fn(&Session, History) -> T) -> Result<T, String> {
        let scope = registry::resolve_scope(&self.root, Some(&self.session_id));
        if let Some(data) = resolve_plugin_data_dir() {
            if let Some((session, _lock)) =
                evidence::open_read_only(data, &self.root, &scope, storage::ReadView::VerifyDelta)?
            {
                return Ok(inspect(&session, History::load(&session, &self.owner)?));
            }
        } else if let Some(result) = registry::peek_session(&scope, |session| {
            session.check_workspace(&self.root)?;
            Ok(inspect(session, History::load(session, &self.owner)?))
        }) {
            return result;
        }
        // Preserve no_baseline and selector errors without opening an empty store.
        Ok(inspect(&Session::default(), History::empty(&self.owner)))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| err.to_string())?
}

/// Extra execution inputs affect the command fingerprint. Only native argv
/// replaces shell tokenization when checking which tests were selected.
#[derive(Default)]
pub struct ExecInputs<'a> {
    pub args: Option<&'a [String]>,
    pub stdin: Option<&'a str>,
    pub login: bool,
}

impl ExecInputs<'_> {
    fn fingerprint(&self, command: &str, shell: &str, run_dir: &Path) -> String {
        // Keep the existing exec identity format. NUL cannot occur in a plain command.
        let encoded = (self.login || self.stdin.is_some() || self.args.is_some()).then(|| {
            format!(
                "\0{}",
                serde_json::json!([command, self.args, self.stdin, self.login])
            )
        });
        let identity = encoded.as_deref().unwrap_or(command);
        sha256_hex(format!("{shell}\0{}\0{identity}", run_dir.display()).as_bytes())
    }
}

pub struct Recording {
    scope: Scope,
    id: String,
    cargo_package: Option<String>,
    uncaptured_libtest: bool,
}

impl Recording {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub async fn begin(
        cwd: &Path,
        session_id: Option<&str>,
        command: &str,
        shell: &str,
        run_dir: &Path,
    ) -> Result<Self, String> {
        Self::begin_exec(
            cwd,
            session_id,
            command,
            shell,
            run_dir,
            ExecInputs::default(),
        )
        .await
    }

    pub async fn begin_exec(
        cwd: &Path,
        session_id: Option<&str>,
        command: &str,
        shell: &str,
        run_dir: &Path,
        inputs: ExecInputs<'_>,
    ) -> Result<Self, String> {
        let scope = Scope::new(cwd, session_id);
        let run_dir = canonicalize_best_effort(run_dir);
        let covered = rel_posix_under(&scope.root, &run_dir)
            .is_some_and(|relative| !path_has_default_ignored_segment(&relative));
        let partial_test_selector = match inputs.args {
            Some(args) => selector::native_has_partial_test_selector(command, args),
            None => has_partial_test_selector(command),
        };
        let cargo_package = selector::single_cargo_package(command, inputs.args);
        let uncaptured_libtest = selector::uncaptured_libtest(command, inputs.args);
        let command = inputs.fingerprint(command, shell, &run_dir);
        blocking(move || {
            let source = if covered { snapshot(&scope.root) } else { None };
            let id = scope.with_history(|session, mut history| {
                let time_ms = now_ms();
                let previous = history.runs.last().map_or("", |run| run.id.as_str());
                let id = sha256_hex(
                    format!("{}:{command}:{time_ms}:{previous}", scope.owner).as_bytes(),
                )[..24]
                    .to_owned();
                if history.runs.len() == MAX_HISTORY {
                    let evicted = history.runs.remove(0);
                    history.marks.retain(|_, id| *id != evicted.id);
                }
                history.runs.push(Run {
                    id: id.clone(),
                    command,
                    partial_test_selector: Some(partial_test_selector),
                    source,
                    anchor: session.latest,
                    time_ms,
                    status: "incomplete".into(),
                    tests: "unknown".into(),
                    test_count: None,
                    fingerprint_version: agyrs_verify::delta::FINGERPRINT_VERSION,
                    errors: BTreeSet::new(),
                    skipped_tests: BTreeSet::new(),
                    confirmed_baselines: BTreeSet::new(),
                    ambiguous_test_names: false,
                    node_failed: false,
                    node_failures: BTreeSet::new(),
                    runner_test_failures: Some(BTreeSet::new()),
                    error_labels: Vec::new(),
                });
                history.save(session)?;
                Ok(id)
            })?;
            Ok(Self {
                scope,
                id,
                cargo_package,
                uncaptured_libtest,
            })
        })
        .await
    }

    pub async fn finish(self, observation: Observation) -> Result<String, String> {
        let id = self.id.clone();
        self.finish_status(observation)
            .await
            .map(|status| format!("{id} {status}"))
    }

    pub async fn finish_status(self, observation: Observation) -> Result<String, String> {
        blocking(move || {
            let source = if matches!(observation.status, "passed" | "failed") {
                snapshot(&self.scope.root)
            } else {
                None
            };
            self.scope.with_history(|session, mut history| {
                let index = history
                    .runs
                    .iter()
                    .position(|run| run.id == self.id)
                    .ok_or("Expired verify run")?;
                let (earlier, rest) = history.runs.split_at_mut(index);
                let run = &mut rest[0];
                run.tests = observation.tests.into();
                run.test_count = observation.test_count;
                run.status = observation.status.into();
                if session.advance_discarded(run.anchor) != session.latest
                    || source != run.source
                    || source.is_none()
                {
                    if matches!(observation.status, "passed" | "failed") {
                        run.status = if source.is_none() || run.source.is_none() {
                            "incomplete"
                        } else {
                            "stale"
                        }
                        .into();
                    }
                    run.source = None;
                }
                run.node_failed = observation.outcomes.node_failed;
                run.ambiguous_test_names = observation.outcomes.has_ambiguous_failures();
                run.node_failures = observation.outcomes.node_failures().clone();
                run.runner_test_failures =
                    Some(observation.outcomes.runner_test_failures().clone());
                // Comparisons certify all failed cases together. Keep at most
                // one run ID per retained baseline, never the full pass list.
                run.confirmed_baselines = earlier
                    .iter()
                    .filter(|base| {
                        base.command == run.command
                            && base.complete()
                            && base.fingerprint_version == run.fingerprint_version
                            && base.tests_passed_in(&observation, &self)
                    })
                    .map(|base| base.id.clone())
                    .collect();
                (run.errors, run.skipped_tests) =
                    observation.outcomes.recorded(observation.fingerprints);
                // Tagged Node errors already identify their runner beyond the
                // label preview. Only opaque fingerprints need the extra index.
                run.node_failures.retain(|id| run.errors.contains(id));
                run.error_labels = observation.error_labels;
                let status = run.status.clone();
                history.save(session)?;
                Ok(status)
            })
        })
        .await
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Summary {
    pub verify: String,
    pub new: usize,
    pub resolved: usize,
    pub existing: usize,
    pub tests: String,
    pub complete: bool,
}

pub struct ChangeVerification {
    baseline: String,
    current: String,
    summary: Summary,
}

impl ChangeVerification {
    pub(super) fn load(
        session: &Session,
        root: &Path,
        session_id: &str,
        target: &str,
        anchor: u64,
    ) -> Option<Self> {
        let scope = Scope::new(root, Some(session_id));
        let history = History::load(session, &scope.owner).ok()?;
        let pin = history.marks.get(&sha256_hex(target.as_bytes()))?;
        let baseline = history
            .runs
            .iter()
            .find(|run| run.id == *pin)?
            .source
            .clone()?;
        let current = history.runs.last()?.source.clone()?;
        let summary = compare(&history, session, Some(&current), Some(anchor), Some(pin)).summary?;
        Some(Self {
            baseline,
            current,
            summary,
        })
    }

    pub fn matching_summary(
        &self,
        root: &Path,
        before: &BTreeMap<String, String>,
        now: &BTreeMap<String, String>,
    ) -> Option<&Summary> {
        (fingerprint_files(before)? == self.baseline
            && fingerprint_files(now)? == self.current
            && snapshot(root)? == self.current)
            .then_some(&self.summary)
    }
}

enum SelectorError {
    CheckpointExpired,
    CheckpointNotFound,
    CheckpointUnpinned,
    BaselineMismatch,
    BaselineNotFound,
    BaselineExpired,
}

impl SelectorError {
    fn report(self, current: Option<&Run>) -> Report {
        // Keep the existing comparison states for clients that branch on `state`.
        let (state, code) = match self {
            Self::CheckpointExpired => ("expired", "checkpoint_expired"),
            Self::CheckpointNotFound => ("no_baseline", "checkpoint_not_found"),
            Self::CheckpointUnpinned => ("no_baseline", "checkpoint_unpinned"),
            Self::BaselineMismatch => ("no_baseline", "baseline_mismatch"),
            Self::BaselineNotFound => ("no_baseline", "baseline_not_found"),
            Self::BaselineExpired => ("expired", "baseline_expired"),
        };
        Report {
            selector_error: Some(code),
            ..Report::for_run(state, current)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector_error: Option<&'static str>,
    pub verify: String,
    pub current: Option<String>,
    pub baseline: Option<String>,
    pub tests: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_count_drop: Option<u64>,
    pub flaky: bool,
    pub error_labels: Vec<String>,
    pub summary: Option<Summary>,
}

impl Report {
    fn for_run(state: &'static str, run: Option<&Run>) -> Self {
        Self {
            state,
            selector_error: None,
            verify: run.map_or_else(|| "not_run".into(), |item| item.status.clone()),
            current: run.map(|item| item.id.clone()),
            baseline: None,
            tests: run.map_or_else(|| "not_run".into(), |item| item.tests.clone()),
            test_count: run.and_then(|item| item.test_count),
            test_count_drop: None,
            flaky: false,
            error_labels: run.map_or_else(Vec::new, |item| {
                agyrs_verify::delta::safe_error_labels(&item.error_labels)
            }),
            summary: None,
        }
    }
}

fn compare(
    history: &History,
    session: &Session,
    source: Option<&str>,
    checkpoint: Option<u64>,
    baseline: Option<&str>,
) -> Report {
    let Some((current, earlier)) = history.runs.split_last() else {
        if baseline.is_some() {
            return SelectorError::BaselineNotFound.report(None);
        }
        return Report::for_run("no_baseline", None);
    };
    let unavailable = |state| Report::for_run(state, Some(current));
    if current.expired(session.floor) {
        return unavailable("expired");
    }
    if current.tests == "zero" && matches!(current.status.as_str(), "passed" | "failed") {
        return unavailable("0-test");
    }
    if !current.complete() {
        return unavailable(match current.status.as_str() {
            "timeout" => "timeout",
            "truncated" => "truncated",
            "run_failed" => "run_failed",
            "stale" => "stale",
            _ => "incomplete",
        });
    }
    if session.advance_discarded(current.anchor) != session.latest
        || current.source.as_deref() != source
    {
        return unavailable(if source.is_none() {
            "incomplete"
        } else {
            "stale"
        });
    }
    let target_anchor = checkpoint.map(|anchor| session.advance_discarded(anchor));
    let Some(base) = earlier.iter().rev().find(|item| {
        item.command == current.command
            && item.complete()
            && target_anchor.is_none_or(|anchor| anchor == session.advance_discarded(item.anchor))
            && baseline.is_none_or(|id| id == item.id)
    }) else {
        if let Some(id) = baseline {
            let error = if earlier.iter().any(|run| run.id == id) {
                SelectorError::BaselineMismatch
            } else {
                SelectorError::BaselineNotFound
            };
            return error.report(Some(current));
        }
        return unavailable(if earlier.is_empty() && checkpoint.is_none() {
            "first_run"
        } else {
            "no_baseline"
        });
    };
    if base.expired(session.floor) {
        return SelectorError::BaselineExpired.report(Some(current));
    }
    let base_anchor = session.advance_discarded(base.anchor);
    if checkpoint.is_some()
        && baseline.is_none()
        && earlier.iter().any(|run| {
            session.advance_discarded(run.anchor) == base_anchor
                && run.command == base.command
                && run.complete()
                && !run.expired(session.floor)
                && run.source != base.source
        })
    {
        return unavailable("ambiguous_baseline");
    }
    // Skipped cases also carry identities. A passing replacement case can
    // keep the total unchanged even though the failing case never ran.
    let compatible = base.fingerprint_version == current.fingerprint_version
        || base.errors.is_empty()
        || (current.errors.is_empty() && current.skipped_tests.is_empty());
    let unresolved_failures = base.errors.difference(&current.errors).next().is_some();
    let removed_node_failure = base
        .node_failures
        .difference(&current.node_failures)
        .next()
        .is_some();
    let removed_runner_test_failure = base.runner_test_failures.as_ref().is_some_and(|before| {
        before
            .difference(
                current
                    .runner_test_failures
                    .as_ref()
                    .unwrap_or(&current.errors),
            )
            .next()
            .is_some()
    });
    // Older runs could classify a test as a lint diagnostic based on its
    // filename, or omit it after the five-label display limit. An absent
    // runner summary cannot rule this out, even when both counts are unknown.
    let ambiguous_legacy_failure = unresolved_failures
        && ((base.fingerprint_version < 5
            && (base.errors.len() > base.error_labels.len()
                || base
                    .error_labels
                    .iter()
                    .any(|label| !label.starts_with("compiler:"))))
            || (base.runner_test_failures.is_none()
                && base.error_labels.len() == 5
                && base.errors.len() > base.error_labels.len()));
    let removed_test_failure = base
        .errors
        .difference(&current.errors)
        .any(|error| base.is_test_failure(error))
        || removed_node_failure
        || removed_runner_test_failure
        || ambiguous_legacy_failure
        || (!base.errors.is_subset(&current.errors) && base.node_failed && !current.node_failed);
    let current_has_test_failure = current.node_failed
        || !current.node_failures.is_empty()
        || current
            .errors
            .iter()
            .any(|error| is_test_failure_identity(error))
        || current.error_labels.iter().any(|label| {
            label.starts_with("test:")
                || label.starts_with("pester:")
                || label.starts_with("dotnet-test:")
        })
        || current
            .runner_test_failures
            .as_ref()
            .is_some_and(|failures| !failures.is_empty())
        || (current.runner_test_failures.is_none()
            && current.error_labels.len() == 5
            && current.errors.len() > current.error_labels.len());
    let possible_unexecuted_failures = (unresolved_failures
        && base
            .test_count
            .zip(current.test_count)
            .is_some_and(|(before, after)| after < before))
        || (removed_test_failure
            && (current_has_test_failure
                || current.test_count.is_none()
                || current.partial_test_selector.unwrap_or(true)));
    let state = if !compatible {
        "incompatible_fingerprints"
    } else if possible_unexecuted_failures {
        "incomplete"
    } else if let Some(reason) =
        agyrs_verify::delta::skipped_state(&base.errors, &current.errors, &current.skipped_tests)
    {
        reason
    } else if (removed_test_failure && !current.confirmed_baselines.contains(&base.id))
        || current.missing_skip_evidence(base)
        || (base.node_failed && current.tests == "unknown")
    {
        // Dot gives no pass/skip counts, even when another test still fails.
        "incomplete"
    } else {
        "compared"
    };
    Report {
        baseline: Some(base.id.clone()),
        test_count_drop: base
            .test_count
            .zip(current.test_count)
            .and_then(|(before, after)| before.checked_sub(after))
            .filter(|drop| *drop > 0),
        flaky: earlier.iter().any(|run| {
            run.complete()
                && !run.expired(session.floor)
                && run.command == current.command
                && run.source == current.source
                && (run.status != current.status
                    || (run.fingerprint_version == current.fingerprint_version
                        && run.errors != current.errors))
        }),
        summary: (state == "compared").then(|| {
            let existing = base.errors.intersection(&current.errors).count();
            Summary {
                verify: current.status.clone(),
                new: current.errors.len() - existing,
                resolved: base.errors.len() - existing,
                existing,
                tests: current.tests.clone(),
                complete: true,
            }
        }),
        ..Report::for_run(state, Some(current))
    }
}

fn is_test_failure_identity(error: &str) -> bool {
    error
        .split_once(':')
        .and_then(|(_, remainder)| remainder.split_once(':'))
        .is_some_and(|(runner, _)| matches!(runner, "cargo" | "go" | "node" | "nextest" | "test"))
}

fn is_labeled_test_failure(labels: &[String], error: &str) -> bool {
    let identity = error.split(':').next().unwrap_or_default();
    labels.iter().any(|label| {
        (label.starts_with("test:")
            || label.starts_with("pester:")
            || label.starts_with("dotnet-test:"))
            && label
                .rsplit_once('#')
                .is_some_and(|(_, digest)| identity.starts_with(digest.trim()))
    })
}

pub async fn report(
    cwd: &Path,
    session_id: Option<&str>,
    checkpoint: Option<String>,
    baseline: Option<String>,
) -> Result<Report, String> {
    report_selected(cwd, session_id, checkpoint, baseline, None).await
}

pub async fn report_selected(
    cwd: &Path,
    session_id: Option<&str>,
    checkpoint: Option<String>,
    baseline: Option<String>,
    current_id: Option<String>,
) -> Result<Report, String> {
    let scope = Scope::new(cwd, session_id);
    blocking(move || {
        let source = snapshot(&scope.root);
        scope.report_selected(
            checkpoint,
            baseline,
            current_id.as_deref(),
            source.as_deref(),
        )
    })
    .await
}

/// Blocking read for a retained log. Capture once on the canonical root, before taking
/// session locks. A partial inventory supplies `None` and must never trigger a rescan.
/// The caller keeps its diagnostic context even if the history cannot be read.
pub fn report_run_with_snapshot<T>(
    cwd: &Path,
    session_id: &str,
    current_id: &str,
    capture: impl FnOnce(&Path) -> (Option<BTreeMap<String, String>>, T),
) -> (Result<Report, String>, T) {
    let scope = Scope::new(cwd, Some(session_id));
    let (files, context) = capture(&scope.root);
    let source = files.and_then(|files| fingerprint_files(&files));
    let report = scope.report_selected(None, None, Some(current_id), source.as_deref());
    (report, context)
}

impl Scope {
    fn report_selected(
        &self,
        checkpoint: Option<String>,
        baseline: Option<String>,
        current_id: Option<&str>,
        source: Option<&str>,
    ) -> Result<Report, String> {
        self.read_history(|session, mut history| {
            // Narrow the in-memory view before selecting a baseline. A later run can never
            // serve as the baseline for an earlier one, even when it finished first.
            if let Some(id) = current_id {
                let Some(index) = history.runs.iter().position(|run| run.id == id) else {
                    return Report::for_run("current_not_found", None);
                };
                history.runs.truncate(index + 1);
            }
            let selection = history.select_baseline(
                session,
                &self.root,
                checkpoint.as_deref(),
                baseline.as_deref(),
            );
            match selection {
                Ok((anchor, selected)) => compare(&history, session, source, anchor, selected),
                Err(error) => error.report(history.runs.last()),
            }
        })
    }
}

pub async fn verified_summary(cwd: &Path, session_id: &str, checkpoint: &str) -> Option<Summary> {
    report(cwd, Some(session_id), Some(checkpoint.to_owned()), None)
        .await
        .ok()?
        .summary
}
