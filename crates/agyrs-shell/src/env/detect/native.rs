//! PowerShell 7 and Python discovery, WindowsApps alias inspection and caching.

use super::{
    DetectError, EnvSnapshot, PathLookupFilter, ProbeResult, PythonAliasStatus, RuntimeCache,
    RuntimeKind, cached_registry_paths, clean_configured_path, expand_path_candidates,
    lookup_path_async, probe_path, retry_unchecked_candidates,
};
use crate::env::path_stat::is_network_path;
use crate::win32::CREATE_NO_WINDOW;
use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

static STORE_REDIRECTOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\\/]windowsapps[\\/]microsoft\.desktopappinstaller_[^\\/]+__8wekyb3d8bbwe[\\/]appinstallerpythonredirector\.exe$",
    )
    .expect("valid store redirector regex")
});

static PACKAGED_PYTHON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\\/]windowsapps[\\/]pythonsoftwarefoundation\.python\.\d+\.\d+_[^\\/]+__qbz5n2kfra8p0[\\/]python(?:\d+(?:\.\d+)?)?\.exe$",
    )
    .expect("valid packaged python regex")
});

static PYTHON_MANAGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\\/]windowsapps[\\/]pythonsoftwarefoundation\.pythonmanager_[^\\/]+__(3847v3x7pw1km|qbz5n2kfra8p0)[\\/]python3?\.exe$",
    )
    .expect("valid python manager regex")
});

static PWSH_CACHE: RuntimeCache<Option<PathBuf>> = RuntimeCache::new();
static PYTHON_CACHE: RuntimeCache<Option<PathBuf>> = RuntimeCache::new();

#[cfg(test)]
pub(super) fn invalidate_pwsh_cache() {
    PWSH_CACHE.clear();
}

#[cfg(test)]
pub(super) fn invalidate_python_cache() {
    PYTHON_CACHE.clear();
}

pub(super) fn invalidate_cache_by_path(target_lower: &str) {
    for cache in [&PWSH_CACHE, &PYTHON_CACHE] {
        cache.clear_if(|_, entry| {
            entry
                .as_ref()
                .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase() == target_lower)
        });
    }
}

/// Build a minimal `EnvSnapshot` carrying only `PATH` (+ registry additions) and `PATHEXT`,
/// avoiding cloning every unrelated process environment variable on each native runtime lookup.
fn native_env_snapshot() -> EnvSnapshot {
    let mut pairs = Vec::with_capacity(2);
    if let Ok(path) = std::env::var("PATH") {
        pairs.push(("PATH".to_string(), path));
    }
    if let Ok(pathext) = std::env::var("PATHEXT") {
        pairs.push(("PATHEXT".to_string(), pathext));
    }
    let mut snapshot = EnvSnapshot::from_pairs(std::env::current_dir().unwrap_or_default(), pairs);
    let reg_snapshot = cached_registry_paths(false);
    snapshot.append_registry_paths(&reg_snapshot);
    snapshot
}

/// Returns `true` when `dir` is `...\Microsoft\WindowsApps` or a path nested inside it.
pub fn is_windowsapps_dir(dir: &Path) -> bool {
    let raw = clean_configured_path(&dir.to_string_lossy());
    if raw.is_empty() {
        return false;
    }
    let normalized = raw.replace('/', "\\").to_ascii_lowercase();
    let trimmed = normalized.trim_end_matches('\\');
    trimmed.ends_with(r"\microsoft\windowsapps")
        || trimmed == r"microsoft\windowsapps"
        || trimmed.contains(r"\microsoft\windowsapps\")
        || trimmed.starts_with(r"microsoft\windowsapps\")
}

/// Quick substring check for whether a host `PATH` string contains a `Microsoft\WindowsApps` entry.
pub fn has_windowsapps_on_path(path_env: &str) -> bool {
    path_env
        .split(';')
        .any(|entry| is_windowsapps_dir(Path::new(entry)))
}

/// Inspect a `Microsoft\WindowsApps\python*.exe` alias target to distinguish Store placeholders
/// from packaged Microsoft Store Python runtimes and official `pymanager.exe` managed installs.
pub async fn inspect_windowsapps_python_alias(
    alias_path: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<PythonAliasStatus, DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    let deadline = Instant::now() + timeout;
    let alias_owned = alias_path.to_path_buf();
    let target = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(DetectError::Cancelled),
        res = tokio::task::spawn_blocking(move || crate::win32::read_link_or_app_exec_target(&alias_owned)) => {
            match res.expect("reparse probe task panicked") {
                Ok(t) => t,
                Err(_) => return Ok(PythonAliasStatus::Unknown),
            }
        }
        () = tokio::time::sleep(timeout) => return Err(DetectError::timeout(RuntimeKind::Python)),
    };
    let target_str = target.to_string_lossy().replace('/', "\\");
    if STORE_REDIRECTOR_RE.is_match(&target_str) {
        return Ok(PythonAliasStatus::Placeholder);
    }

    let runtime_path = if PACKAGED_PYTHON_RE.is_match(&target_str) {
        PathBuf::from(&target_str)
    } else if let Some(caps) = PYTHON_MANAGER_RE.captures(&target_str) {
        let Some(suffix) = caps.get(1).map(|m| m.as_str()) else {
            return Ok(PythonAliasStatus::Unknown);
        };
        let alias_str = alias_path.to_string_lossy().replace('/', "\\");
        let lower_alias = alias_str.to_ascii_lowercase();
        let Some(idx) = lower_alias.find(r"\microsoft\windowsapps") else {
            return Ok(PythonAliasStatus::Unknown);
        };
        let pymanager = PathBuf::from(&alias_str[..idx])
            .join(r"Microsoft\WindowsApps")
            .join(format!("PythonSoftwareFoundation.PythonManager_{suffix}"))
            .join("pymanager.exe");
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DetectError::timeout(RuntimeKind::Python));
        }
        match query_pymanager_exe(&pymanager, remaining, &cancel).await? {
            Some(exe) => exe,
            None => return Ok(PythonAliasStatus::Unknown),
        }
    } else {
        return Ok(PythonAliasStatus::Unknown);
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    match probe_path(&runtime_path, remaining, &cancel).await? {
        ProbeResult::Present(info) if info.is_file && info.len > 0 => {
            Ok(PythonAliasStatus::Installed(runtime_path))
        }
        ProbeResult::Unchecked => Err(DetectError::timeout(RuntimeKind::Python)),
        _ => Ok(PythonAliasStatus::Unknown),
    }
}

async fn query_pymanager_exe(
    pymanager: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Option<PathBuf>, DetectError> {
    let mut cmd = Command::new(pymanager);
    cmd.args(["list", "--one", "-f=exe"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

    let Ok(child) = cmd.spawn() else {
        return Ok(None);
    };
    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(DetectError::Cancelled),
        res = child.wait_with_output() => match res {
            Ok(out) => out,
            Err(_) => return Ok(None),
        },
        () = tokio::time::sleep(timeout) => return Err(DetectError::timeout(RuntimeKind::Python)),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if line.is_empty()
        || line.contains('\r')
        || line.contains('\n')
        || !line.to_ascii_lowercase().ends_with(".exe")
    {
        return Ok(None);
    }
    let candidate = PathBuf::from(&line);
    if !candidate.is_absolute() {
        return Ok(None);
    }
    Ok(Some(candidate))
}

/// Detect PowerShell 7 (`pwsh.exe`) from host `PATH` with 30-second local-volume caching.
pub async fn detect_pwsh(
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<PathBuf, DetectError> {
    let snapshot = native_env_snapshot();
    detect_native_with_snapshot(
        RuntimeKind::Pwsh,
        &snapshot,
        force_refresh,
        timeout,
        cancel,
        true,
    )
    .await
}

/// Detect a real `python.exe` from host `PATH`, skipping Microsoft Store WindowsApps placeholders
/// and resolving official `pymanager.exe` / packaged Store Python runtimes when needed.
pub async fn detect_python(
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<PathBuf, DetectError> {
    let snapshot = native_env_snapshot();
    detect_native_with_snapshot(
        RuntimeKind::Python,
        &snapshot,
        force_refresh,
        timeout,
        cancel,
        true,
    )
    .await
}

pub(super) async fn detect_native_with_snapshot(
    kind: RuntimeKind,
    snapshot: &EnvSnapshot,
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
    use_global_cache: bool,
) -> Result<PathBuf, DetectError> {
    let cache = use_global_cache.then_some(match kind {
        RuntimeKind::Pwsh => &PWSH_CACHE,
        RuntimeKind::Python => &PYTHON_CACHE,
        RuntimeKind::Bash => unreachable!("detect_native_with_snapshot is only for pwsh/python"),
    });
    detect_native_with_cache(kind, snapshot, force_refresh, timeout, cancel, cache).await
}

async fn detect_native_with_cache(
    kind: RuntimeKind,
    snapshot: &EnvSnapshot,
    force_refresh: bool,
    timeout: Duration,
    cancel: CancellationToken,
    cache: Option<&RuntimeCache<Option<PathBuf>>>,
) -> Result<PathBuf, DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    let settings_key = snapshot.native_cache_key();
    if let Some(cache) = cache {
        if force_refresh {
            cache.clear();
        } else if let Some((cached, true)) = cache.get(&settings_key) {
            return cached.ok_or_else(|| DetectError::not_found(kind));
        }
    }

    let deadline = Instant::now() + timeout;
    let mut skipped_dirs = HashSet::new();

    let (exe_name, filter_mode) = match kind {
        RuntimeKind::Pwsh => ("pwsh.exe", PathLookupFilter::Native),
        RuntimeKind::Python => ("python.exe", PathLookupFilter::PythonNonWindowsApps),
        RuntimeKind::Bash => unreachable!(),
    };
    let min_len = u64::from(filter_mode == PathLookupFilter::PythonNonWindowsApps);

    let lookup = lookup_path_async(
        exe_name,
        snapshot,
        true,
        filter_mode,
        deadline,
        &cancel,
        &mut skipped_dirs,
    )
    .await?;

    let mut found = lookup.paths.into_iter().next();
    let mut incomplete = lookup.incomplete;
    let mut timed_out = lookup.incomplete;

    if found.is_none()
        && !lookup.unchecked.is_empty()
        && !deadline.saturating_duration_since(Instant::now()).is_zero()
    {
        let (retry_hit, retry_incomplete) =
            retry_unchecked_candidates(&lookup.unchecked, min_len, deadline, &cancel).await?;
        incomplete = retry_incomplete;
        if let Some(hit) = retry_hit {
            found = Some(hit);
        } else {
            timed_out = retry_incomplete;
        }
    }

    // If no non-WindowsApps python.exe was found, check whether a WindowsApps entry points to a
    // verified official Python runtime or pymanager.exe installation (never executing Store stubs).
    if found.is_none() && kind == RuntimeKind::Python {
        let (path_env, pathext) = snapshot.path_and_ext();
        let alias_candidates: Vec<PathBuf> =
            expand_path_candidates("python.exe", path_env, pathext, true)
                .into_iter()
                .filter(|p| is_windowsapps_dir(p))
                .collect();
        for alias in alias_candidates {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            match inspect_windowsapps_python_alias(&alias, remaining, cancel.clone()).await {
                Ok(PythonAliasStatus::Installed(real_exe)) => {
                    found = Some(real_exe);
                    break;
                }
                Ok(_) => {}
                Err(DetectError::Timeout { .. }) => {
                    timed_out = true;
                    break;
                }
                Err(err) => return Err(err),
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
        }
    }

    let Some(resolved) = found else {
        if timed_out {
            return Err(DetectError::timeout(kind));
        }
        if let Some(cache) = cache {
            cache.set(settings_key, None);
        }
        return Err(DetectError::not_found(kind));
    };

    if let Some(cache) = cache
        && !incomplete
        && !is_network_path(&resolved.to_string_lossy())
    {
        cache.set(settings_key, Some(resolved.clone()));
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caches_not_found_within_ttl_until_force_refresh() {
        let dir = std::env::temp_dir().join(format!("agyrs-py-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let snapshot = EnvSnapshot::from_pairs(
            dir.clone(),
            [("PATH".to_string(), dir.to_string_lossy().into_owned())],
        );
        let key = snapshot.native_cache_key();
        let local_cache: RuntimeCache<Option<PathBuf>> = RuntimeCache::new();

        let err = detect_native_with_cache(
            RuntimeKind::Python,
            &snapshot,
            false,
            Duration::from_secs(2),
            CancellationToken::new(),
            Some(&local_cache),
        )
        .await
        .expect_err("empty dir must report NotFound");
        assert!(matches!(
            err,
            DetectError::NotFound {
                kind: RuntimeKind::Python,
                ..
            }
        ));
        assert_eq!(local_cache.get(&key), Some((None, true)));

        // Creating python.exe on disk still hits the 30s negative cache until force_refresh.
        let fake_py = dir.join("python.exe");
        std::fs::write(&fake_py, b"MZ-test").expect("write fake python.exe");
        let cached_err = detect_native_with_cache(
            RuntimeKind::Python,
            &snapshot,
            false,
            Duration::from_secs(2),
            CancellationToken::new(),
            Some(&local_cache),
        )
        .await
        .expect_err("cached NotFound must bypass rescan");
        assert!(matches!(cached_err, DetectError::NotFound { .. }));

        // force_refresh clears the negative cache and discovers the new binary.
        let found = detect_native_with_cache(
            RuntimeKind::Python,
            &snapshot,
            true,
            Duration::from_secs(2),
            CancellationToken::new(),
            Some(&local_cache),
        )
        .await
        .expect("force_refresh must clear cached NotFound");
        assert_eq!(found, fake_py);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
