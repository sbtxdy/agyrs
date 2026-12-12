use super::{Session, now_ms, registry, storage};
use agyrs_core::paths::{DEFAULT_IGNORE_DIRS, canonicalize_best_effort};
use agyrs_core::rev::sha256_hex;
use agyrs_verify::delta::Observation;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FILE_NAME: &str = "verify-delta-v1.json";
const MAX_HISTORY: usize = 16;
const MAX_STATE: u64 = 448 * 1024;
const TTL_MS: u128 = 7 * 24 * 3600 * 1000;

#[derive(Serialize, Deserialize)]
struct Run {
    id: String,
    command: String,
    source: Option<String>,
    anchor: u64,
    time_ms: u128,
    status: String,
    tests: String,
    errors: BTreeSet<String>,
}

impl Run {
    fn complete(&self) -> bool {
        matches!(self.status.as_str(), "passed" | "failed")
            && self.source.is_some()
            && self.tests != "zero"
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
    fn load(session: &Session, owner: &str) -> Result<Self, String> {
        let path = session.dir.join(FILE_NAME);
        let invalid = || "Invalid verify history".to_string();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_STATE => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    owner: owner.into(),
                    runs: Vec::new(),
                    marks: BTreeMap::new(),
                });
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

    fn save(&self, session: &Session) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|err| err.to_string())?;
        if bytes.len() as u64 > MAX_STATE {
            return Err("Verify history exceeds storage budget".into());
        }
        storage::write_atomic_file(&session.dir, FILE_NAME, &bytes).map_err(|err| err.to_string())
    }
}

fn snapshot(root: &Path) -> Option<String> {
    let started = Instant::now();
    let mut remaining = 64 * 1024 * 1024_u64;
    let mut entries = 8192usize;
    let mut dirs = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).ok()? {
            entries = entries.checked_sub(1)?;
            if started.elapsed() > Duration::from_secs(2) {
                return None;
            }
            let entry = entry.ok()?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            #[cfg(windows)]
            if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
                return None;
            }
            if meta.is_dir() {
                if !DEFAULT_IGNORE_DIRS.contains(&entry.file_name().to_str()?) {
                    dirs.push(path);
                }
            } else if meta.is_file() {
                if entry.file_name() == ".git" {
                    continue;
                }
                remaining = remaining.checked_sub(meta.len())?;
                let mut bytes = Vec::new();
                fs::File::open(&path)
                    .ok()?
                    .take(meta.len() + 1)
                    .read_to_end(&mut bytes)
                    .ok()?;
                if bytes.len() as u64 != meta.len() {
                    return None;
                }
                files.push((
                    path.strip_prefix(root).ok()?.to_str()?.to_owned(),
                    sha256_hex(&bytes),
                ));
            } else {
                return None;
            }
        }
    }
    files.sort_unstable();
    Some(sha256_hex(&serde_json::to_vec(&files).ok()?))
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
                    run.complete() && !run.expired(session.floor) && run.anchor == session.latest
                }))
            })
            .ok()?;
        if !has_baseline {
            return None;
        }
        Some(Self {
            owner: scope.owner,
            label: label.into(),
            source: snapshot(cwd)?,
        })
    }

    pub(super) fn pin(self, session: &Session, root: &Path) -> Result<(), String> {
        let mut history = History::load(session, &self.owner)?;
        let anchor = session.labels.get(&(root.to_owned(), self.label.clone()));
        if let Some(run) = history.runs.last()
            && run.complete()
            && anchor == Some(&run.anchor)
            && run.source.as_ref() == Some(&self.source)
        {
            history
                .marks
                .insert(sha256_hex(self.label.as_bytes()), run.id.clone());
            history.save(session)?;
        }
        Ok(())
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
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| err.to_string())?
}

pub struct Recording {
    scope: Scope,
    id: String,
}

impl Recording {
    pub async fn begin(
        cwd: &Path,
        session_id: Option<&str>,
        command: &str,
        shell: &str,
        run_dir: &Path,
    ) -> Result<Self, String> {
        let scope = Scope::new(cwd, session_id);
        let run_dir = canonicalize_best_effort(run_dir);
        let covered = run_dir.strip_prefix(&scope.root).is_ok_and(|relative| {
            relative.iter().all(|part| {
                part.to_str()
                    .is_some_and(|name| !DEFAULT_IGNORE_DIRS.contains(&name))
            })
        });
        let command = sha256_hex(format!("{shell}\0{}\0{command}", run_dir.display()).as_bytes());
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
                    source,
                    anchor: session.latest,
                    time_ms,
                    status: "incomplete".into(),
                    tests: "unknown".into(),
                    errors: BTreeSet::new(),
                });
                history.save(session)?;
                Ok(id)
            })?;
            Ok(Self { scope, id })
        })
        .await
    }

    pub async fn finish(self, observation: Observation) -> Result<String, String> {
        blocking(move || {
            let source = if matches!(observation.status, "passed" | "failed") {
                snapshot(&self.scope.root)
            } else {
                None
            };
            self.scope.with_history(|session, mut history| {
                let run = history
                    .runs
                    .iter_mut()
                    .find(|run| run.id == self.id)
                    .ok_or("Expired verify run")?;
                run.tests = observation.tests.into();
                run.status = observation.status.into();
                if run.anchor != session.latest || source != run.source || source.is_none() {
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
                run.errors = observation.fingerprints;
                let receipt = format!("{} {}", run.id, run.status);
                history.save(session)?;
                Ok(receipt)
            })
        })
        .await
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Summary {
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
        let summary = compare(
            &history,
            session.floor,
            session.latest,
            Some(&current),
            Some(anchor),
            Some(pin),
        )
        .summary?;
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
        let fingerprint = |files: &BTreeMap<String, String>| {
            let mut entries: Vec<_> = files
                .iter()
                .map(|(path, digest)| (path.replace('/', std::path::MAIN_SEPARATOR_STR), digest))
                .collect();
            entries.sort_unstable();
            Some(sha256_hex(&serde_json::to_vec(&entries).ok()?))
        };
        (fingerprint(before)? == self.baseline
            && fingerprint(now)? == self.current
            && snapshot(root)? == self.current)
            .then_some(&self.summary)
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub state: &'static str,
    pub verify: String,
    pub current: Option<String>,
    pub baseline: Option<String>,
    pub tests: String,
    pub summary: Option<Summary>,
}

impl Report {
    fn unavailable(state: &'static str, run: Option<&Run>) -> Self {
        Self {
            state,
            verify: run.map_or_else(|| "not_run".into(), |item| item.status.clone()),
            current: run.map(|item| item.id.clone()),
            baseline: None,
            tests: run.map_or_else(|| "not_run".into(), |item| item.tests.clone()),
            summary: None,
        }
    }
}

fn compare(
    history: &History,
    floor: u64,
    latest: u64,
    source: Option<&str>,
    checkpoint: Option<u64>,
    baseline: Option<&str>,
) -> Report {
    let Some((current, earlier)) = history.runs.split_last() else {
        return Report::unavailable("no_baseline", None);
    };
    let unavailable = |state| Report::unavailable(state, Some(current));
    if current.expired(floor) {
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
    if current.anchor != latest || current.source.as_deref() != source {
        return unavailable(if source.is_none() {
            "incomplete"
        } else {
            "stale"
        });
    }
    let Some(base) = earlier.iter().rev().find(|item| {
        item.command == current.command
            && item.complete()
            && checkpoint.is_none_or(|anchor| anchor == item.anchor)
            && baseline.is_none_or(|id| id == item.id)
    }) else {
        return unavailable(
            if earlier.is_empty() && baseline.is_none() && checkpoint.is_none() {
                "first_run"
            } else {
                "no_baseline"
            },
        );
    };
    if base.expired(floor) {
        return unavailable("expired");
    }
    if checkpoint.is_some()
        && baseline.is_none()
        && earlier.iter().any(|run| {
            run.anchor == base.anchor
                && run.command == base.command
                && run.complete()
                && !run.expired(floor)
                && run.source != base.source
        })
    {
        return unavailable("ambiguous_baseline");
    }
    let existing = base.errors.intersection(&current.errors).count();
    Report {
        state: "compared",
        verify: current.status.clone(),
        current: Some(current.id.clone()),
        baseline: Some(base.id.clone()),
        tests: current.tests.clone(),
        summary: Some(Summary {
            new: current.errors.len() - existing,
            resolved: base.errors.len() - existing,
            existing,
            tests: current.tests.clone(),
            complete: true,
        }),
    }
}

pub async fn report(
    cwd: &Path,
    session_id: Option<&str>,
    checkpoint: Option<String>,
    baseline: Option<String>,
) -> Result<Report, String> {
    let scope = Scope::new(cwd, session_id);
    blocking(move || {
        let source = snapshot(&scope.root);
        scope.with_history(|session, history| {
            let mut selected = baseline.as_deref();
            let target = match checkpoint {
                Some(target) => match session.resolve(&scope.root, &target) {
                    Ok(id) => {
                        if session
                            .labels
                            .contains_key(&(scope.root.clone(), target.clone()))
                        {
                            let Some(pin) = history.marks.get(&sha256_hex(target.as_bytes()))
                            else {
                                return Ok(Report::unavailable("no_baseline", history.runs.last()));
                            };
                            if selected.is_some_and(|value| value != pin) {
                                return Ok(Report::unavailable("no_baseline", history.runs.last()));
                            }
                            selected = Some(pin);
                        }
                        Some(id)
                    }
                    Err(err) => {
                        return Ok(Report::unavailable(
                            if err.contains("expired") {
                                "expired"
                            } else {
                                "no_baseline"
                            },
                            None,
                        ));
                    }
                },
                None => None,
            };
            Ok(compare(
                &history,
                session.floor,
                session.latest,
                source.as_deref(),
                target,
                selected,
            ))
        })
    })
    .await
}

pub async fn verified_summary(cwd: &Path, session_id: &str, checkpoint: &str) -> Option<Summary> {
    report(cwd, Some(session_id), Some(checkpoint.to_owned()), None)
        .await
        .ok()?
        .summary
}
