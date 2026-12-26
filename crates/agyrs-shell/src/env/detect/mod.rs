//! Lazy, cached discovery for Git Bash (MSYS2), PowerShell 7 and Python on Windows.

mod bash;
mod native;
mod retry;

pub use bash::{detect_bash, direct_git_bash, is_git_bin_bash_wrapper, is_wsl_bash_path};
pub use native::{
    detect_pwsh, detect_python, has_windowsapps_on_path, inspect_windowsapps_python_alias,
    is_windowsapps_dir,
};
pub(crate) use retry::retry_unchecked_candidates;
#[cfg(test)]
use retry::retry_unchecked_candidates_with;
use retry::{ProbeResult, parent_dir_key, stat_local_sync};

use super::path_stat::{StatError, is_network_path, shared_stat_info};
use super::registry_path::{append_missing_registry_paths, cached_registry_paths};
use crate::shared::error_code::ErrorCode;
use crate::shared::settings::DEFAULT_PATHEXT;
use crate::win32::RegistryPathSnapshot;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const GIT_FOR_WINDOWS_URL: &str = "https://git-scm.com/download/win";
pub const MSYS_SUBDIRS: [&str; 6] = {
    let [first, second] = if cfg!(target_arch = "aarch64") {
        ["clangarm64", "ucrt64"]
    } else {
        ["ucrt64", "clangarm64"]
    };
    ["usr", first, second, "clang64", "mingw64", "mingw32"]
};

const DISCOVERY_TTL: Duration = Duration::from_secs(30);
const NETWORK_PROBE_CAP: Duration = Duration::from_millis(250);
const LOCAL_PROBE_CAP: Duration = Duration::from_millis(250);
const DISCOVERY_KEYS: [&str; 9] = [
    "PATH",
    "PATHEXT",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "LOCALAPPDATA",
    "SCOOP",
    "SCOOP_GLOBAL",
    "USERPROFILE",
    "SystemDrive",
];

struct RuntimeCache<T>(Mutex<Option<(String, T, Instant)>>);

impl<T: Clone> RuntimeCache<T> {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn clear(&self) {
        *self.0.lock() = None;
    }

    fn get(&self, key: &str) -> Option<(T, bool)> {
        let guard = self.0.lock();
        let (k, val, until) = guard.as_ref()?;
        (k == key).then(|| (val.clone(), Instant::now() < *until))
    }

    fn set(&self, key: String, value: T) {
        *self.0.lock() = Some((key, value, Instant::now() + DISCOVERY_TTL));
    }

    fn clear_if(&self, pred: impl FnOnce(&str, &T) -> bool) {
        let mut guard = self.0.lock();
        if guard.as_ref().is_some_and(|(k, v, _)| pred(k, v)) {
            *guard = None;
        }
    }
}

/// Runtime identifier used for cache invalidation and error classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeKind {
    Bash,
    Pwsh,
    Python,
}

/// One candidate probed during Bash discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashCandidate {
    pub label: String,
    pub resolved: Option<PathBuf>,
    pub incomplete: bool,
}

/// Successful Bash detection result including companion MSYS2 tool directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashDetection {
    pub path: PathBuf,
    pub companion_dirs: Vec<PathBuf>,
    pub candidates: Vec<BashCandidate>,
    pub incomplete: bool,
    pub source: Option<String>,
    pub git_path: Option<PathBuf>,
    pub is_git_install: bool,
    pub env_value: Option<String>,
    pub env_valid: bool,
    pub env_directory: bool,
}

/// Classification of a `Microsoft\WindowsApps\python*.exe` execution alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonAliasStatus {
    /// Verified real Python runtime resolved from a packaged Microsoft Store Python or `pymanager.exe`.
    Installed(PathBuf),
    /// Microsoft Store placeholder redirector (`AppInstallerPythonRedirector.exe`).
    Placeholder,
    /// Could not verify an installed runtime behind this alias.
    Unknown,
}

/// Errors returned by [`detect_bash`], [`detect_pwsh`] and [`detect_python`].
#[derive(Debug, Clone, Error)]
pub enum DetectError {
    #[error("{kind:?} runtime was not found")]
    NotFound {
        kind: RuntimeKind,
        candidates: Vec<BashCandidate>,
        env_value: Option<String>,
        env_directory: bool,
        git_path: Option<PathBuf>,
    },
    #[error("{kind:?} runtime detection timed out")]
    Timeout {
        kind: RuntimeKind,
        candidates: Vec<BashCandidate>,
    },
    #[error("runtime detection cancelled")]
    Cancelled,
}

impl DetectError {
    const fn timeout(kind: RuntimeKind) -> Self {
        Self::Timeout {
            kind,
            candidates: Vec::new(),
        }
    }

    const fn not_found(kind: RuntimeKind) -> Self {
        Self::NotFound {
            kind,
            candidates: Vec::new(),
            env_value: None,
            env_directory: false,
            git_path: None,
        }
    }

    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::NotFound { kind, .. } => match kind {
                RuntimeKind::Bash => ErrorCode::BashNotFound,
                RuntimeKind::Pwsh => ErrorCode::PwshNotFound,
                RuntimeKind::Python => ErrorCode::PythonNotFound,
            },
            Self::Timeout { kind, .. } => match kind {
                RuntimeKind::Bash => ErrorCode::BashDetectionTimeout,
                RuntimeKind::Pwsh => ErrorCode::PwshDetectionTimeout,
                RuntimeKind::Python => ErrorCode::PythonDetectionTimeout,
            },
            Self::Cancelled => ErrorCode::Cancelled,
        }
    }

    pub fn hint(&self) -> String {
        match self {
            Self::NotFound {
                kind: RuntimeKind::Bash,
                env_value,
                env_directory,
                ..
            } => {
                let mut lines = vec![
                    "git-bash (MSYS2 bash) was not found on this machine, so bash commands cannot run."
                        .to_string(),
                    format!("1. Install Git for Windows: {GIT_FOR_WINDOWS_URL}"),
                    r"2. Or set AGYRS_BASH to your bash.exe, e.g. AGYRS_BASH=C:\Program Files\Git\usr\bin\bash.exe"
                        .to_string(),
                ];
                if let Some(val) = env_value
                    && !val.trim().is_empty()
                {
                    let detail = if *env_directory {
                        ", which is a directory, not bash.exe. Append \\usr\\bin\\bash.exe."
                    } else {
                        " but that file does not exist."
                    };
                    lines.push(format!("Note: the Bash override is set to \"{val}\"{detail}"));
                }
                lines.join("\n")
            }
            Self::NotFound {
                kind: RuntimeKind::Pwsh,
                ..
            } => "Install PowerShell 7 and put pwsh.exe on PATH.".to_string(),
            Self::NotFound {
                kind: RuntimeKind::Python,
                ..
            } => "Install Python and put its installation directory on PATH (excluding Microsoft Store WindowsApps placeholders)."
                .to_string(),
            Self::Timeout {
                kind: RuntimeKind::Bash,
                ..
            } => "Bash detection timed out. Check that the Git installation and PATH directories are accessible, then retry."
                .to_string(),
            Self::Timeout { kind, .. } => {
                let label = match kind {
                    RuntimeKind::Pwsh => "PowerShell 7",
                    RuntimeKind::Python => "Python",
                    RuntimeKind::Bash => unreachable!(),
                };
                format!("{label} detection timed out. Check PATH directories (including network shares), then retry.")
            }
            Self::Cancelled => "Runtime detection was cancelled.".to_string(),
        }
    }
}

/// Clean surrounding whitespace and a matching pair of wrapping double quotes from a configured path.
pub(crate) fn clean_configured_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    unquoted.trim().to_string()
}

fn has_file_extension(name: &str) -> bool {
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

fn resolve_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Generate deduplicated candidate executable paths from `PATH` and `PATHEXT` in priority order.
fn expand_path_candidates(
    name: &str,
    path_env: &str,
    pathext: &str,
    native_only: bool,
) -> Vec<PathBuf> {
    if name.trim().is_empty() {
        return Vec::new();
    }
    let exts: Vec<String> = if has_file_extension(name) {
        vec![String::new()]
    } else {
        let raw = if pathext.trim().is_empty() {
            DEFAULT_PATHEXT
        } else {
            pathext
        };
        let parsed: Vec<String> = raw
            .split(';')
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .map(|e| {
                if e.starts_with('.') {
                    e
                } else {
                    format!(".{e}")
                }
            })
            .collect();
        let mut ordered = Vec::new();
        let mut push_unique = |ext: &str| {
            if !ordered.iter().any(|e: &String| e == ext) {
                ordered.push(ext.to_string());
            }
        };
        if native_only {
            for ext in parsed.iter().filter(|e| *e == ".exe" || *e == ".com") {
                push_unique(ext);
            }
            if ordered.is_empty() {
                ordered.push(".exe".to_string());
            }
        } else {
            if parsed.iter().any(|e| e == ".exe") {
                push_unique(".exe");
            }
            for ext in &parsed {
                push_unique(ext);
            }
            ordered.push(String::new());
        }
        ordered
    };

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw_dir in path_env.split(';') {
        let cleaned = clean_configured_path(raw_dir);
        if cleaned.is_empty() {
            continue;
        }
        let dir = resolve_absolute(Path::new(&cleaned));
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if seen.insert(candidate.to_string_lossy().to_ascii_lowercase()) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Generic `PATH` resolver returning existing matching files in `PATH` + `PATHEXT` order.
pub fn find_in_path(name: &str, path_env: &str, pathext: &str) -> Vec<PathBuf> {
    expand_path_candidates(name, path_env, pathext, false)
        .into_iter()
        .filter(|p| p.is_file())
        .collect()
}

/// Immediately clear the discovery cache for `kind` (for example after `ENOENT` on spawn).
#[cfg(test)]
fn invalidate_runtime_path(kind: RuntimeKind) {
    match kind {
        RuntimeKind::Bash => bash::invalidate_cache(),
        RuntimeKind::Pwsh => native::invalidate_pwsh_cache(),
        RuntimeKind::Python => native::invalidate_python_cache(),
    }
}

/// Invalidate any cached runtime whose resolved path matches `path` (case-insensitively on Windows).
pub fn invalidate_runtime_by_path(path: &Path) {
    let target = path.to_string_lossy().to_ascii_lowercase();
    bash::invalidate_cache_by_path(&target);
    native::invalidate_cache_by_path(&target);
}

struct EnvSnapshot {
    cwd: PathBuf,
    vars: HashMap<String, String>,
}

impl EnvSnapshot {
    fn from_process() -> Self {
        let mut snapshot = Self::from_pairs(
            std::env::current_dir().unwrap_or_default(),
            std::env::vars(),
        );
        let reg_snapshot = cached_registry_paths(false);
        snapshot.append_registry_paths(&reg_snapshot);
        snapshot
    }

    fn append_registry_paths(&mut self, reg_snapshot: &RegistryPathSnapshot) {
        let entry = self.vars.entry("PATH".to_string()).or_default();
        append_missing_registry_paths(entry, reg_snapshot);
        if entry.is_empty() {
            self.vars.remove("PATH");
        }
    }

    fn from_pairs<I: IntoIterator<Item = (String, String)>>(cwd: PathBuf, iter: I) -> Self {
        let mut vars: HashMap<String, String> = HashMap::new();
        for (k, v) in iter {
            let upper = k.to_ascii_uppercase();
            if upper == "PATH" {
                if !v.is_empty() {
                    let entry = vars.entry(upper).or_default();
                    if !entry.is_empty() {
                        entry.push(';');
                    }
                    entry.push_str(&v);
                } else {
                    vars.entry(upper).or_default();
                }
            } else {
                vars.insert(upper, v);
            }
        }
        Self { cwd, vars }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(&key.to_ascii_uppercase()).map(String::as_str)
    }

    fn path_and_ext(&self) -> (&str, &str) {
        (
            self.get("PATH").unwrap_or(""),
            self.get("PATHEXT").unwrap_or(DEFAULT_PATHEXT),
        )
    }

    fn bash_cache_key(&self) -> String {
        let mut parts = Vec::with_capacity(DISCOVERY_KEYS.len() + 2);
        parts.push(self.cwd.to_string_lossy().into_owned());
        let (source, path) = self.bash_override().unwrap_or(("", ""));
        parts.push(format!("{source}={path}"));
        for key in DISCOVERY_KEYS {
            parts.push(self.get(key).unwrap_or("").to_string());
        }
        parts.join("\x1f")
    }

    fn native_cache_key(&self) -> String {
        format!(
            "{}\x1f{}\x1f{}",
            self.cwd.to_string_lossy(),
            self.get("PATH").unwrap_or(""),
            self.get("PATHEXT").unwrap_or("")
        )
    }
}

async fn probe_path(
    path: &Path,
    budget: Duration,
    cancel: &CancellationToken,
) -> Result<ProbeResult, DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    if budget.is_zero() {
        return Ok(ProbeResult::Unchecked);
    }
    match shared_stat_info(path.to_path_buf(), budget, cancel.clone()).await {
        Ok(Some(info)) => Ok(ProbeResult::Present(info)),
        Ok(None) | Err(StatError::Io { .. }) => Ok(ProbeResult::Absent),
        Err(StatError::Timeout) => Ok(ProbeResult::Unchecked),
        Err(StatError::Cancelled) => Err(DetectError::Cancelled),
    }
}

fn matches_stop_min(pr: ProbeResult, stop_min_file_len: Option<u64>) -> bool {
    stop_min_file_len
        .is_some_and(|min| matches!(pr, ProbeResult::Present(i) if i.is_file && i.len >= min))
}

fn probe_budget(rem: Duration, cap: Duration) -> Duration {
    rem.min(cap).min((rem / 4).max(Duration::from_millis(1)))
}

async fn probe_local_chunk(
    chunk: Vec<PathBuf>,
    stop_min_file_len: Option<u64>,
    budget: Duration,
    cancel: &CancellationToken,
    stat_fn: impl Fn(&Path) -> ProbeResult + Send + 'static,
) -> Result<Vec<ProbeResult>, DetectError> {
    let count = chunk.len();
    let mut task = tokio::task::spawn_blocking(move || {
        let mut rows = Vec::with_capacity(count);
        for p in &chunk {
            let pr = stat_fn(p);
            rows.push(pr);
            if matches_stop_min(pr, stop_min_file_len) {
                break;
            }
        }
        rows
    });
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DetectError::Cancelled),
        res = &mut task => Ok(res.expect("local path probe task panicked")),
        () = tokio::time::sleep(budget) => Ok(vec![ProbeResult::Unchecked; count]),
    }
}

/// Probe a batch of paths within `budget`. Local-only batches run sequentially in one bounded
/// `spawn_blocking` call; batches with network/UNC paths fan out through `shared_stat_info`.
async fn probe_paths_concurrent(
    paths: &[PathBuf],
    budget: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<ProbeResult>, DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if budget.is_zero() {
        return Ok(vec![ProbeResult::Unchecked; paths.len()]);
    }
    if paths.iter().all(|p| !is_network_path(&p.to_string_lossy())) {
        return probe_local_chunk(paths.to_vec(), None, budget, cancel, stat_local_sync).await;
    }
    let handles: Vec<_> = paths
        .iter()
        .map(|path| {
            let (p, tok) = (path.clone(), cancel.clone());
            tokio::spawn(async move { probe_path(&p, budget, &tok).await })
        })
        .collect();
    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        out.push(handle.await.expect("path probe task panicked")?);
    }
    Ok(out)
}

/// Probe ordered candidate paths with per-directory bounded isolation and `skipped_dirs` tracking:
/// non-UNC entries group by parent directory; UNC entries fan out concurrently via `shared_stat_info`.
async fn probe_candidates_ordered(
    paths: &[PathBuf],
    deadline: Instant,
    cancel: &CancellationToken,
    skipped_dirs: &mut HashSet<String>,
    stop_min: Option<u64>,
) -> Result<Vec<ProbeResult>, DetectError> {
    probe_ordered_with(
        paths,
        deadline,
        cancel,
        skipped_dirs,
        stop_min,
        stat_local_sync,
    )
    .await
}

async fn probe_ordered_with(
    paths: &[PathBuf],
    deadline: Instant,
    cancel: &CancellationToken,
    skipped_dirs: &mut HashSet<String>,
    stop_min: Option<u64>,
    stat_local: impl Fn(&Path) -> ProbeResult + Clone + Send + 'static,
) -> Result<Vec<ProbeResult>, DetectError> {
    let mut out = Vec::with_capacity(paths.len());
    let mut idx = 0;

    while idx < paths.len() {
        if cancel.is_cancelled() {
            return Err(DetectError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            out.resize(paths.len(), ProbeResult::Unchecked);
            break;
        }

        let start = idx;
        let rows = if !is_network_path(&paths[idx].to_string_lossy()) {
            let dir_key = parent_dir_key(&paths[idx]);
            idx += 1;
            if !dir_key.is_empty() {
                while idx < paths.len() && parent_dir_key(&paths[idx]) == dir_key {
                    idx += 1;
                }
            }
            if skipped_dirs.contains(&dir_key) {
                vec![ProbeResult::Unchecked; idx - start]
            } else {
                let chunk = paths[start..idx].to_vec();
                let budget = probe_budget(remaining, LOCAL_PROBE_CAP);
                let probed =
                    probe_local_chunk(chunk, stop_min, budget, cancel, stat_local.clone()).await?;
                if !dir_key.is_empty()
                    && probed.iter().any(|pr| matches!(pr, ProbeResult::Unchecked))
                {
                    skipped_dirs.insert(dir_key);
                }
                probed
            }
        } else {
            while idx < paths.len()
                && idx - start < 4
                && is_network_path(&paths[idx].to_string_lossy())
            {
                idx += 1;
            }
            let mut batch = vec![ProbeResult::Unchecked; idx - start];
            let mut active_pos = Vec::new();
            let mut active_paths = Vec::new();
            for (i, p) in paths[start..idx].iter().enumerate() {
                if !skipped_dirs.contains(&parent_dir_key(p)) {
                    active_pos.push(i);
                    active_paths.push(p.clone());
                }
            }
            if !active_paths.is_empty() {
                let budget = probe_budget(remaining, NETWORK_PROBE_CAP);
                let probed = probe_paths_concurrent(&active_paths, budget, cancel).await?;
                for ((pos, path), pr) in active_pos.into_iter().zip(active_paths).zip(probed) {
                    if matches!(pr, ProbeResult::Unchecked) {
                        skipped_dirs.insert(parent_dir_key(&path));
                    }
                    batch[pos] = pr;
                }
            }
            batch
        };
        for pr in rows {
            out.push(pr);
            if matches_stop_min(pr, stop_min) {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

struct PathLookupResult {
    paths: Vec<PathBuf>,
    unchecked: Vec<PathBuf>,
    incomplete: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathLookupFilter {
    Bash,
    PythonNonWindowsApps,
    Native,
}

/// Probe `PATH` candidates asynchronously, isolating network/UNC shares via `shared_stat_info`.
async fn lookup_path_async(
    name: &str,
    snapshot: &EnvSnapshot,
    first_only: bool,
    filter_mode: PathLookupFilter,
    deadline: Instant,
    cancel: &CancellationToken,
    skipped_dirs: &mut HashSet<String>,
) -> Result<PathLookupResult, DetectError> {
    let (path_env, pathext) = snapshot.path_and_ext();
    let mut candidates = expand_path_candidates(name, path_env, pathext, true);
    match filter_mode {
        PathLookupFilter::Bash => candidates.retain(|p| !is_wsl_bash_path(p)),
        PathLookupFilter::PythonNonWindowsApps => candidates.retain(|p| !is_windowsapps_dir(p)),
        PathLookupFilter::Native => {}
    }

    let min_len = u64::from(filter_mode == PathLookupFilter::PythonNonWindowsApps);
    let stop = first_only.then_some(min_len);
    let results =
        probe_candidates_ordered(&candidates, deadline, cancel, skipped_dirs, stop).await?;
    let mut paths = Vec::new();
    let mut unchecked = Vec::new();
    let mut incomplete = false;
    for (candidate, pr) in candidates.into_iter().zip(results) {
        match pr {
            ProbeResult::Unchecked => {
                incomplete = true;
                unchecked.push(candidate);
            }
            ProbeResult::Present(info) if info.is_file && info.len >= min_len => {
                paths.push(candidate)
            }
            _ => {}
        }
    }
    Ok(PathLookupResult {
        paths,
        unchecked,
        incomplete,
    })
}

#[cfg(test)]
use bash::detect_bash_with_snapshot;
#[cfg(test)]
use native::detect_native_with_snapshot;

#[cfg(test)]
#[path = "detect_tests.rs"]
mod tests;
