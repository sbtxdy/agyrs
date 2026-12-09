//! Bounded local-volume `PATH`/`PATHEXT` cache for direct native and safe batch-shim launches.
//!
//! Strictly avoids caching UNC/network paths or relative `PATH` directories, isolates `.com`
//! and bare `.cmd`/`.bat` auto-append under Bash, protects against `.ps1` and extensionless
//! POSIX-script shadowing, rejects `WindowsApps` and zero-byte stubs, and validates directory
//! `mtime` on cache hits so newly shadowed executables take effect at once.

use super::detect::{clean_configured_path, is_windowsapps_dir};
use super::path_stat::is_network_path;
use crate::shared::settings::DEFAULT_PATHEXT;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

const MAX_CACHE_ENTRIES: usize = 256;
const MAX_ENV_SLOTS: usize = 4;
const CACHE_TTL: Duration = Duration::from_secs(30);

/// Resolution semantics matching the caller's target shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirectResolveMode {
    Bash,
    Pwsh,
}

/// Target resolved by `PATH`/`PATHEXT` lookup for direct native or safe batch execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectTarget {
    NativeExe(PathBuf),
    BatchShim(PathBuf),
}

impl DirectTarget {
    pub fn path(&self) -> &Path {
        match self {
            Self::NativeExe(p) | Self::BatchShim(p) => p,
        }
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    resolved: Option<DirectTarget>,
    expires_at: Instant,
    last_used: u64,
    watched_dirs: Vec<(PathBuf, Option<SystemTime>)>,
}

#[derive(Debug, Default)]
struct DirectPathCache {
    next_env_id: u64,
    tick: u64,
    envs: Vec<(u64, String, String)>,
    entries: HashMap<(u64, DirectResolveMode, String), CacheEntry>,
}

impl DirectPathCache {
    fn find_env(&mut self, path_env: &str, pathext: &str) -> Option<u64> {
        let pos = self
            .envs
            .iter()
            .position(|(_, p, pe)| p == path_env && pe == pathext)?;
        let entry = self.envs.remove(pos);
        let id = entry.0;
        self.envs.insert(0, entry);
        Some(id)
    }

    fn intern_env(&mut self, path_env: &str, pathext: &str) -> u64 {
        if let Some(id) = self.find_env(path_env, pathext) {
            return id;
        }
        self.next_env_id = self.next_env_id.wrapping_add(1).max(1);
        let id = self.next_env_id;
        if self.envs.len() >= MAX_ENV_SLOTS
            && let Some((evicted_id, _, _)) = self.envs.pop()
        {
            self.entries.retain(|(eid, _, _), _| *eid != evicted_id);
        }
        self.envs
            .insert(0, (id, path_env.to_string(), pathext.to_string()));
        id
    }

    fn get(
        &mut self,
        env_id: u64,
        mode: DirectResolveMode,
        key_lower: &str,
    ) -> Option<Option<DirectTarget>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let now = Instant::now();
        let key = (env_id, mode, key_lower.to_string());
        if let Some(entry) = self.entries.get_mut(&key) {
            let valid = now < entry.expires_at
                && entry
                    .watched_dirs
                    .iter()
                    .all(|(dir, prev_mtime)| dir_mtime(dir) == *prev_mtime);
            if valid {
                entry.last_used = tick;
                return Some(entry.resolved.clone());
            }
            self.entries.remove(&key);
        }
        None
    }

    fn insert(
        &mut self,
        env_id: u64,
        mode: DirectResolveMode,
        key_lower: String,
        resolved: Option<DirectTarget>,
        watched_dirs: Vec<(PathBuf, Option<SystemTime>)>,
    ) {
        self.tick = self.tick.wrapping_add(1);
        let now = Instant::now();
        let key = (env_id, mode, key_lower);
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_CACHE_ENTRIES {
            self.entries.retain(|_, v| now < v.expires_at);
            if self.entries.len() >= MAX_CACHE_ENTRIES
                && let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(
            key,
            CacheEntry {
                resolved,
                expires_at: now + CACHE_TTL,
                last_used: self.tick,
                watched_dirs,
            },
        );
    }

    fn invalidate_by_path(&mut self, target_lower: &str) {
        self.entries.retain(|_, entry| {
            !entry.resolved.as_ref().is_some_and(|target| {
                target.path().to_string_lossy().to_ascii_lowercase() == target_lower
            })
        });
    }
}

static DIRECT_PATH_CACHE: LazyLock<Mutex<DirectPathCache>> =
    LazyLock::new(|| Mutex::new(DirectPathCache::default()));

enum LookupOutcome {
    Cacheable {
        resolved: Option<DirectTarget>,
        watched_dirs: Vec<(PathBuf, Option<SystemTime>)>,
    },
    UncacheableSkip,
}

fn dir_mtime(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

fn has_valid_ext(name: &str) -> Option<&str> {
    let dot = name.rfind('.')?;
    let ext = &name[dot..];
    (ext.len() > 1 && ext[1..].bytes().all(|b| b.is_ascii_alphanumeric())).then_some(ext)
}

fn is_native_exe_ext(ext: &str, mode: DirectResolveMode) -> bool {
    match mode {
        DirectResolveMode::Bash => ext.eq_ignore_ascii_case(".exe"),
        DirectResolveMode::Pwsh => {
            ext.eq_ignore_ascii_case(".exe") || ext.eq_ignore_ascii_case(".com")
        }
    }
}

fn is_batch_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case(".cmd") || ext.eq_ignore_ascii_case(".bat")
}

#[derive(Clone, Copy)]
enum TargetKind {
    NativeExe,
    BatchShim,
}

fn classify_ext(ext: &str, mode: DirectResolveMode) -> Option<TargetKind> {
    if is_native_exe_ext(ext, mode) {
        Some(TargetKind::NativeExe)
    } else if is_batch_ext(ext) {
        Some(TargetKind::BatchShim)
    } else {
        None
    }
}

fn resolve_nonempty_target(
    dir: &Path,
    candidate: PathBuf,
    kind: TargetKind,
) -> Option<DirectTarget> {
    if is_windowsapps_dir(dir) || !is_regular_nonempty_file(&candidate, true) {
        return None;
    }
    Some(match kind {
        TargetKind::NativeExe => DirectTarget::NativeExe(candidate),
        TargetKind::BatchShim => DirectTarget::BatchShim(candidate),
    })
}

fn is_regular_nonempty_file(path: &Path, require_nonempty: bool) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && (!require_nonempty || m.len() > 0))
        .unwrap_or(false)
}

fn parse_pathext(pathext: &str) -> Vec<String> {
    let raw = if pathext.trim().is_empty() {
        DEFAULT_PATHEXT
    } else {
        pathext
    };
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(';') {
        let trimmed = part.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            continue;
        }
        let dot_ext = if trimmed.starts_with('.') {
            trimmed
        } else {
            format!(".{trimmed}")
        };
        if !out.contains(&dot_ext) {
            out.push(dot_ext);
        }
    }
    if out.is_empty() {
        return parse_pathext(DEFAULT_PATHEXT);
    }
    out
}

fn probe_local_path(
    name: &str,
    path_env: &str,
    pathext: &str,
    mode: DirectResolveMode,
) -> LookupOutcome {
    let explicit_ext = has_valid_ext(name);
    let explicit_kind = match explicit_ext {
        Some(ext) => match classify_ext(ext, mode) {
            Some(kind) => Some(kind),
            None => {
                return LookupOutcome::Cacheable {
                    resolved: None,
                    watched_dirs: Vec::new(),
                };
            }
        },
        None => None,
    };

    let exts = if explicit_kind.is_some() {
        Vec::new()
    } else {
        parse_pathext(pathext)
    };
    let mut watched_dirs: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();

    for raw_dir in path_env.split(';') {
        let cleaned = clean_configured_path(raw_dir);
        if cleaned.is_empty() {
            continue;
        }
        if is_network_path(&cleaned) {
            return LookupOutcome::UncacheableSkip;
        }
        let dir = Path::new(&cleaned);
        if !dir.is_absolute() {
            return LookupOutcome::UncacheableSkip;
        }
        if !watched_dirs.iter().any(|(d, _)| d == dir) {
            watched_dirs.push((dir.to_path_buf(), dir_mtime(dir)));
        }

        if let Some(kind) = explicit_kind {
            let candidate = dir.join(name);
            if is_regular_nonempty_file(&candidate, false) {
                return LookupOutcome::Cacheable {
                    resolved: resolve_nonempty_target(dir, candidate, kind),
                    watched_dirs,
                };
            }
            continue;
        }

        match mode {
            DirectResolveMode::Bash => {
                if is_regular_nonempty_file(&dir.join(name), false) {
                    return LookupOutcome::Cacheable {
                        resolved: None,
                        watched_dirs,
                    };
                }
            }
            DirectResolveMode::Pwsh => {
                if is_regular_nonempty_file(&dir.join(format!("{name}.ps1")), false) {
                    return LookupOutcome::Cacheable {
                        resolved: None,
                        watched_dirs,
                    };
                }
            }
        }

        for ext in &exts {
            // Git Bash does not execute DOS `.com` binaries; ignore `.com` so sibling/later `.exe` wins.
            if mode == DirectResolveMode::Bash && ext.eq_ignore_ascii_case(".com") {
                continue;
            }
            let candidate = dir.join(format!("{name}{ext}"));
            if is_regular_nonempty_file(&candidate, false) {
                let resolved = match mode {
                    DirectResolveMode::Bash => is_native_exe_ext(ext, mode)
                        .then(|| resolve_nonempty_target(dir, candidate, TargetKind::NativeExe))
                        .flatten(),
                    DirectResolveMode::Pwsh => classify_ext(ext, mode)
                        .and_then(|kind| resolve_nonempty_target(dir, candidate, kind)),
                };
                return LookupOutcome::Cacheable {
                    resolved,
                    watched_dirs,
                };
            }
        }
    }

    LookupOutcome::Cacheable {
        resolved: None,
        watched_dirs,
    }
}

fn resolve_direct_target_in(
    cache_lock: &Mutex<DirectPathCache>,
    name: &str,
    path_env: &str,
    pathext: &str,
    mode: DirectResolveMode,
) -> Option<DirectTarget> {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || path_env.trim().is_empty() {
        return None;
    }

    let key_lower = name.to_ascii_lowercase();
    {
        let mut cache = cache_lock.lock();
        if let Some(env_id) = cache.find_env(path_env, pathext)
            && let Some(hit) = cache.get(env_id, mode, &key_lower)
        {
            return hit;
        }
    }

    match probe_local_path(name, path_env, pathext, mode) {
        LookupOutcome::Cacheable {
            resolved,
            watched_dirs,
        } => {
            let mut cache = cache_lock.lock();
            let env_id = cache.intern_env(path_env, pathext);
            cache.insert(env_id, mode, key_lower, resolved.clone(), watched_dirs);
            resolved
        }
        LookupOutcome::UncacheableSkip => None,
    }
}

fn invalidate_direct_exec_path_in(cache_lock: &Mutex<DirectPathCache>, path: &Path) {
    let target = path.to_string_lossy().to_ascii_lowercase();
    cache_lock.lock().invalidate_by_path(&target);
}

/// Resolve a bare or explicitly-typed native executable or safe `.cmd`/`.bat` shim along
/// `path_env` + `pathext` using a bounded 256-entry local cache, returning `None` on UNC/relative
/// paths, unsupported scripts, or shadowing matches.
pub fn resolve_direct_target(
    name: &str,
    path_env: &str,
    pathext: &str,
    mode: DirectResolveMode,
) -> Option<DirectTarget> {
    resolve_direct_target_in(&DIRECT_PATH_CACHE, name, path_env, pathext, mode)
}

/// Remove any cached direct-spawn entry resolving to `path` (case-insensitively on Windows).
pub fn invalidate_direct_exec_path(path: &Path) {
    invalidate_direct_exec_path_in(&DIRECT_PATH_CACHE, path);
}

#[cfg(test)]
#[path = "path_cache_tests.rs"]
mod tests;
