//! Safe async subprocess execution with timeout, output capping, and Windows Git Bash lookup.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub use crate::process_win_env::{
    BASH_SETTINGS, bash_override, find_windows_git_bash, is_wsl_bash_shim_path,
    missing_windows_path_entries, normalize_windows_path_dir_key, windows_git_bash_path_env,
    windows_refreshed_path_env,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Human-readable description for well-known fatal POSIX / Windows crash exit codes.
pub fn describe_fatal_exit_code(exit_code: Option<i32>) -> Option<&'static str> {
    match exit_code {
        Some(137) => Some("exit 137 / SIGKILL - possible OOM"),
        Some(139) => Some("exit 139 / SIGSEGV - segmentation fault"),
        Some(134) => Some("exit 134 / SIGABRT - process aborted"),
        Some(-1_073_741_819) => Some("exit 0xC0000005 / STATUS_ACCESS_VIOLATION"),
        Some(-1_073_741_571) => Some("exit 0xC00000FD / STATUS_STACK_OVERFLOW"),
        Some(-1_073_740_791) => Some("exit 0xC0000409 / STATUS_STACK_BUFFER_OVERRUN"),
        Some(-1_073_741_502) => {
            Some("exit 0xC0000142 / STATUS_DLL_INIT_FAILED - DLL or MSYS initialization failed")
        }
        _ => None,
    }
}

fn configure_command_platform(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Bounded head + circular ring-tail byte buffer so large build/test logs keep both
/// initial setup context and the trailing root-cause failure lines within `max_bytes`.
#[derive(Debug)]
struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_cap: usize,
    tail_cap: usize,
    dropped_bytes: usize,
}

impl HeadTailBuffer {
    fn new(max_bytes: usize) -> Self {
        let head_cap = if max_bytes >= 4 {
            max_bytes / 4
        } else {
            max_bytes
        };
        let tail_cap = max_bytes.saturating_sub(head_cap);
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            head_cap,
            tail_cap,
            dropped_bytes: 0,
        }
    }

    fn push(&mut self, mut chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.head.len() < self.head_cap {
            let take = (self.head_cap - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        if chunk.is_empty() {
            return;
        }
        if self.tail_cap == 0 {
            self.dropped_bytes = self.dropped_bytes.saturating_add(chunk.len());
            return;
        }
        if chunk.len() >= self.tail_cap {
            let skip = chunk.len() - self.tail_cap;
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(self.tail.len())
                .saturating_add(skip);
            self.tail.clear();
            self.tail.extend(&chunk[skip..]);
            return;
        }
        let overflow = (self.tail.len() + chunk.len()).saturating_sub(self.tail_cap);
        if overflow > 0 {
            self.tail.drain(..overflow);
            self.dropped_bytes = self.dropped_bytes.saturating_add(overflow);
        }
        self.tail.extend(chunk);
    }

    fn into_string(self) -> String {
        self.into_capture().0
    }

    /// Position of the gap in the decoded text, before the inserted notice.
    fn into_capture(mut self) -> (String, Option<usize>) {
        if self.dropped_bytes == 0 {
            self.head.reserve(self.tail.len());
            let (a, b) = self.tail.as_slices();
            self.head.extend_from_slice(a);
            self.head.extend_from_slice(b);
            return (decode_process_bytes(self.head), None);
        }
        let head_str = decode_process_segment(&self.head, false, true);
        let tail_bytes: Vec<u8> = self.tail.into_iter().collect();
        let tail_str = decode_process_segment(&tail_bytes, true, false);
        let text = format!(
            "{head_str}\n...[truncated {} bytes]...\n{tail_str}",
            self.dropped_bytes
        );
        (text, Some(head_str.len()))
    }
}

fn trim_utf8_cut_edges(raw: &[u8], trim_start: bool, trim_end: bool) -> &[u8] {
    let mut start = 0usize;
    if trim_start {
        let limit = raw.len().min(3);
        while start < limit && (raw[start] & 0xC0) == 0x80 {
            start += 1;
        }
    }
    let slice = &raw[start..];
    if !trim_end || slice.is_empty() {
        return slice;
    }
    let mut check_from = slice.len().saturating_sub(4);
    // Advance past up to 3 UTF-8 continuation bytes so we start checking at a valid character
    // lead byte; otherwise a complete multibyte char right before an incomplete trailing sequence
    // reports `error_len() == Some(1)` instead of `None` and prevents trimming.
    let mut skipped = 0usize;
    while check_from < slice.len() && skipped < 3 && (slice[check_from] & 0xC0) == 0x80 {
        check_from += 1;
        skipped += 1;
    }
    match std::str::from_utf8(&slice[check_from..]) {
        Ok(_) => slice,
        Err(err) if err.error_len().is_none() => &slice[..check_from + err.valid_up_to()],
        Err(_) => slice,
    }
}

fn decode_gb18030_strict_with_seam(raw: &[u8], trim_start: bool, trim_end: bool) -> Option<String> {
    if let Some(cow) = encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(raw)
    {
        return Some(cow.into_owned());
    }
    let max_start = if trim_start { raw.len().min(3) } else { 0 };
    let max_end = if trim_end { raw.len().min(3) } else { 0 };
    for s in 0..=max_start {
        for e in 0..=max_end {
            if (s == 0 && e == 0) || s + e >= raw.len() {
                continue;
            }
            if let Some(cow) = encoding_rs::GB18030
                .decode_without_bom_handling_and_without_replacement(&raw[s..raw.len() - e])
            {
                return Some(cow.into_owned());
            }
        }
    }
    None
}

fn decode_process_bytes(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => {
            let raw = err.into_bytes();
            decode_gb18030_strict_with_seam(&raw, false, false)
                .unwrap_or_else(|| String::from_utf8_lossy(&raw).into_owned())
        }
    }
}

/// Decode a captured stream or a head/tail fragment, tolerating a cut codepoint at a seam.
pub fn decode_process_segment(raw: &[u8], trim_start: bool, trim_end: bool) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let trimmed = trim_utf8_cut_edges(raw, trim_start, trim_end);
    if let Ok(s) = std::str::from_utf8(trimmed) {
        return s.to_string();
    }
    decode_gb18030_strict_with_seam(raw, trim_start, trim_end)
        .unwrap_or_else(|| String::from_utf8_lossy(trimmed).into_owned())
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RawExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

trait ByteSink: Default + Send + 'static {
    fn push_bytes(&mut self, chunk: &[u8]);
}

impl Default for HeadTailBuffer {
    fn default() -> Self {
        Self::new(0)
    }
}

impl ByteSink for HeadTailBuffer {
    fn push_bytes(&mut self, chunk: &[u8]) {
        self.push(chunk);
    }
}

#[derive(Default)]
struct CappedVec {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl CappedVec {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes,
        }
    }
}

impl ByteSink for CappedVec {
    fn push_bytes(&mut self, chunk: &[u8]) {
        if self.bytes.len() < self.max_bytes {
            let keep = (self.max_bytes - self.bytes.len()).min(chunk.len());
            self.bytes.extend_from_slice(&chunk[..keep]);
        }
    }
}

async fn read_into_sink<R: AsyncReadExt + Unpin, S: ByteSink>(mut reader: R, sink: Arc<Mutex<S>>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => sink.lock().push_bytes(&buf[..n]),
        }
    }
}

async fn kill_process_tree(pid: Option<u32>) {
    if let Some(pid) = pid {
        let mut tk = Command::new("taskkill");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_command_platform(&mut tk);
        if let Ok(mut tk_child) = tk.spawn() {
            let _ = tokio::time::timeout(Duration::from_millis(2000), tk_child.wait()).await;
        }
    }
}

struct CapturedChild<S> {
    exit_code: Option<i32>,
    stdout: S,
    stderr: S,
    timed_out: bool,
    error: Option<String>,
}

async fn run_binary_with_sinks<S: ByteSink>(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    stdout_sink: S,
    stderr_sink: S,
    extra_env: &[(&str, &str)],
) -> CapturedChild<S> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_command_platform(&mut cmd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CapturedChild {
                exit_code: None,
                stdout: S::default(),
                stderr: S::default(),
                timed_out: false,
                error: Some(e.to_string()),
            };
        }
    };
    let child_pid = child.id();

    let stdout_buf = Arc::new(Mutex::new(stdout_sink));
    let stderr_buf = Arc::new(Mutex::new(stderr_sink));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let mut stdout_task = tokio::spawn({
        let sink = Arc::clone(&stdout_buf);
        async move {
            if let Some(p) = stdout_pipe {
                read_into_sink(p, sink).await;
            }
        }
    });
    let mut stderr_task = tokio::spawn({
        let sink = Arc::clone(&stderr_buf);
        async move {
            if let Some(p) = stderr_pipe {
                read_into_sink(p, sink).await;
            }
        }
    });

    let wait_res =
        tokio::time::timeout(Duration::from_millis(timeout_ms.max(50)), child.wait()).await;
    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(e)) => {
            stdout_task.abort();
            stderr_task.abort();
            return CapturedChild {
                exit_code: None,
                stdout: S::default(),
                stderr: S::default(),
                timed_out: false,
                error: Some(e.to_string()),
            };
        }
        Err(_) => {
            if child.try_wait().ok().flatten().is_none() {
                kill_process_tree(child_pid).await;
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            }
            (None, true)
        }
    };

    // Drain stdout and stderr concurrently under a single bounded window so an orphaned
    // grandchild keeping stdio handles open can never deadlock the tool call.
    let drain_window = if timed_out {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(400)
    };
    if tokio::time::timeout(drain_window, async {
        let _ = tokio::join!(&mut stdout_task, &mut stderr_task);
    })
    .await
    .is_err()
    {
        if !stdout_task.is_finished() {
            stdout_task.abort();
        }
        if !stderr_task.is_finished() {
            stderr_task.abort();
        }
    }

    let stdout = std::mem::take(&mut *stdout_buf.lock());
    let stderr = std::mem::take(&mut *stderr_buf.lock());
    CapturedChild {
        exit_code,
        stdout,
        stderr,
        timed_out,
        error: None,
    }
}

pub async fn exec_binary_raw_async(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    extra_env: &[(&str, &str)],
) -> RawExecOutput {
    let cap = run_binary_with_sinks(
        program,
        args,
        cwd,
        timeout_ms,
        CappedVec::new(max_stdout_bytes),
        CappedVec::new(max_stderr_bytes),
        extra_env,
    )
    .await;
    RawExecOutput {
        exit_code: cap.exit_code,
        stdout: cap.stdout.bytes,
        stderr: String::from_utf8_lossy(&cap.stderr.bytes).into_owned(),
        timed_out: cap.timed_out,
        error: cap.error,
    }
}

pub async fn exec_binary_async(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    max_output_bytes: usize,
    extra_env: &[(&str, &str)],
) -> ExecOutput {
    exec_binary_capture(program, args, cwd, timeout_ms, max_output_bytes, extra_env)
        .await
        .0
}

pub(crate) async fn exec_binary_capture(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    max_output_bytes: usize,
    extra_env: &[(&str, &str)],
) -> (ExecOutput, Option<usize>) {
    let cap = run_binary_with_sinks(
        program,
        args,
        cwd,
        timeout_ms,
        HeadTailBuffer::new(max_output_bytes),
        HeadTailBuffer::new(max_output_bytes),
        extra_env,
    )
    .await;
    let (stdout, gap) = cap.stdout.into_capture();
    let output = ExecOutput {
        exit_code: cap.exit_code,
        stdout,
        stderr: cap.stderr.into_string(),
        timed_out: cap.timed_out,
        error: cap.error,
    };
    (output, gap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_process_tree_and_does_not_deadlock_on_inherited_stdout() {
        let dir = std::env::temp_dir();
        let mut extra_path: Option<String> = None;
        let (prog, args): (String, Vec<String>) = if let Some(bash) = find_windows_git_bash() {
            extra_path = windows_git_bash_path_env(&bash);
            (
                bash.to_string_lossy().into_owned(),
                vec![
                    "-c".to_string(),
                    "--".to_string(),
                    "echo before_sleep; sleep 10 & wait".to_string(),
                ],
            )
        } else {
            (
                "cmd.exe".to_string(),
                vec![
                    "/c".to_string(),
                    "echo before_sleep & ping -n 20 127.0.0.1 >nul".to_string(),
                ],
            )
        };

        let mut env_pairs: Vec<(&str, &str)> = Vec::new();
        if let Some(ref p) = extra_path {
            env_pairs.push(("PATH", p.as_str()));
        }

        let started = std::time::Instant::now();
        let out = exec_binary_async(&prog, &args, &dir, 300, 64 * 1024, &env_pairs).await;
        let elapsed = started.elapsed();
        assert!(out.timed_out, "expected command to time out");
        assert!(
            elapsed < Duration::from_secs(5),
            "process timeout must not hang waiting on grandchild pipe EOF (took {elapsed:?})"
        );
    }

    #[test]
    fn head_tail_buffer_preserves_head_and_true_tail_and_decodes_gb18030() {
        // 1. Exact passthrough when within max_bytes.
        let mut exact = HeadTailBuffer::new(64);
        exact.push(b"hello world\n");
        assert_eq!(exact.into_string(), "hello world\n");

        // 2. Overflow keeps head + true trailing error lines + dropped byte count.
        let mut capped = HeadTailBuffer::new(120);
        capped.push(b"HEAD_SETUP_OK\n");
        for i in 0..50 {
            capped.push(format!("   Compiling noise-crate-{i:02} v0.1.0\n").as_bytes());
        }
        capped.push(b"error[E0425]: TAIL_ROOT_CAUSE\n");
        let rendered = capped.into_string();
        assert!(
            rendered.contains("HEAD_SETUP_OK"),
            "missing head: {rendered}"
        );
        assert!(
            rendered.contains("TAIL_ROOT_CAUSE"),
            "missing true tail error: {rendered}"
        );
        assert!(
            rendered.contains("...[truncated "),
            "missing truncation marker: {rendered}"
        );

        // 3. UTF-8 multibyte character split right across truncation cut stays UTF-8 (never
        // mis-decoded as GB18030 mojibake).
        let mut utf8_cut = HeadTailBuffer::new(20);
        let repeated = "中文测试行\n".repeat(10);
        utf8_cut.push(repeated.as_bytes());
        let utf8_rendered = utf8_cut.into_string();
        assert!(
            !utf8_rendered.contains('\u{FFFD}'),
            "split UTF-8 seam should trim cleanly without replacement chars: {utf8_rendered}"
        );
        assert!(
            utf8_rendered.starts_with("中\n...[truncated "),
            "head split mid-UTF-8 after 3-byte char must preserve UTF-8 '中', got: {utf8_rendered:?}"
        );
        assert!(utf8_rendered.contains("测试行"), "{utf8_rendered:?}");

        // 4-byte emoji split across head cap (28 / 4 = 7 bytes: 4-byte 🚀 + 3 bytes of 🔥).
        let mut emoji_cut = HeadTailBuffer::new(28);
        let emojis = "🚀🔥✨\n".repeat(10);
        emoji_cut.push(emojis.as_bytes());
        let emoji_rendered = emoji_cut.into_string();
        assert!(
            emoji_rendered.starts_with("🚀\n...[truncated "),
            "head split mid-emoji must preserve leading 🚀, got: {emoji_rendered:?}"
        );
        assert!(emoji_rendered.contains("🔥✨"), "{emoji_rendered:?}");

        // 4. Valid GB18030 output decodes cleanly to Chinese text without mojibake.
        let (gb_bytes, _, _) = encoding_rs::GB18030.encode("编译失败：找不到符号\n");
        let mut gb_buf = HeadTailBuffer::new(1024);
        gb_buf.push(&gb_bytes);
        assert_eq!(gb_buf.into_string(), "编译失败：找不到符号\n");
    }

    #[tokio::test]
    async fn exec_binary_async_preserves_trailing_error_under_small_cap_and_decodes_gb18030() {
        let dir = std::env::temp_dir();
        let Some(bash) = find_windows_git_bash() else {
            if crate::env_flags::env_var_is_truthy("CI")
                || crate::env_flags::env_var_is_truthy("AGYRS_REQUIRE_ENV_TESTS")
            {
                panic!(
                    "exec_binary_async_preserves_trailing_error_under_small_cap_and_decodes_gb18030: Git Bash is required when CI or AGYRS_REQUIRE_ENV_TESTS is set"
                );
            }
            eprintln!(
                "[SKIP] exec_binary_async_preserves_trailing_error_under_small_cap_and_decodes_gb18030: Git Bash not found"
            );
            return;
        };
        let prog = bash.to_string_lossy().into_owned();
        let large_args = vec![
            "-c".to_string(),
            "--".to_string(),
            "echo HEAD_LINE; i=0; while [ $i -lt 400 ]; do echo \"noise-line-$i-0123456789\"; i=$((i+1)); done; echo TAIL_ERROR_SENTINEL".to_string(),
        ];
        let gb_args = vec![
            "-c".to_string(),
            "--".to_string(),
            r"printf '\xb1\xe0\xd2\xeb\xca\xa7\xb0\xdc\n'".to_string(),
        ];

        let large = exec_binary_async(&prog, &large_args, &dir, 10_000, 512, &[]).await;
        assert_eq!(large.exit_code, Some(0));
        assert!(large.stdout.contains("HEAD_LINE"), "{}", large.stdout);
        assert!(
            large.stdout.contains("TAIL_ERROR_SENTINEL"),
            "{}",
            large.stdout
        );
        assert!(large.stdout.contains("...[truncated "), "{}", large.stdout);

        let gb = exec_binary_async(&prog, &gb_args, &dir, 5_000, 1024, &[]).await;
        assert_eq!(gb.exit_code, Some(0));
        assert!(gb.stdout.contains("编译失败"), "gb stdout={:?}", gb.stdout);
    }
}
