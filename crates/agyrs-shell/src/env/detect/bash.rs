//! Git Bash / MSYS2 runtime discovery, companion directory probing and caching.

use super::{
    BashCandidate, BashDetection, DetectError, EnvSnapshot, MSYS_SUBDIRS, NETWORK_PROBE_CAP,
    PathLookupFilter, ProbeResult, RuntimeCache, RuntimeKind, clean_configured_path,
    lookup_path_async, parent_dir_key, probe_candidates_ordered, probe_path,
    probe_paths_concurrent, resolve_absolute, retry_unchecked_candidates,
};
use crate::env::path_stat::is_network_path;
use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MSYS_TOOLS_BUDGET: Duration = Duration::from_millis(500);

static WSL_BASH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\\/](?:windows[\\/](?:system32|sysnative|syswow64)|microsoft[\\/]windowsapps(?:[\\/][^\\/]+)?)[\\/]bash\.exe$",
    )
    .expect("valid static WSL bash regex")
});

static GIT_BIN_BASH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\\/]git[\\/]bin[\\/]bash\.exe$").expect("valid static git bin regex")
});

static BASH_CACHE: RuntimeCache<BashDetection> = RuntimeCache::new();

#[cfg(test)]
pub(super) fn invalidate_cache() {
    BASH_CACHE.clear();
}

pub(super) fn invalidate_cache_by_path(target_lower: &str) {
    BASH_CACHE.clear_if(|_, det| det.path.to_string_lossy().to_ascii_lowercase() == target_lower);
}

/// Returns `true` when `path` points at a Windows WSL `bash.exe` shim rather than MSYS2 git-bash.
pub fn is_wsl_bash_path(path: &Path) -> bool {
    WSL_BASH_RE.is_match(&path.to_string_lossy())
}

/// Returns `true` when `path` points at Git for Windows' `Git\bin\bash.exe` wrapper.
pub fn is_git_bin_bash_wrapper(path: &Path) -> bool {
    GIT_BIN_BASH_RE.is_match(&path.to_string_lossy())
}

/// Upgrade `Git\bin\bash.exe` to its sibling `Git\usr\bin\bash.exe` when both belong to the same Git install.
pub fn direct_git_bash(path: &Path) -> PathBuf {
    if !is_git_bin_bash_wrapper(path) || !path.is_file() {
        return path.to_path_buf();
    }
    let Some(root) = path.parent().and_then(Path::parent) else {
        return path.to_path_buf();
    };
    let direct = root.join("usr").join("bin").join("bash.exe");
    if root.join("git-bash.exe").is_file() && direct.is_file() {
        direct
    } else {
        path.to_path_buf()
    }
}

fn scoop_root_from_shim(path: &Path) -> Option<PathBuf> {
    let parent = path.parent().filter(|p| dir_name_eq(p, "shims"))?;
    parent.parent().map(Path::to_path_buf)
}

fn collect_scoop_roots(snapshot: &EnvSnapshot) -> Vec<PathBuf> {
    let mut scoop_roots: Vec<PathBuf> = ["SCOOP_GLOBAL", "SCOOP"]
        .into_iter()
        .filter_map(|k| snapshot.get(k).filter(|v| !v.is_empty()).map(PathBuf::from))
        .collect();
    if let Some(profile) = snapshot.get("USERPROFILE").filter(|v| !v.is_empty()) {
        scoop_roots.push(PathBuf::from(profile).join("scoop"));
    }
    scoop_roots
}

fn git_install_root(git_path: &Path) -> Option<PathBuf> {
    if let Some(scoop_root) = scoop_root_from_shim(git_path) {
        return Some(scoop_root.join("apps").join("git").join("current"));
    }
    let two_up = git_path.parent()?.parent()?;
    let folder = two_up
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(name) = folder
        && MSYS_SUBDIRS.contains(&name.as_str())
    {
        return two_up.parent().map(Path::to_path_buf);
    }
    Some(two_up.to_path_buf())
}

fn dir_name_eq(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(expected))
}

fn msys_root_from_bash(bash_path: &Path) -> Option<PathBuf> {
    let bin = bash_path.parent().filter(|p| dir_name_eq(p, "bin"))?;
    let usr = bin.parent().filter(|p| dir_name_eq(p, "usr"))?;
    usr.parent().map(Path::to_path_buf)
}

async fn probe_companion_dirs(
    bash_path: &Path,
    budget: Duration,
    cancel: &CancellationToken,
) -> Result<(Vec<PathBuf>, bool, bool), DetectError> {
    let Some(root) = msys_root_from_bash(bash_path) else {
        // Non-MSYS2 layouts (e.g. flat `bin/bash.exe` or Cygwin layouts):
        // include the executable's own directory (and sibling `usr/bin` when under `bin`).
        let Some(parent) = bash_path.parent() else {
            return Ok((Vec::new(), false, false));
        };
        let mut candidates = vec![parent.to_path_buf()];
        if dir_name_eq(parent, "bin")
            && let Some(grandparent) = parent.parent()
        {
            candidates.push(grandparent.join("usr").join("bin"));
        }
        let outcomes = probe_paths_concurrent(&candidates, budget, cancel).await?;
        let mut dirs = Vec::new();
        let mut incomplete = false;
        for (dir, res) in candidates.into_iter().zip(outcomes) {
            match res {
                ProbeResult::Present(info) if info.is_dir => dirs.push(dir),
                ProbeResult::Unchecked => incomplete = true,
                _ => {}
            }
        }
        return Ok((dirs, false, incomplete));
    };

    let deadline = Instant::now() + budget;
    let mut probe_list = Vec::with_capacity(MSYS_SUBDIRS.len());
    probe_list.push(root.join("git-bash.exe"));
    for sub in &MSYS_SUBDIRS[1..] {
        probe_list.push(root.join(sub).join("bin"));
    }
    let results = probe_paths_concurrent(&probe_list, budget, cancel).await?;
    let mut companion_incomplete = results.iter().any(|r| matches!(r, ProbeResult::Unchecked));
    let is_git_install =
        matches!(results.first(), Some(ProbeResult::Present(info)) if info.is_file);
    let mut sub_dirs: Vec<PathBuf> = probe_list
        .into_iter()
        .skip(1)
        .zip(results.into_iter().skip(1))
        .filter_map(|(dir, res)| {
            matches!(res, ProbeResult::Present(info) if info.is_dir).then_some(dir)
        })
        .collect();

    // Git for Windows v2.56+ ships `ucrt64\bin` alongside a compatibility-only `mingw64\bin` shim;
    // prioritize whichever subsystem owns `git.exe` so PATH and MSYSTEM select the active toolchain.
    if is_git_install && sub_dirs.len() > 1 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let git_exes: Vec<PathBuf> = sub_dirs.iter().map(|d| d.join("git.exe")).collect();
        let git_results = probe_paths_concurrent(&git_exes, remaining, cancel).await?;
        let mut with_git = Vec::with_capacity(sub_dirs.len());
        let mut without_git = Vec::with_capacity(sub_dirs.len());
        for (dir, res) in sub_dirs.into_iter().zip(git_results) {
            match res {
                ProbeResult::Present(info) if info.is_file => with_git.push(dir),
                ProbeResult::Unchecked => {
                    companion_incomplete = true;
                    without_git.push(dir);
                }
                _ => without_git.push(dir),
            }
        }
        with_git.extend(without_git);
        sub_dirs = with_git;
    }

    let mut dirs = Vec::with_capacity(sub_dirs.len() + 1);
    dirs.push(root.join("usr").join("bin"));
    dirs.extend(sub_dirs);
    Ok((dirs, is_git_install, companion_incomplete))
}

fn install_bash_candidates(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        out.push(root.join("usr").join("bin").join("bash.exe"));
        out.push(root.join("bin").join("bash.exe"));
    }
    out
}

/// Detect Git Bash (MSYS2) lazily with 30-second environment-keyed caching and concurrent companion-dir probing.
pub async fn detect_bash(
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<BashDetection, DetectError> {
    let snapshot = EnvSnapshot::from_process();
    detect_bash_with_snapshot(&snapshot, force_refresh, timeout, cancel, true).await
}

impl EnvSnapshot {
    pub(super) fn bash_override(&self) -> Option<(&'static str, &str)> {
        crate::shared::settings::BASH_SETTINGS
            .into_iter()
            .find_map(|name| {
                self.get(name)
                    .filter(|v| !v.trim().is_empty())
                    .map(|value| (name, value))
            })
    }
}

struct BashScanState<'a> {
    force_refresh: bool,
    deadline: Instant,
    cancel: &'a CancellationToken,
    candidates: Vec<BashCandidate>,
    seen: HashSet<String>,
    skipped_dirs: HashSet<String>,
    hit: Option<(String, PathBuf)>,
    env_directory: bool,
    incomplete: bool,
    unchecked_bash: Vec<(usize, PathBuf)>,
    unchecked_git: Vec<PathBuf>,
}

impl<'a> BashScanState<'a> {
    fn new(force_refresh: bool, deadline: Instant, cancel: &'a CancellationToken) -> Self {
        Self {
            force_refresh,
            deadline,
            cancel,
            candidates: Vec::new(),
            seen: HashSet::new(),
            skipped_dirs: HashSet::new(),
            hit: None,
            env_directory: false,
            incomplete: false,
            unchecked_bash: Vec::new(),
            unchecked_git: Vec::new(),
        }
    }

    fn is_done(&self) -> bool {
        self.hit.is_some() && !self.force_refresh
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn record(&mut self, label: String, resolved: Option<PathBuf>, unchecked: bool) -> bool {
        self.incomplete |= unchecked;
        if self.hit.is_none()
            && let Some(ref found) = resolved
        {
            self.hit = Some((label.clone(), found.clone()));
        }
        self.candidates.push(BashCandidate {
            label,
            resolved,
            incomplete: unchecked,
        });
        self.is_done()
    }

    fn backfill_retry_hit(&mut self, from_unchecked_idx: usize, hit_path: &Path) -> Option<usize> {
        let hit_lower = hit_path.to_string_lossy().to_ascii_lowercase();
        let cand_idx = self.unchecked_bash[from_unchecked_idx..]
            .iter()
            .find(|(_, p)| p.to_string_lossy().to_ascii_lowercase() == hit_lower)
            .map(|(idx, _)| *idx)?;
        self.candidates[cand_idx].resolved = Some(hit_path.to_path_buf());
        self.candidates[cand_idx].incomplete = false;
        Some(cand_idx)
    }

    async fn retry_unchecked_pass2(
        &mut self,
        git_path: &mut Option<PathBuf>,
        bash_cand_before_git: usize,
    ) -> Result<(), DetectError> {
        if self.hit.is_some() || !self.incomplete || self.remaining().is_zero() {
            return Ok(());
        }

        let mut bash_still_unresolved = !self.unchecked_bash.is_empty();
        if !self.unchecked_bash.is_empty() {
            let retry_paths: Vec<PathBuf> =
                self.unchecked_bash.iter().map(|(_, p)| p.clone()).collect();
            let (retry_hit, retry_unresolved) =
                retry_unchecked_candidates(&retry_paths, 0, self.deadline, self.cancel).await?;
            bash_still_unresolved = retry_unresolved;
            if let Some(hit_path) = retry_hit {
                let mut scoop_incomplete = false;
                let mut hit_after_git = true;
                if let Some(cand_idx) = self.backfill_retry_hit(0, &hit_path) {
                    hit_after_git = cand_idx >= bash_cand_before_git;
                    let label = self.candidates[cand_idx].label.clone();
                    if label == "PATH (bash)"
                        && let Some(shim_root) = scoop_root_from_shim(&hit_path)
                    {
                        let scoop_git_roots = [shim_root.join("apps").join("git").join("current")];
                        self.incomplete = false;
                        self.probe_candidates(install_bash_candidates(&scoop_git_roots))
                            .await?;
                        scoop_incomplete = self.incomplete;
                    }
                    if self.hit.is_none() {
                        self.hit = Some((label, hit_path));
                    }
                } else {
                    self.hit = Some((hit_path.to_string_lossy().into_owned(), hit_path));
                }
                self.incomplete = retry_unresolved
                    || scoop_incomplete
                    || (hit_after_git && !self.unchecked_git.is_empty());
            } else if !retry_unresolved {
                for (idx, _) in &self.unchecked_bash {
                    self.candidates[*idx].incomplete = false;
                }
            }
        }

        if self.hit.is_none() && !self.unchecked_git.is_empty() && !self.remaining().is_zero() {
            let (git_hit, git_unresolved) =
                retry_unchecked_candidates(&self.unchecked_git, 0, self.deadline, self.cancel)
                    .await?;
            let mut derived_incomplete = false;
            if let Some(found_git) = git_hit {
                if git_path.is_none() {
                    *git_path = Some(found_git.clone());
                }
                if let Some(root) = git_install_root(&found_git) {
                    let before_unchecked = self.unchecked_bash.len();
                    self.incomplete = false;
                    self.probe_candidates(install_bash_candidates(&[root]))
                        .await?;
                    derived_incomplete = self.incomplete;
                    if self.hit.is_none()
                        && self.unchecked_bash.len() > before_unchecked
                        && !self.remaining().is_zero()
                    {
                        let derived_paths: Vec<PathBuf> = self.unchecked_bash[before_unchecked..]
                            .iter()
                            .map(|(_, p)| p.clone())
                            .collect();
                        let (derived_hit, derived_unresolved) = retry_unchecked_candidates(
                            &derived_paths,
                            0,
                            self.deadline,
                            self.cancel,
                        )
                        .await?;
                        derived_incomplete = derived_unresolved;
                        if let Some(hit_path) = derived_hit {
                            if let Some(cand_idx) =
                                self.backfill_retry_hit(before_unchecked, &hit_path)
                            {
                                let label = self.candidates[cand_idx].label.clone();
                                self.hit = Some((label, hit_path));
                            } else {
                                self.hit =
                                    Some((hit_path.to_string_lossy().into_owned(), hit_path));
                            }
                        } else if !derived_unresolved {
                            for (idx, _) in &self.unchecked_bash[before_unchecked..] {
                                self.candidates[*idx].incomplete = false;
                            }
                        }
                    }
                }
            }
            self.incomplete = bash_still_unresolved || git_unresolved || derived_incomplete;
        } else if self.hit.is_none() && !bash_still_unresolved && self.unchecked_git.is_empty() {
            self.incomplete = false;
        }
        Ok(())
    }

    async fn probe_env_override(&mut self, name: &str, raw: &str) -> Result<(), DetectError> {
        let cleaned = clean_configured_path(raw);
        if cleaned.is_empty() {
            return Ok(());
        }
        let resolved = resolve_absolute(Path::new(&cleaned));
        let remaining = self.remaining();
        let budget = if is_network_path(&resolved.to_string_lossy()) {
            remaining.min(NETWORK_PROBE_CAP)
        } else {
            remaining
        };
        let (found, unchecked) = match probe_path(&resolved, budget, self.cancel).await? {
            ProbeResult::Unchecked => {
                self.skipped_dirs.insert(parent_dir_key(&resolved));
                (None, true)
            }
            ProbeResult::Present(info) => {
                self.env_directory = info.is_dir;
                (info.is_file.then_some(resolved.clone()), false)
            }
            ProbeResult::Absent => (None, false),
        };
        let cand_idx = self.candidates.len();
        self.record(format!("{name} env"), found, unchecked);
        if unchecked {
            self.unchecked_bash.push((cand_idx, resolved));
        }
        Ok(())
    }

    async fn probe_candidates(&mut self, paths: Vec<PathBuf>) -> Result<(), DetectError> {
        let items: Vec<(String, PathBuf)> = paths
            .into_iter()
            .filter(|p| {
                !is_wsl_bash_path(p) && self.seen.insert(p.to_string_lossy().to_ascii_lowercase())
            })
            .map(|p| (p.to_string_lossy().into_owned(), resolve_absolute(&p)))
            .collect();
        let resolved: Vec<PathBuf> = items.iter().map(|(_, p)| p.clone()).collect();
        let stop = (!self.force_refresh && self.hit.is_none()).then_some(0);
        let results = probe_candidates_ordered(
            &resolved,
            self.deadline,
            self.cancel,
            &mut self.skipped_dirs,
            stop,
        )
        .await?;
        for ((label, path), pr) in items.into_iter().zip(results) {
            let (found, unchecked) = match pr {
                ProbeResult::Present(info) if info.is_file => (Some(path.clone()), false),
                ProbeResult::Unchecked => (None, true),
                _ => (None, false),
            };
            let cand_idx = self.candidates.len();
            let done = self.record(label, found, unchecked);
            if unchecked {
                self.unchecked_bash.push((cand_idx, path));
            }
            if done {
                break;
            }
        }
        Ok(())
    }
}

pub(super) async fn detect_bash_with_snapshot(
    snapshot: &EnvSnapshot,
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
    use_global_cache: bool,
) -> Result<BashDetection, DetectError> {
    detect_bash_with_cache(
        snapshot,
        force_refresh,
        timeout,
        cancel,
        use_global_cache.then_some(&BASH_CACHE),
    )
    .await
}

pub(super) async fn detect_bash_with_cache(
    snapshot: &EnvSnapshot,
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
    cache: Option<&RuntimeCache<BashDetection>>,
) -> Result<BashDetection, DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    let settings_key = snapshot.bash_cache_key();
    let deadline = Instant::now() + timeout;

    if let Some(cache) = cache {
        if force_refresh {
            cache.clear();
        } else if let Some((cached, fresh)) = cache.get(&settings_key) {
            if fresh && !is_network_path(&cached.path.to_string_lossy()) {
                return Ok(cached);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let ProbeResult::Present(info) = probe_path(&cached.path, remaining, &cancel).await?
                && info.is_file
            {
                cache.set(settings_key, cached.clone());
                return Ok(cached);
            }
            cache.clear_if(|k, _| k == settings_key);
        }
    }

    let configured = snapshot.bash_override();
    let env_value = configured.map(|(_, value)| value.to_owned());

    let mut state = BashScanState::new(force_refresh, deadline, &cancel);
    let mut git_path: Option<PathBuf> = None;

    // 1. Explicit environment override (`AGYRS_BASH`, falling back to legacy `AGYRS_SHELL_BASH`)
    if let Some((name, value)) = configured {
        state.probe_env_override(name, value).await?;
    }

    // 2. Standard Git for Windows installation roots
    if !state.is_done() {
        let mut std_roots: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(|k| snapshot.get(k).filter(|v| !v.is_empty()))
            .map(|p| PathBuf::from(p).join("Git"))
            .collect();
        if let Some(p) = snapshot.get("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            std_roots.push(PathBuf::from(p).join("Programs").join("Git"));
        }
        state
            .probe_candidates(install_bash_candidates(&std_roots))
            .await?;
    }

    // 3. Infer Git install roots from `git` on PATH (checking subsequent git entries if the first has no bash)
    let bash_cand_before_git = state.candidates.len();
    if !state.is_done() {
        let git_lookup = lookup_path_async(
            "git",
            snapshot,
            false,
            PathLookupFilter::Native,
            deadline,
            &cancel,
            &mut state.skipped_dirs,
        )
        .await?;
        state.incomplete |= git_lookup.incomplete;
        state.unchecked_git.extend(git_lookup.unchecked);
        git_path = git_lookup.paths.first().cloned();
        let inferred_roots: Vec<PathBuf> = git_lookup
            .paths
            .iter()
            .filter_map(|p| git_install_root(p))
            .collect();
        state
            .probe_candidates(install_bash_candidates(&inferred_roots))
            .await?;
    }

    // 4. `bash` directly on PATH (excluding WSL shims and script shims; upgrade Scoop shims
    // to their real `apps\git\current\{usr\bin,bin}\bash.exe` install before falling back).
    if !state.is_done() {
        let bash_lookup = lookup_path_async(
            "bash",
            snapshot,
            true,
            PathLookupFilter::Bash,
            deadline,
            &cancel,
            &mut state.skipped_dirs,
        )
        .await?;
        let found_path = bash_lookup.paths.into_iter().next();
        if let Some(ref p) = found_path
            && let Some(shim_root) = scoop_root_from_shim(p)
        {
            let scoop_git_roots = [shim_root.join("apps").join("git").join("current")];
            state
                .probe_candidates(install_bash_candidates(&scoop_git_roots))
                .await?;
        }
        if !state.is_done() {
            let cand_idx = state.candidates.len();
            state.record(
                "PATH (bash)".to_string(),
                found_path,
                bash_lookup.incomplete,
            );
            if bash_lookup.incomplete {
                for p in bash_lookup.unchecked {
                    state.unchecked_bash.push((cand_idx, p));
                }
            }
        } else {
            state.incomplete |= bash_lookup.incomplete;
        }
    }

    // 5. Scoop, Scoop shims, MSYS2 and Cygwin
    if !state.is_done() {
        let scoop_roots = collect_scoop_roots(snapshot);
        let scoop_git_roots: Vec<PathBuf> = scoop_roots
            .iter()
            .map(|r| r.join("apps").join("git").join("current"))
            .collect();
        let mut extra_paths = install_bash_candidates(&scoop_git_roots);
        for r in &scoop_roots {
            extra_paths.push(r.join("shims").join("bash.exe"));
        }
        let raw_drive = snapshot
            .get("SystemDrive")
            .filter(|v| !v.is_empty())
            .unwrap_or("C:");
        let drive = if raw_drive.ends_with(['\\', '/']) {
            raw_drive.to_string()
        } else {
            format!(r"{raw_drive}\")
        };
        extra_paths.push(PathBuf::from(&drive).join(r"msys64\usr\bin\bash.exe"));
        extra_paths.push(PathBuf::from(&drive).join(r"cygwin64\bin\bash.exe"));
        state.probe_candidates(extra_paths).await?;
    }

    state
        .retry_unchecked_pass2(&mut git_path, bash_cand_before_git)
        .await?;

    let Some((source, bash_path)) = state.hit else {
        if state.incomplete {
            return Err(DetectError::Timeout {
                kind: RuntimeKind::Bash,
                candidates: state.candidates,
            });
        }
        return Err(DetectError::NotFound {
            kind: RuntimeKind::Bash,
            candidates: state.candidates,
            env_value,
            env_directory: state.env_directory,
            git_path,
        });
    };

    let tools_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(MSYS_TOOLS_BUDGET);
    let (companion_dirs, is_git_install, companion_incomplete) =
        probe_companion_dirs(&bash_path, tools_budget, &cancel).await?;

    let detection = BashDetection {
        path: bash_path,
        companion_dirs,
        candidates: state.candidates,
        incomplete: state.incomplete | companion_incomplete,
        env_valid: configured.is_some_and(|(name, _)| source.strip_suffix(" env") == Some(name)),
        source: Some(source),
        git_path,
        is_git_install,
        env_value,
        env_directory: state.env_directory,
    };

    if let Some(cache) = cache
        && !detection.incomplete
    {
        cache.set(settings_key, detection.clone());
    }

    Ok(detection)
}
