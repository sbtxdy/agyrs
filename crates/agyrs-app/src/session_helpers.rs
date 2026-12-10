//! Session configuration, hook policy sync, and hot-reload stdio framing helpers.

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};
use tokio_util::sync::CancellationToken;

const MAX_BOOTSTRAP_LINE_BYTES: usize = 256 * 1024;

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
    if roots.is_empty() {
        return;
    }
    let Some(data_dir) = agyrs_core::paths::resolve_plugin_data_dir() else {
        return;
    };
    let state_dir = data_dir.join("hook-state");
    for root in roots {
        if !root.is_dir() || !agyrs_core::paths::is_safe_private_storage_dir(&state_dir, root) {
            continue;
        }
        let ws_hash = agyrs_core::paths::short_path_hash(root);
        let cache_key = (state_dir.clone(), ws_hash.clone());
        if written_policy_hashes.lock().contains(&cache_key) {
            continue;
        }
        let mut dirs = Vec::new();
        for (lexical, canonical) in
            agyrs_edits::collect_read_only_dir_boundaries(root, read_only_dirs)
        {
            dirs.extend([lexical, canonical]);
        }
        dirs.sort_unstable();
        dirs.dedup();
        let created = agyrs_win32::win32::process_creation_time_100ns(std::process::id());
        if agyrs_mcp::publish_hook_policy(&state_dir, &ws_hash, dirs, created).is_ok() {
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

pub(crate) fn build_unified_capabilities(
    has_guides: bool,
    worker_mode: bool,
    shell_caps: Option<Value>,
) -> Value {
    let mut caps = if has_guides {
        json!({
            "tools": { "listChanged": worker_mode },
            "prompts": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        })
    } else {
        json!({ "tools": { "listChanged": worker_mode } })
    };
    if let Some(shell_map) = shell_caps.as_ref().and_then(Value::as_object)
        && let Some(obj) = caps.as_object_mut()
    {
        for (k, v) in shell_map {
            if k != "tools" {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    caps
}

pub(crate) fn observe_host_exit(
    skip_forwarder: bool,
) -> (
    Option<agyrs_win32::win32::ParentExitWatch>,
    CancellationToken,
) {
    let exit = CancellationToken::new();
    let signal = exit.clone();
    let watch = agyrs_win32::win32::watch_parent_exit(skip_forwarder, move || signal.cancel())
        .unwrap_or_else(|err| {
            eprintln!("Warning: unable to observe the MCP host process: {err}");
            None
        });
    (watch, exit)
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
            "MCP error -32602: Tool 'diff_impact' not found; moved to CLI: run 'agyrs diff-impact --base HEAD' (or '--base main...WORKTREE') (or MCP `analyze` with action 'diff_impact')."
                .to_string()
        }
        "dep_graph" => {
            "MCP error -32602: Tool 'dep_graph' not found; moved to CLI: run 'agyrs dep-graph <PATHS...> --direction both' (or MCP `analyze` with action 'dep_graph')."
                .to_string()
        }
        "affected_tests" => {
            "MCP error -32602: Tool 'affected_tests' not found; moved to CLI: run 'agyrs affected-tests --base HEAD' (or '<PATHS...>') (or MCP `analyze` with action 'affected_tests')."
                .to_string()
        }
        "symbol_refs" | "refs" => {
            "MCP error -32602: Tool 'symbol_refs' not found; moved to CLI: run 'agyrs refs <SYMBOL>' (or MCP `analyze` with action 'symbol_refs')."
                .to_string()
        }
        "repo_map" => {
            "MCP error -32602: Tool 'repo_map' not found; moved to CLI: run 'agyrs repo-map' (or MCP `analyze` with action 'repo_map')."
                .to_string()
        }
        "pack_context" | "pack" => {
            "MCP error -32602: Tool 'pack_context' not found; moved to CLI: run 'agyrs pack <PATHS...>' (or MCP `analyze` with action 'pack_context')."
                .to_string()
        }
        "diagnostics" => {
            "MCP error -32602: Tool 'diagnostics' not found; moved to CLI: run 'agyrs diagnostics <PATHS...>' (or MCP `analyze` with action 'diagnostics')."
                .to_string()
        }
        "semantic_refs" => {
            "MCP error -32602: Tool 'semantic_refs' not found; moved to CLI: run 'agyrs semantic-refs <PATH> [SYMBOL]' (or MCP `analyze` with action 'semantic_refs')."
                .to_string()
        }
        "lsp" | "lsp_status" => {
            "MCP error -32602: Tool 'lsp_status' not found; moved to CLI: run 'agyrs lsp status'."
                .to_string()
        }
        _ => format!("MCP error -32602: Tool {name} not found"),
    }
}

pub(crate) fn resolve_ambiguous_roots_guard(
    tool_name: &str,
    args: &Map<String, Value>,
    ambiguous_roots: &[PathBuf],
    plugin_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if ambiguous_roots.is_empty() {
        return Ok(None);
    }
    let cwd_missing_or_blank = match args.get("cwd") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                true
            } else {
                let is_home =
                    trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\");
                if agyrs_core::paths::is_full_abs_path(trimmed) || is_home {
                    return Ok(None);
                }
                false
            }
        }
        Some(_) => false,
    };
    let err_msg = || {
        let roots_display = ambiguous_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Error: multiple workspaces are active on this shared MCP server ({roots_display}); pass an explicit absolute 'cwd'."
        )
    };
    if !cwd_missing_or_blank {
        return Err(err_msg());
    }
    let Some(inferred) = agyrs_mcp::infer_tool_cwd_from_abs_targets(tool_name, args, plugin_root)
    else {
        return Err(err_msg());
    };
    let canon_inferred = agyrs_core::paths::canonicalize_best_effort(&inferred);
    if let Some(matched) = ambiguous_roots
        .iter()
        .filter(|r| {
            agyrs_core::paths::rel_posix_under(
                &agyrs_core::paths::canonicalize_best_effort(r),
                &canon_inferred,
            )
            .is_some()
        })
        .max_by_key(|r| {
            agyrs_core::paths::canonicalize_best_effort(r)
                .components()
                .count()
        })
    {
        return Ok(Some(matched.clone()));
    }
    let spanned_roots = ambiguous_roots
        .iter()
        .filter(|r| {
            agyrs_core::paths::rel_posix_under(
                &canon_inferred,
                &agyrs_core::paths::canonicalize_best_effort(r),
            )
            .is_some()
        })
        .count();
    if spanned_roots >= 2 {
        return Err(err_msg());
    }
    Ok(Some(inferred))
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
    on_ambiguous_roots: Box<dyn FnMut(Vec<PathBuf>) + Send>,
    intercepting: bool,
    line_buf: Vec<u8>,
    line_pos: usize,
}

impl<R> WorkerRestoreReader<R> {
    pub(crate) fn new(
        inner: R,
        intercepting: bool,
        on_default_root: impl FnMut(PathBuf) + Send + 'static,
        on_ambiguous_roots: impl FnMut(Vec<PathBuf>) + Send + 'static,
    ) -> Self {
        Self {
            inner,
            on_default_root: Box::new(on_default_root),
            on_ambiguous_roots: Box::new(on_ambiguous_roots),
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
            let ambiguous: Vec<PathBuf> = val
                .pointer("/params/ambiguous_session_roots")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            if !ambiguous.is_empty() {
                (self.on_ambiguous_roots)(ambiguous);
            } else if let Some(root_str) = val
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn format_unknown_tool_error_covers_all_8_analyze_actions_and_cli_only_tools() {
        for (raw, expected_cli, expected_action) in [
            ("diff_impact", "agyrs diff-impact", "diff_impact"),
            (
                "agyrs_agyrs_diff-impact",
                "agyrs diff-impact",
                "diff_impact",
            ),
            ("dep_graph", "agyrs dep-graph", "dep_graph"),
            ("affected_tests", "agyrs affected-tests", "affected_tests"),
            ("symbol_refs", "agyrs refs", "symbol_refs"),
            ("refs", "agyrs refs", "symbol_refs"),
            ("repo_map", "agyrs repo-map", "repo_map"),
            ("pack_context", "agyrs pack", "pack_context"),
            ("pack", "agyrs pack", "pack_context"),
            ("diagnostics", "agyrs diagnostics <PATHS...>", "diagnostics"),
            (
                "agyrs_agyrs_diagnostics",
                "agyrs diagnostics <PATHS...>",
                "diagnostics",
            ),
            (
                "semantic_refs",
                "agyrs semantic-refs <PATH> [SYMBOL]",
                "semantic_refs",
            ),
            (
                "semantic-refs",
                "agyrs semantic-refs <PATH> [SYMBOL]",
                "semantic_refs",
            ),
        ] {
            let msg = format_unknown_tool_error(raw);
            assert!(msg.contains("moved to CLI"), "{raw}: {msg}");
            assert!(msg.contains(expected_cli), "{raw}: {msg}");
            assert!(
                msg.contains(&format!(
                    "(or MCP `analyze` with action '{expected_action}')"
                )),
                "{raw}: {msg}"
            );
        }

        for (raw, expected_cli) in [
            ("lsp", "agyrs lsp status"),
            ("lsp_status", "agyrs lsp status"),
            ("agyrs_agyrs_lsp-status", "agyrs lsp status"),
            ("doctor", "agyrs doctor --json"),
            ("port_listeners", "agyrs port-listeners <PORT> --json"),
            ("file_locks", "agyrs file-locks <PATH> --json"),
        ] {
            let msg = format_unknown_tool_error(raw);
            assert!(msg.contains("moved to CLI"), "{raw}: {msg}");
            assert!(msg.contains(expected_cli), "{raw}: {msg}");
            assert!(!msg.contains("MCP `analyze`"), "{raw}: {msg}");
        }

        let fallback = format_unknown_tool_error("totally_unknown_tool");
        assert_eq!(
            fallback,
            "MCP error -32602: Tool totally_unknown_tool not found"
        );
    }

    #[tokio::test]
    async fn worker_restore_reader_parses_ambiguous_and_single_default_roots() {
        let amb_line = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "agyrs/restoreRoots",
            "params": {
                "workspace_roots": [],
                "active_roots": [],
                "ambiguous_session_roots": ["D:\\repo-a", "D:\\repo-b"]
            }
        });
        let single_line = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "agyrs/restoreRoots",
            "params": {
                "workspace_roots": [],
                "active_roots": [],
                "session_default_root": "D:\\single"
            }
        });

        let amb_bytes = format!("{amb_line}\n").into_bytes();
        let got_default_1 = Arc::new(Mutex::new(Vec::new()));
        let got_amb_1 = Arc::new(Mutex::new(Vec::new()));
        let d1 = Arc::clone(&got_default_1);
        let a1 = Arc::clone(&got_amb_1);
        let mut r1 = WorkerRestoreReader::new(
            BufReader::new(std::io::Cursor::new(amb_bytes)),
            true,
            move |p| d1.lock().push(p),
            move |v| a1.lock().push(v),
        );
        let mut out = String::new();
        r1.read_line(&mut out).await.expect("read amb line");
        assert!(got_default_1.lock().is_empty());
        assert_eq!(
            *got_amb_1.lock(),
            vec![vec![
                PathBuf::from(r"D:\repo-a"),
                PathBuf::from(r"D:\repo-b")
            ]]
        );

        let single_bytes = format!("{single_line}\n").into_bytes();
        let got_default_2 = Arc::new(Mutex::new(Vec::new()));
        let got_amb_2 = Arc::new(Mutex::new(Vec::new()));
        let d2 = Arc::clone(&got_default_2);
        let a2 = Arc::clone(&got_amb_2);
        let mut r2 = WorkerRestoreReader::new(
            BufReader::new(std::io::Cursor::new(single_bytes)),
            true,
            move |p| d2.lock().push(p),
            move |v| a2.lock().push(v),
        );
        out.clear();
        r2.read_line(&mut out).await.expect("read single line");
        assert_eq!(*got_default_2.lock(), vec![PathBuf::from(r"D:\single")]);
        assert!(got_amb_2.lock().is_empty());
    }
}
