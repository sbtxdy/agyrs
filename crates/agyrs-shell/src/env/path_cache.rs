//! Bounded local-volume `PATH`/`PATHEXT` cache for direct native and safe batch-shim launches.
//!
//! Strictly avoids caching UNC/network paths or relative `PATH` directories, isolates `.com`
//! and bare `.cmd`/`.bat` auto-append under Bash, protects against `.ps1` and extensionless
//! POSIX-script shadowing, rejects `WindowsApps` and zero-byte stubs, and validates directory
//! `mtime` on cache hits so newly shadowed executables take effect at once.

use super::detect::{clean_configured_path, is_windowsapps_dir};
use super::path_stat::is_network_path;
use crate::shared::settings::DEFAULT_PATHEXT;
use parking_lot::RwLock;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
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

type WatchedDirs = Arc<[(PathBuf, Option<SystemTime>)]>;

#[derive(Debug)]
struct CacheEntry {
    resolved: Option<DirectTarget>,
    expires_at: Instant,
    last_used: AtomicU64,
    watched_dirs: WatchedDirs,
}

#[derive(Debug)]
struct EnvSlot {
    id: u64,
    path_env: String,
    pathext: String,
    last_used: AtomicU64,
    bash: HashMap<String, CacheEntry>,
    pwsh: HashMap<String, CacheEntry>,
}

impl EnvSlot {
    fn new(id: u64, path_env: String, pathext: String, tick: u64) -> Self {
        Self {
            id,
            path_env,
            pathext,
            last_used: AtomicU64::new(tick),
            bash: HashMap::new(),
            pwsh: HashMap::new(),
        }
    }

    fn mode_map(&self, mode: DirectResolveMode) -> &HashMap<String, CacheEntry> {
        match mode {
            DirectResolveMode::Bash => &self.bash,
            DirectResolveMode::Pwsh => &self.pwsh,
        }
    }

    fn mode_map_mut(&mut self, mode: DirectResolveMode) -> &mut HashMap<String, CacheEntry> {
        match mode {
            DirectResolveMode::Bash => &mut self.bash,
            DirectResolveMode::Pwsh => &mut self.pwsh,
        }
    }
}

enum LookupSnapshot {
    Candidate {
        env_id: u64,
        expires_at: Instant,
        resolved: Option<DirectTarget>,
        watched_dirs: WatchedDirs,
    },
    Expired {
        env_id: u64,
        expires_at: Instant,
    },
    Miss,
}

#[derive(Debug, Default)]
struct DirectPathCache {
    next_env_id: u64,
    tick: AtomicU64,
    envs: Vec<EnvSlot>,
}

impl DirectPathCache {
    fn next_tick(&self) -> u64 {
        self.tick.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn entry_count(&self) -> usize {
        self.envs
            .iter()
            .map(|slot| slot.bash.len() + slot.pwsh.len())
            .sum()
    }

    #[cfg(test)]
    fn contains_resolved_path(&self, path: &Path) -> bool {
        let target_lower = path.to_string_lossy().to_ascii_lowercase();
        self.envs.iter().any(|slot| {
            slot.bash.values().chain(slot.pwsh.values()).any(|entry| {
                entry.resolved.as_ref().is_some_and(|target| {
                    target.path().to_string_lossy().to_ascii_lowercase() == target_lower
                })
            })
        })
    }

    fn lookup_snapshot(
        &self,
        path_env: &str,
        pathext: &str,
        mode: DirectResolveMode,
        key_lower: &str,
        now: Instant,
    ) -> LookupSnapshot {
        let Some(slot) = self
            .envs
            .iter()
            .find(|s| s.path_env == path_env && s.pathext == pathext)
        else {
            return LookupSnapshot::Miss;
        };
        let tick = self.next_tick();
        slot.last_used.store(tick, Ordering::Relaxed);
        let Some(entry) = slot.mode_map(mode).get(key_lower) else {
            return LookupSnapshot::Miss;
        };
        if now < entry.expires_at {
            entry.last_used.store(tick, Ordering::Relaxed);
            LookupSnapshot::Candidate {
                env_id: slot.id,
                expires_at: entry.expires_at,
                resolved: entry.resolved.clone(),
                watched_dirs: Arc::clone(&entry.watched_dirs),
            }
        } else {
            LookupSnapshot::Expired {
                env_id: slot.id,
                expires_at: entry.expires_at,
            }
        }
    }

    fn remove_if_same_generation(
        &mut self,
        env_id: u64,
        mode: DirectResolveMode,
        key_lower: &str,
        expires_at: Instant,
    ) {
        if let Some(slot) = self.envs.iter_mut().find(|s| s.id == env_id) {
            let map = slot.mode_map_mut(mode);
            if map
                .get(key_lower)
                .is_some_and(|e| e.expires_at == expires_at)
            {
                map.remove(key_lower);
            }
        }
    }

    fn intern_env(&mut self, path_env: &str, pathext: &str) -> u64 {
        let tick = self.next_tick();
        if let Some(slot) = self
            .envs
            .iter()
            .find(|s| s.path_env == path_env && s.pathext == pathext)
        {
            slot.last_used.store(tick, Ordering::Relaxed);
            return slot.id;
        }
        self.next_env_id = self.next_env_id.wrapping_add(1).max(1);
        let id = self.next_env_id;
        if self.envs.len() >= MAX_ENV_SLOTS
            && let Some((evict_idx, _)) = self
                .envs
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used.load(Ordering::Relaxed))
        {
            self.envs.swap_remove(evict_idx);
        }
        self.envs.push(EnvSlot::new(
            id,
            path_env.to_string(),
            pathext.to_string(),
            tick,
        ));
        id
    }

    fn insert(
        &mut self,
        env_id: u64,
        mode: DirectResolveMode,
        key_lower: String,
        resolved: Option<DirectTarget>,
        watched_dirs: Vec<(PathBuf, Option<SystemTime>)>,
    ) {
        let tick = self.next_tick();
        let now = Instant::now();
        let is_new_key = self
            .envs
            .iter()
            .find(|s| s.id == env_id)
            .is_some_and(|s| !s.mode_map(mode).contains_key(&key_lower));
        if is_new_key && self.entry_count() >= MAX_CACHE_ENTRIES {
            for slot in &mut self.envs {
                slot.bash.retain(|_, v| now < v.expires_at);
                slot.pwsh.retain(|_, v| now < v.expires_at);
            }
            if self.entry_count() >= MAX_CACHE_ENTRIES {
                let oldest = self
                    .envs
                    .iter()
                    .flat_map(|slot| {
                        slot.bash
                            .iter()
                            .map(move |(k, v)| {
                                (
                                    slot.id,
                                    DirectResolveMode::Bash,
                                    k,
                                    v.last_used.load(Ordering::Relaxed),
                                )
                            })
                            .chain(slot.pwsh.iter().map(move |(k, v)| {
                                (
                                    slot.id,
                                    DirectResolveMode::Pwsh,
                                    k,
                                    v.last_used.load(Ordering::Relaxed),
                                )
                            }))
                    })
                    .min_by_key(|(_, _, _, used)| *used)
                    .map(|(sid, m, k, _)| (sid, m, k.clone()));
                if let Some((sid, m, oldest_key)) = oldest
                    && let Some(slot) = self.envs.iter_mut().find(|s| s.id == sid)
                {
                    slot.mode_map_mut(m).remove(&oldest_key);
                }
            }
        }
        if let Some(slot) = self.envs.iter_mut().find(|s| s.id == env_id) {
            slot.last_used.store(tick, Ordering::Relaxed);
            slot.mode_map_mut(mode).insert(
                key_lower,
                CacheEntry {
                    resolved,
                    expires_at: now + CACHE_TTL,
                    last_used: AtomicU64::new(tick),
                    watched_dirs: Arc::from(watched_dirs),
                },
            );
        }
    }

    fn invalidate_by_path(&mut self, target_lower: &str) {
        for slot in &mut self.envs {
            for map in [&mut slot.bash, &mut slot.pwsh] {
                map.retain(|_, entry| {
                    !entry.resolved.as_ref().is_some_and(|target| {
                        target.path().to_string_lossy().to_ascii_lowercase() == target_lower
                    })
                });
            }
        }
    }
}

static DIRECT_PATH_CACHE: LazyLock<RwLock<DirectPathCache>> =
    LazyLock::new(|| RwLock::new(DirectPathCache::default()));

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

pub(crate) fn is_bare_versioned_name(name: &str) -> bool {
    !name.contains(['/', '\\', ':'])
        && name.rsplit_once('.').is_some_and(|(stem, minor)| {
            stem.as_bytes().last().is_some_and(u8::is_ascii_digit)
                && !minor.is_empty()
                && minor.bytes().all(|digit| digit.is_ascii_digit())
        })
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
    let explicit_ext = has_valid_ext(name).filter(|_| !is_bare_versioned_name(name));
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
    cache_lock: &RwLock<DirectPathCache>,
    name: &str,
    path_env: &str,
    pathext: &str,
    mode: DirectResolveMode,
) -> Option<DirectTarget> {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || path_env.trim().is_empty() {
        return None;
    }

    let key_lower = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    };
    let now = Instant::now();
    let snapshot = {
        let cache = cache_lock.read();
        cache.lookup_snapshot(path_env, pathext, mode, &key_lower, now)
    };

    match snapshot {
        LookupSnapshot::Candidate {
            env_id,
            expires_at,
            resolved,
            watched_dirs,
        } => {
            // Validate directory mtimes lock-free so concurrent hits never stall behind stat I/O.
            if watched_dirs
                .iter()
                .all(|(dir, prev_mtime)| dir_mtime(dir) == *prev_mtime)
            {
                return resolved;
            }
            cache_lock
                .write()
                .remove_if_same_generation(env_id, mode, &key_lower, expires_at);
        }
        LookupSnapshot::Expired { env_id, expires_at } => {
            cache_lock
                .write()
                .remove_if_same_generation(env_id, mode, &key_lower, expires_at);
        }
        LookupSnapshot::Miss => {}
    }

    match probe_local_path(name, path_env, pathext, mode) {
        LookupOutcome::Cacheable {
            resolved,
            watched_dirs,
        } => {
            let mut cache = cache_lock.write();
            let env_id = cache.intern_env(path_env, pathext);
            cache.insert(
                env_id,
                mode,
                key_lower.into_owned(),
                resolved.clone(),
                watched_dirs,
            );
            resolved
        }
        LookupOutcome::UncacheableSkip => None,
    }
}

fn invalidate_direct_exec_path_in(cache_lock: &RwLock<DirectPathCache>, path: &Path) {
    let target = path.to_string_lossy().to_ascii_lowercase();
    cache_lock.write().invalidate_by_path(&target);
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
