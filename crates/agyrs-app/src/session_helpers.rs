//! Session configuration, hook policy sync, and hot-reload stdio framing helpers.

use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

const MAX_BOOTSTRAP_LINE_BYTES: usize = 256 * 1024;
static POLICY_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn build_execution_config(
    reachable_exits: agyrs_shell::shared::tools::ReachableExits,
    read_only_dirs: &[PathBuf],
) -> Option<agyrs_shell::session::ExecutionServiceConfig> {
    #[cfg(test)]
    {
        let jobs = Arc::new(agyrs_shell::jobs::JobRegistry::with_limits(
            agyrs_shell::jobs::RegistryLimits {
                audit_target: agyrs_shell::jobs::AuditTarget::Disabled,
                reachable_exits,
                ..agyrs_shell::jobs::RegistryLimits::default()
            },
        ));
        Some(agyrs_shell::session::ExecutionServiceConfig {
            jobs,
            audit_target: agyrs_shell::jobs::AuditTarget::Disabled,
            reachable_exits: Some(reachable_exits),
            read_only_dirs: read_only_dirs.to_vec(),
            ..agyrs_shell::session::ExecutionServiceConfig::default()
        })
    }
    #[cfg(not(test))]
    {
        if read_only_dirs.is_empty() {
            return None;
        }
        let jobs = Arc::new(agyrs_shell::jobs::JobRegistry::with_limits(
            agyrs_shell::jobs::RegistryLimits {
                reachable_exits,
                ..agyrs_shell::jobs::RegistryLimits::default()
            },
        ));
        let audit_target = jobs.limits().audit_target.clone();
        Some(agyrs_shell::session::ExecutionServiceConfig {
            jobs,
            audit_target,
            reachable_exits: Some(reachable_exits),
            read_only_dirs: read_only_dirs.to_vec(),
            ..agyrs_shell::session::ExecutionServiceConfig::default()
        })
    }
}

pub(crate) fn sync_hook_policy_for_roots(
    roots: &[PathBuf],
    read_only_dirs: &[PathBuf],
    written_policy_hashes: &Mutex<HashSet<(PathBuf, String)>>,
) {
    if roots.is_empty() || read_only_dirs.is_empty() {
        return;
    }
    let Some(data_dir) = agyrs_core::paths::resolve_plugin_data_dir() else {
        return;
    };
    let state_dir = data_dir.join("hook-state");
    let dirs: Vec<String> = read_only_dirs
        .iter()
        .map(|d| {
            agyrs_core::paths::canonicalize_best_effort(d)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let Ok(bytes) = serde_json::to_vec(&dirs) else {
        return;
    };
    for root in roots {
        if !root.is_dir() || !agyrs_core::paths::is_safe_private_storage_dir(&state_dir, root) {
            continue;
        }
        let ws_hash = agyrs_core::paths::short_path_hash(root);
        let cache_key = (state_dir.clone(), ws_hash.clone());
        if written_policy_hashes.lock().contains(&cache_key) {
            continue;
        }
        let policy_path = state_dir.join(format!("policy-{ws_hash}.json"));
        if write_bytes_atomic(&policy_path, &bytes).is_ok() {
            written_policy_hashes.lock().insert(cache_key);
        }
    }
}

pub(crate) fn dedup_root_strings<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in paths {
        let s = path.to_string_lossy();
        if s.is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&s)) {
            out.push(s.into_owned());
        }
    }
    out
}

pub(crate) fn format_unknown_tool_error(name: &str) -> String {
    let bare = name.strip_prefix("agyrs_agyrs_").unwrap_or(name);
    let normalized = bare.replace('-', "_");
    match normalized.as_str() {
        "doctor" => {
            "MCP error -32602: Tool 'doctor' not found; moved to CLI: run 'agyrs doctor --json'."
                .to_string()
        }
        "port_listeners" => {
            "MCP error -32602: Tool 'port_listeners' not found; moved to CLI: run 'agyrs port-listeners <PORT> --json'."
                .to_string()
        }
        "file_locks" => {
            "MCP error -32602: Tool 'file_locks' not found; moved to CLI: run 'agyrs file-locks <PATH> --json'."
                .to_string()
        }
        "diff_impact" => {
            "MCP error -32602: Tool 'diff_impact' not found; moved to CLI: run 'agyrs diff-impact --base HEAD' (or '--base main...WORKTREE')."
                .to_string()
        }
        "dep_graph" => {
            "MCP error -32602: Tool 'dep_graph' not found; moved to CLI: run 'agyrs dep-graph <PATHS...> --direction both'."
                .to_string()
        }
        "affected_tests" => {
            "MCP error -32602: Tool 'affected_tests' not found; moved to CLI: run 'agyrs affected-tests --base HEAD' (or '<PATHS...>')."
                .to_string()
        }
        "symbol_refs" | "refs" => {
            "MCP error -32602: Tool 'symbol_refs' not found; moved to CLI: run 'agyrs refs <SYMBOL>'."
                .to_string()
        }
        "repo_map" => {
            "MCP error -32602: Tool 'repo_map' not found; moved to CLI: run 'agyrs repo-map'."
                .to_string()
        }
        "pack_context" | "pack" => {
            "MCP error -32602: Tool 'pack_context' not found; moved to CLI: run 'agyrs pack <PATHS...>/'."
                .replace("/'.", "'.")
        }
        _ => format!("MCP error -32602: Tool {name} not found"),
    }
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "policy path missing parent directory",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hook state dir must be a real directory",
        ));
    }
    let seq = POLICY_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("policy");
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        let mut file = opts.open(&tmp_path)?;
        std::io::Write::write_all(&mut file, bytes)?;
        std::io::Write::flush(&mut file)?;
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < bytes.len() && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    &bytes[start..]
}

fn trim_ascii_bytes(bytes: &[u8]) -> &[u8] {
    let bytes = trim_ascii_start(bytes);
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[..end]
}

pub(crate) struct WorkerRestoreReader<R> {
    inner: R,
    on_default_root: Box<dyn FnMut(PathBuf) + Send>,
    intercepting: bool,
    line_buf: Vec<u8>,
    line_pos: usize,
}

impl<R> WorkerRestoreReader<R> {
    pub(crate) fn new(
        inner: R,
        intercepting: bool,
        on_default_root: impl FnMut(PathBuf) + Send + 'static,
    ) -> Self {
        Self {
            inner,
            on_default_root: Box::new(on_default_root),
            intercepting,
            line_buf: Vec::new(),
            line_pos: 0,
        }
    }

    fn inspect_completed_line(&mut self) {
        let without_bom = self
            .line_buf
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(&self.line_buf);
        let trimmed = trim_ascii_bytes(without_bom);
        if trimmed.is_empty() {
            return;
        }
        let Ok(val) = serde_json::from_slice::<Value>(trimmed) else {
            self.intercepting = false;
            return;
        };
        let method = val.get("method").and_then(Value::as_str);
        if method == Some("agyrs/restoreRoots") {
            if let Some(root_str) = val
                .pointer("/params/session_default_root")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                (self.on_default_root)(PathBuf::from(root_str));
            }
            self.intercepting = false;
            return;
        }
        if !matches!(
            method,
            Some("initialize" | "server/discover" | "notifications/initialized" | "ping")
        ) {
            self.intercepting = false;
        }
    }
}

impl<R: AsyncBufRead + Unpin> AsyncRead for WorkerRestoreReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if me.line_pos < me.line_buf.len() {
            let rem = &me.line_buf[me.line_pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            me.line_pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut me.inner).poll_read(cx, buf)
    }
}

impl<R: AsyncBufRead + Unpin> AsyncBufRead for WorkerRestoreReader<R> {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        let me = self.get_mut();
        if me.line_pos < me.line_buf.len() {
            return Poll::Ready(Ok(&me.line_buf[me.line_pos..]));
        }
        me.line_buf.clear();
        me.line_pos = 0;
        if !me.intercepting {
            return Pin::new(&mut me.inner).poll_fill_buf(cx);
        }
        loop {
            let chunk = ready!(Pin::new(&mut me.inner).poll_fill_buf(cx))?;
            if chunk.is_empty() {
                me.intercepting = false;
                return Poll::Ready(Ok(&me.line_buf[me.line_pos..]));
            }
            let nl = chunk.iter().position(|&b| b == b'\n');
            let take_len = nl.map_or(chunk.len(), |i| i + 1);
            let avail = MAX_BOOTSTRAP_LINE_BYTES.saturating_sub(me.line_buf.len());
            let copy_len = take_len.min(avail);
            me.line_buf.extend_from_slice(&chunk[..copy_len]);
            Pin::new(&mut me.inner).consume(copy_len);
            let pending_bom_prefix =
                me.line_buf.len() < 3 && b"\xef\xbb\xbf".starts_with(&me.line_buf);
            if !pending_bom_prefix {
                let after_bom = me
                    .line_buf
                    .strip_prefix(b"\xef\xbb\xbf")
                    .unwrap_or(&me.line_buf);
                if let Some(first) = trim_ascii_start(after_bom).first().copied()
                    && first != b'{'
                {
                    me.intercepting = false;
                    return Poll::Ready(Ok(&me.line_buf[me.line_pos..]));
                }
            }
            if nl.is_some() && copy_len == take_len {
                me.inspect_completed_line();
                return Poll::Ready(Ok(&me.line_buf[me.line_pos..]));
            }
            if me.line_buf.len() >= MAX_BOOTSTRAP_LINE_BYTES {
                me.intercepting = false;
                return Poll::Ready(Ok(&me.line_buf[me.line_pos..]));
            }
        }
    }

    fn consume(self: Pin<&mut Self>, amt: usize) {
        let me = self.get_mut();
        if me.line_pos < me.line_buf.len() {
            me.line_pos = (me.line_pos + amt).min(me.line_buf.len());
        } else {
            Pin::new(&mut me.inner).consume(amt);
        }
    }
}
