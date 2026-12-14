//! Optional local IPC bridge allowing thin `agyrs` CLI commands to reuse a running
//! resident `agyrs` MCP session's warm `WorkspaceEngine` and `FileAstCache`.
//!
//! Security and lifecycle invariants:
//! - Pure Safe Rust (`unsafe_code = "forbid"`): Windows Named Pipe (`reject_remote_clients`).
//! - Opt-in only (`--ipc` or `AGYRS_SESSION_IPC=1`); CLI never spawns a daemon and never
//!   writes hidden files into user repositories.
//! - Bounded framing (`<= 4 MiB`), 128-bit random session token checked in constant time,
//!   `<= 50 ms` CLI connect+handshake budget with silent fallback to local execution.

pub mod client;
mod connection;
pub mod server;

pub use client::{connect_named_pipe, try_forward_tool};

use agyrs_core::paths::{
    canonicalize_best_effort, is_windows_unc_path, normalize_lexical, normalize_msys_path,
    rel_posix_under, resolve_checked_path, strip_windows_verbatim,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const INVALIDATE_PATHS_OP: &str = "InvalidatePaths";
pub const REGISTER_SESSION_OP: &str = "RegisterSession";
pub const IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CONCURRENT_IPC_CONNS: usize = 16;
pub const IPC_CONNECT_HANDSHAKE_TIMEOUT_MS: u64 = 50;
pub const IPC_SERVER_READ_TIMEOUT_SECS: u64 = 10;
pub const MAX_DISCOVERY_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_DISCOVERY_SCAN_FILES: usize = 64;
pub const MAX_DISCOVERY_DIR_ENTRIES: usize = 1024;
pub const STALE_DISCOVERY_GRACE_MS: u64 = 2_000;

pub type OwnedProcessAliveFn = fn(u32, u64, Option<u64>) -> bool;

type ProcessKey = (u32, u64);
struct HostProcesses {
    identify: fn(u32) -> Option<ProcessKey>,
    terminal_peer: fn(ProcessKey, ProcessKey) -> bool,
}
static HOST_PROCESS: std::sync::OnceLock<HostProcesses> = std::sync::OnceLock::new();

pub fn register_host_process_identity(
    identify: fn(u32) -> Option<ProcessKey>,
    terminal_peer: fn(ProcessKey, ProcessKey) -> bool,
) {
    let _ = HOST_PROCESS.set(HostProcesses {
        identify,
        terminal_peer,
    });
}

fn host_process(pid: u32) -> Option<ProcessKey> {
    (HOST_PROCESS.get()?.identify)(pid)
}

static OWNED_PROCESS_ALIVE_HOOK: std::sync::OnceLock<OwnedProcessAliveFn> =
    std::sync::OnceLock::new();

/// Registers the host platform's owned-process liveness check (`pid`, `created_at_ms`, `process_creation_100ns`).
pub fn register_owned_process_alive(checker: OwnedProcessAliveFn) {
    let _ = OWNED_PROCESS_ALIVE_HOOK.set(checker);
}

pub(crate) fn owned_process_alive_hook() -> Option<OwnedProcessAliveFn> {
    OWNED_PROCESS_ALIVE_HOOK.get().copied()
}

pub const ENV_SESSION_IPC: &str = "AGYRS_SESSION_IPC";
pub const ENV_NO_IPC: &str = "AGYRS_NO_IPC";
pub const ENV_IPC_ENDPOINT: &str = "AGYRS_IPC_ENDPOINT";
pub const ENV_IPC_TOKEN: &str = "AGYRS_IPC_TOKEN";
pub const ENV_IPC_DIR: &str = "AGYRS_IPC_DIR";

pub const IPC_FORWARDABLE_TOOLS: &[&str] = &[
    "batch_search",
    "apply_edits",
    "quick_outline",
    "analyze",
    "diff_impact",
    "dep_graph",
    "affected_tests",
    "symbol_refs",
    "repo_map",
    "pack_context",
    "read_slices",
    "checkpoint",
    "changes",
    "verify_delta",
    "rename_symbol",
    "inspect",
    "trace",
    "code_actions",
    "diagnostics",
    "semantic_refs",
    "lsp_status",
];

pub fn is_forwardable_tool(name: &str) -> bool {
    IPC_FORWARDABLE_TOOLS.contains(&name)
}

fn ipc_disabled_from_result(res: Result<Option<bool>, String>) -> bool {
    match res {
        Ok(Some(v)) => v,
        Ok(None) => false,
        Err(_) => true,
    }
}

pub fn ipc_disabled_by_env() -> bool {
    ipc_disabled_from_result(agyrs_core::env_flags::read_optional_env_bool(ENV_NO_IPC))
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Generates a 128-bit (32 lowercase hex chars) unpredictable session token using OS-seeded
/// `RandomState` entropy mixed through SHA-256 without spawning an OS thread or `unsafe` code.
pub fn generate_session_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);

    // `RandomState::new()` seeds thread-local SipHash keys from OS CSPRNG (`ProcessPrng` on
    // Windows) and advances state per call without spawning an OS thread.
    let s1 = RandomState::new();
    let s2 = RandomState::new();
    let mut h1 = s1.build_hasher();
    h1.write_u64(0x9E37_79B9_7F4A_7C15 ^ seq);
    let mut h2 = s2.build_hasher();
    h2.write_u64(0xBF58_476D_1CE4_E5B9 ^ seq.rotate_left(29));
    let entropy_a = h1.finish();
    let entropy_b = h2.finish();

    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mono_debug = Instant::now();
    let mut h3 = s1.build_hasher();
    std::hash::Hash::hash(&mono_debug, &mut h3);
    std::hash::Hash::hash(&std::thread::current().id(), &mut h3);
    let entropy_c = h3.finish();

    let local_addr = (&seq as *const u64) as usize;
    let mut seed = Vec::with_capacity(64);
    seed.extend_from_slice(&entropy_a.to_le_bytes());
    seed.extend_from_slice(&entropy_b.to_le_bytes());
    seed.extend_from_slice(&entropy_c.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    seed.extend_from_slice(&now_nanos.to_le_bytes());
    seed.extend_from_slice(&local_addr.to_le_bytes());

    agyrs_core::rev::sha256_hex(&seed)[..32].to_string()
}

/// Constant-time string comparison to avoid timing side-channels on session token checks.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn current_ipc_build_profile() -> &'static str {
    env!("AGYRS_BUILD_PROFILE")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDiscoveryRecord {
    pub version: u32,
    pub pid: u32,
    pub endpoint: String,
    pub token: String,
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub roots_verified: bool,
    /// Checkpoint workspace hashes reserved before a new root becomes routable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_scopes: Vec<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_creation_100ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_profile: Option<String>,
}

impl SessionDiscoveryRecord {
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).expect("SessionDiscoveryRecord serialization")
    }

    pub fn from_json_str(raw: &str) -> Option<Self> {
        let mut rec: Self = serde_json::from_str(raw).ok()?;
        if rec.version != IPC_PROTOCOL_VERSION
            || rec.endpoint.trim().is_empty()
            || rec.token.len() < 16
        {
            return None;
        }
        rec.roots.retain(|s| !s.is_empty());
        rec.build_profile = rec
            .build_profile
            .take()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        Some(rec)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DiscoveryIdentity {
    version: u32,
    pid: u32,
    endpoint: String,
    token: String,
    #[serde(default)]
    created_at_ms: u64,
    #[serde(default)]
    process_creation_100ns: Option<u64>,
}

impl DiscoveryIdentity {
    fn from_json_str(raw: &str) -> Option<Self> {
        let rec: Self = serde_json::from_str(raw).ok()?;
        if rec.version != IPC_PROTOCOL_VERSION
            || rec.endpoint.trim().is_empty()
            || rec.token.len() < 16
        {
            return None;
        }
        Some(rec)
    }
}

/// Lists bounded regular discovery `.json` files in `dir` matching any of `prefixes`,
/// sorted by filesystem modification time newest-first.
pub fn collect_discovery_files_newest_first(dir: &Path, prefixes: &[&str]) -> Vec<PathBuf> {
    if !is_safe_discovery_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dated = Vec::new();
    for entry in entries.flatten().take(MAX_DISCOVERY_DIR_ENTRIES) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || !prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_DISCOVERY_FILE_BYTES {
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        dated.push((modified, path));
    }
    dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    dated.into_iter().map(|(_, p)| p).collect()
}

/// Removes a stale discovery file only if past `STALE_DISCOVERY_GRACE_MS` and its
/// `(token, created_at_ms, endpoint)` still matches on disk.
/// Returns `true` if removed or already missing, `false` if still within grace or replaced.
pub fn reclaim_stale_discovery_file_if_unchanged(
    path: &Path,
    expected_token: &str,
    expected_created_at_ms: u64,
    expected_endpoint: &str,
    now_ms: u64,
) -> bool {
    if now_ms.saturating_sub(expected_created_at_ms) < STALE_DISCOVERY_GRACE_MS {
        return false;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return true;
    };
    let Some(current) = DiscoveryIdentity::from_json_str(&raw) else {
        return false;
    };
    if current.token == expected_token
        && current.created_at_ms == expected_created_at_ms
        && current.endpoint == expected_endpoint
    {
        let _ = fs::remove_file(path);
        return true;
    }
    false
}

/// Sweeps dead discovery files in `dir` matching `prefixes` whose owning process is reported dead
/// by `is_alive`, preserving `self_pid` and records still within `STALE_DISCOVERY_GRACE_MS`.
pub fn sweep_stale_discovery_files_with<F>(
    dir: &Path,
    prefixes: &[&str],
    self_pid: u32,
    now_ms: u64,
    is_alive: F,
) -> usize
where
    F: Fn(u32, u64, Option<u64>) -> bool,
{
    let mut reclaimed = 0usize;
    for path in collect_discovery_files_newest_first(dir, prefixes) {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(rec) = DiscoveryIdentity::from_json_str(&raw) else {
            continue;
        };
        if rec.pid == self_pid || is_alive(rec.pid, rec.created_at_ms, rec.process_creation_100ns) {
            continue;
        }
        if reclaim_stale_discovery_file_if_unchanged(
            &path,
            &rec.token,
            rec.created_at_ms,
            &rec.endpoint,
            now_ms,
        ) {
            reclaimed += 1;
        }
    }
    reclaimed
}

/// Resolves the private per-user runtime directory for IPC discovery files.
/// Never writes inside user project repositories.
pub fn resolve_ipc_runtime_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var(ENV_IPC_DIR) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }

    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let trimmed = local_app_data.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("agyrs").join("ipc"));
        }
    }
    Some(std::env::temp_dir().join("agyrs-ipc"))
}

pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to use symlinked IPC runtime directory",
        ));
    }
    fs::create_dir_all(dir)?;
    Ok(())
}

/// Validates that an IPC discovery directory is a real directory (not a symlink).
pub fn is_safe_discovery_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_dir()
}

/// Atomically writes a discovery JSON file.
pub(crate) fn write_discovery_file_atomic(
    path: &Path,
    record: &SessionDiscoveryRecord,
) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery file has no parent directory",
        ));
    };
    ensure_private_dir(parent)?;
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session"),
        now_unix_ms()
    );
    let tmp_path = parent.join(tmp_name);

    {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.flush()?;
    }

    match fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

/// Computes the best matching root component depth for pre-canonicalized `canon_cwd` against
/// `roots`, trying zero-syscall lexical matching first and reusing `canon_cache` across files.
pub(crate) fn match_root_specificity_canon(
    canon_cwd: &Path,
    roots: &[String],
    canon_cache: &mut HashMap<String, PathBuf>,
) -> Option<usize> {
    if roots.is_empty() {
        return None;
    }
    let mut best: Option<usize> = None;
    for raw_root in roots {
        let raw_path = Path::new(raw_root);
        let has_parent_dir = raw_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if !has_parent_dir {
            let lex_root = normalize_lexical(&strip_windows_verbatim(PathBuf::from(raw_root)));
            if rel_posix_under(&lex_root, canon_cwd).is_some() {
                let depth = lex_root.components().count();
                best = Some(best.map_or(depth, |cur| cur.max(depth)));
                continue;
            }
        }
        let canon_root = canon_cache
            .entry(raw_root.clone())
            .or_insert_with(|| canonicalize_best_effort(raw_path));
        if rel_posix_under(canon_root, canon_cwd).is_some() {
            let depth = canon_root.components().count();
            best = Some(best.map_or(depth, |cur| cur.max(depth)));
        }
    }
    best
}

/// Computes the best matching root component depth for `cwd` against `record.roots`.
/// Returns `None` if no advertised root contains `cwd`.
#[cfg(test)]
pub(crate) fn match_root_specificity(cwd: &Path, roots: &[String]) -> Option<usize> {
    let canon_cwd = canonicalize_best_effort(cwd);
    let mut cache = HashMap::new();
    match_root_specificity_canon(&canon_cwd, roots, &mut cache)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameReadError {
    TooLarge,
    Io,
    InvalidUtf8,
}

/// Buffered bounded NDJSON line reader enforcing `max_bytes` without unbounded allocation.
pub async fn read_bounded_ndjson_line_buf<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, FrameReadError> {
    let mut out = Vec::new();
    // One lookahead byte permits a terminating LF at the limit. Any other
    // extra byte ends this connection immediately, even if the peer stays open.
    let read = reader
        .take(max_bytes.saturating_add(1) as u64)
        .read_until(b'\n', &mut out)
        .await
        .map_err(|_| FrameReadError::Io)?;
    if read == 0 {
        return Ok(None);
    }
    if out.last() == Some(&b'\n') {
        out.pop();
    } else if out.len() > max_bytes {
        return Err(FrameReadError::TooLarge);
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    String::from_utf8(out)
        .map(Some)
        .map_err(|_| FrameReadError::InvalidUtf8)
}

pub async fn write_ndjson_value<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    if bytes.len() > MAX_IPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC frame exceeds 4 MiB limit",
        ));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

fn resolve_parent_traversal_canonical(norm_cwd: &Path, raw: &Path) -> Option<PathBuf> {
    let mut cur = if raw.is_absolute() {
        PathBuf::new()
    } else {
        norm_cwd.to_path_buf()
    };
    for comp in raw.components() {
        match comp {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                cur.push(comp.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => cur.push(seg),
            std::path::Component::ParentDir => {
                cur = canonicalize_best_effort(&cur);
                if !cur.pop() {
                    return None;
                }
            }
        }
    }
    Some(canonicalize_best_effort(&cur))
}

/// Validates `InvalidatePaths` targets against both lexical and canonical `cwd` boundaries.
pub(crate) fn extract_validated_invalidate_paths(
    cwd: &Path,
    raw: &[Value],
) -> Result<Vec<PathBuf>, &'static str> {
    let norm_cwd = normalize_lexical(&strip_windows_verbatim(cwd.to_path_buf()));
    let canon_cwd = canonicalize_best_effort(&norm_cwd);
    let mut paths = Vec::with_capacity(raw.len());
    for value in raw {
        let Some(raw_str) = value.as_str().filter(|s| !s.trim().is_empty()) else {
            return Err("Invalid path");
        };
        let stripped = strip_windows_verbatim(PathBuf::from(raw_str));
        let Ok(lex_path) = resolve_checked_path(&stripped.to_string_lossy(), &norm_cwd) else {
            return Err("Invalid path");
        };
        let has_parent = raw_str.split(['/', '\\']).any(|seg| seg == "..");
        let lex_rel = (!has_parent)
            .then(|| rel_posix_under(&norm_cwd, &lex_path))
            .flatten();
        if let Some(ref rel) = lex_rel {
            paths.push(lex_path.clone());
            if canon_cwd != norm_cwd {
                if !rel.is_empty() {
                    paths.push(normalize_lexical(&canon_cwd.join(rel)));
                }
                let canon_path = canonicalize_best_effort(&lex_path);
                if rel_posix_under(&canon_cwd, &canon_path).is_some() {
                    paths.push(canon_path);
                }
            }
            continue;
        }
        let canon_path = if has_parent {
            let stripped_str = stripped.to_string_lossy();
            let raw_norm = PathBuf::from(normalize_msys_path(&stripped_str).as_ref());
            if is_windows_unc_path(&raw_norm.to_string_lossy())
                && rel_posix_under(&norm_cwd, &raw_norm).is_none()
                && rel_posix_under(&canon_cwd, &raw_norm).is_none()
            {
                return Err("Path outside cwd");
            }
            resolve_parent_traversal_canonical(&norm_cwd, &raw_norm).ok_or("Path outside cwd")?
        } else {
            canonicalize_best_effort(&lex_path)
        };
        if rel_posix_under(&canon_cwd, &canon_path).is_none() {
            return Err("Path outside cwd");
        }
        paths.push(canon_path);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests;
