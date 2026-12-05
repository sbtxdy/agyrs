//! Safe async subprocess execution with timeout, output capping, and Windows Git Bash lookup.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

#[cfg(windows)]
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
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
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

    fn into_string(mut self) -> String {
        if self.dropped_bytes == 0 {
            self.head.reserve(self.tail.len());
            let (a, b) = self.tail.as_slices();
            self.head.extend_from_slice(a);
            self.head.extend_from_slice(b);
            return decode_process_bytes(self.head);
        }
        let head_str = decode_process_segment(&self.head, false, true);
        let tail_bytes: Vec<u8> = self.tail.into_iter().collect();
        let tail_str = decode_process_segment(&tail_bytes, true, false);
        format!(
            "{head_str}\n...[truncated {} bytes]...\n{tail_str}",
            self.dropped_bytes
        )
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

async fn read_capped_into<R: AsyncReadExt + Unpin>(
    mut reader: R,
    sink: Arc<Mutex<HeadTailBuffer>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = sink.lock();
                guard.push(&buf[..n]);
            }
        }
    }
}

async fn kill_process_tree(pid: Option<u32>) {
    #[cfg(windows)]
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
    #[cfg(unix)]
    if let Some(pid) = pid {
        let mut kill_cmd = Command::new("kill");
        kill_cmd
            .args(["-9", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Ok(mut k_child) = kill_cmd.spawn() {
            let _ = tokio::time::timeout(Duration::from_millis(500), k_child.wait()).await;
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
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
            return ExecOutput {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                error: Some(e.to_string()),
            };
        }
    };
    let child_pid = child.id();

    let stdout_buf = Arc::new(Mutex::new(HeadTailBuffer::new(max_output_bytes)));
    let stderr_buf = Arc::new(Mutex::new(HeadTailBuffer::new(max_output_bytes)));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn({
        let sink = Arc::clone(&stdout_buf);
        async move {
            if let Some(p) = stdout_pipe {
                read_capped_into(p, sink).await;
            }
        }
    });
    let stderr_task = tokio::spawn({
        let sink = Arc::clone(&stderr_buf);
        async move {
            if let Some(p) = stderr_pipe {
                read_capped_into(p, sink).await;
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
            return ExecOutput {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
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
    let mut stdout_task = stdout_task;
    let mut stderr_task = stderr_task;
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

    let stdout_state = std::mem::replace(&mut *stdout_buf.lock(), HeadTailBuffer::new(0));
    let stderr_state = std::mem::replace(&mut *stderr_buf.lock(), HeadTailBuffer::new(0));
    ExecOutput {
        exit_code,
        stdout: stdout_state.into_string(),
        stderr: stderr_state.into_string(),
        timed_out,
        error: None,
    }
}

fn is_wsl_bash_shim_path(path: &Path) -> bool {
    let lower = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    if !lower.ends_with("\\bash.exe") {
        return false;
    }
    lower.contains("\\windows\\system32\\")
        || lower.contains("\\windows\\sysnative\\")
        || lower.contains("\\windows\\syswow64\\")
        || lower.contains("\\microsoft\\windowsapps\\")
}

fn dir_name_eq_ci(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(expected))
}

fn clean_env_override_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn upgrade_git_bin_wrapper_with<F>(path: &Path, is_file: &F) -> PathBuf
where
    F: Fn(&Path) -> bool,
{
    let Some(bin_dir) = path.parent().filter(|p| dir_name_eq_ci(p, "bin")) else {
        return path.to_path_buf();
    };
    let Some(root) = bin_dir.parent() else {
        return path.to_path_buf();
    };
    let direct = root.join("usr").join("bin").join("bash.exe");
    if is_file(&root.join("git-bash.exe")) && is_file(&direct) {
        direct
    } else {
        path.to_path_buf()
    }
}

fn infer_git_root_from_git_exe(git_exe: &Path) -> Option<PathBuf> {
    if let Some(parent) = git_exe.parent()
        && dir_name_eq_ci(parent, "shims")
        && let Some(scoop_root) = parent.parent()
    {
        return Some(scoop_root.join("apps").join("git").join("current"));
    }
    let two_up = git_exe.parent()?.parent()?;
    const MSYS_SUBDIRS: [&str; 7] = [
        "usr",
        "ucrt64",
        "mingw64",
        "mingw32",
        "clang64",
        "clangarm64",
        "clang32",
    ];
    if two_up
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| MSYS_SUBDIRS.iter().any(|s| name.eq_ignore_ascii_case(s)))
    {
        return two_up.parent().map(Path::to_path_buf);
    }
    Some(two_up.to_path_buf())
}

fn push_install_root_candidates(root: &Path, out: &mut Vec<PathBuf>) {
    out.push(root.join("usr").join("bin").join("bash.exe"));
    out.push(root.join("bin").join("bash.exe"));
}

fn find_windows_git_bash_in<G, F>(get_env: G, path_dirs: &[PathBuf], is_file: F) -> Option<PathBuf>
where
    G: Fn(&str) -> Option<String>,
    F: Fn(&Path) -> bool,
{
    // 1. The canonical Bash setting takes precedence; a blank value falls back to the legacy alias.
    let configured = ["AGYRS_BASH", "AGYRS_SHELL_BASH"]
        .into_iter()
        .find_map(|name| get_env(name).filter(|value| !value.trim().is_empty()));
    if let Some(raw_env) = configured {
        let cleaned = clean_env_override_path(&raw_env);
        if !cleaned.is_empty() {
            let candidate = PathBuf::from(&cleaned);
            if !is_wsl_bash_shim_path(&candidate) && is_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 2. Standard Git for Windows install roots (prefer direct `usr\bin\bash.exe` over `bin\bash.exe`)
    let mut std_candidates = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = get_env(key).filter(|v| !v.trim().is_empty()) {
            push_install_root_candidates(&PathBuf::from(base).join("Git"), &mut std_candidates);
        }
    }
    if let Some(local_app_data) = get_env("LOCALAPPDATA").filter(|v| !v.trim().is_empty()) {
        push_install_root_candidates(
            &PathBuf::from(local_app_data).join("Programs").join("Git"),
            &mut std_candidates,
        );
    }
    for fallback in [r"C:\Program Files\Git", r"C:\Program Files (x86)\Git"] {
        push_install_root_candidates(Path::new(fallback), &mut std_candidates);
    }
    for cand in std_candidates {
        if is_file(&cand) {
            return Some(cand);
        }
    }

    // 3. Infer Git install roots from `git.exe` on PATH
    let mut inferred = Vec::new();
    for dir in path_dirs {
        let git_exe = dir.join("git.exe");
        if is_file(&git_exe)
            && let Some(root) = infer_git_root_from_git_exe(&git_exe)
        {
            push_install_root_candidates(&root, &mut inferred);
        }
    }
    for cand in inferred {
        if !is_wsl_bash_shim_path(&cand) && is_file(&cand) {
            return Some(cand);
        }
    }

    // 4. `bash.exe` directly on PATH (skip WSL shims; upgrade Scoop/Git wrappers to direct bash)
    for dir in path_dirs {
        let cand = dir.join("bash.exe");
        if is_wsl_bash_shim_path(&cand) || !is_file(&cand) {
            continue;
        }
        if dir_name_eq_ci(dir, "shims")
            && let Some(scoop_root) = dir.parent()
        {
            let mut scoop_cands = Vec::new();
            push_install_root_candidates(
                &scoop_root.join("apps").join("git").join("current"),
                &mut scoop_cands,
            );
            for sc in scoop_cands {
                if is_file(&sc) {
                    return Some(sc);
                }
            }
        }
        return Some(upgrade_git_bin_wrapper_with(&cand, &is_file));
    }

    // 5. Scoop, MSYS2, and Cygwin fallbacks
    let mut extra = Vec::new();
    for key in ["SCOOP_GLOBAL", "SCOOP"] {
        if let Some(root) = get_env(key).filter(|v| !v.trim().is_empty()) {
            let base = PathBuf::from(root);
            push_install_root_candidates(
                &base.join("apps").join("git").join("current"),
                &mut extra,
            );
            extra.push(base.join("shims").join("bash.exe"));
        }
    }
    if let Some(profile) = get_env("USERPROFILE").filter(|v| !v.trim().is_empty()) {
        let base = PathBuf::from(profile).join("scoop");
        push_install_root_candidates(&base.join("apps").join("git").join("current"), &mut extra);
        extra.push(base.join("shims").join("bash.exe"));
    }
    let raw_drive = get_env("SystemDrive")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "C:".to_string());
    let drive = if raw_drive.ends_with(['\\', '/']) {
        raw_drive
    } else {
        format!(r"{raw_drive}\")
    };
    extra.push(PathBuf::from(&drive).join(r"msys64\usr\bin\bash.exe"));
    extra.push(PathBuf::from(&drive).join(r"cygwin64\bin\bash.exe"));
    for cand in extra {
        if !is_wsl_bash_shim_path(&cand) && is_file(&cand) {
            return Some(upgrade_git_bin_wrapper_with(&cand, &is_file));
        }
    }

    None
}

const WINDOWS_REGISTRY_PATH_TTL: Duration = Duration::from_secs(5);
const WINDOWS_SYSTEM_ENV_REG_KEY: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const WINDOWS_USER_ENV_REG_KEY: &str = r"HKCU\Environment";

type RegistryPathCacheEntry = (Instant, Vec<PathBuf>);

static WINDOWS_REGISTRY_PATH_CACHE: LazyLock<Mutex<Option<RegistryPathCacheEntry>>> =
    LazyLock::new(|| Mutex::new(None));

fn normalize_windows_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn decode_reg_output(bytes: &[u8]) -> String {
    if crate::encoding::detect_utf16_bom(bytes).is_some()
        && let Ok(decoded) = crate::encoding::decode_text_buffer(
            bytes,
            "reg.exe",
            crate::encoding::RequestedEncoding::Auto,
            false,
        )
    {
        return decoded.raw_content;
    }
    decode_process_bytes(bytes.to_vec())
}

fn parse_reg_query_path_output(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("HKEY_") {
            continue;
        }
        let Some((name, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if !name.eq_ignore_ascii_case("Path") {
            continue;
        }
        let rest = rest.trim_start();
        let Some((reg_type, value_part)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        if !reg_type.eq_ignore_ascii_case("REG_SZ")
            && !reg_type.eq_ignore_ascii_case("REG_EXPAND_SZ")
        {
            continue;
        }
        let val = value_part.trim();
        if !val.is_empty() {
            return Some(val.to_string());
        }
    }
    None
}

fn expand_windows_env_vars<G>(raw: &str, get_env: &G) -> String
where
    G: Fn(&str) -> Option<String>,
{
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(rel_end) = raw[i + 1..].find('%') {
                if rel_end == 0 {
                    out.push_str("%%");
                    i += 2;
                    continue;
                }
                let var_name = &raw[i + 1..i + 1 + rel_end];
                if !var_name.contains([';', '\\', '/', '\r', '\n']) {
                    if let Some(val) = get_env(var_name) {
                        out.push_str(&val);
                    } else {
                        out.push_str(&raw[i..i + rel_end + 2]);
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
            out.push('%');
            i += 1;
            continue;
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn split_windows_path_entries(raw: &str) -> Vec<PathBuf> {
    raw.split(';')
        .filter_map(|seg| {
            let cleaned = seg.trim().trim_matches('"').trim();
            if cleaned.is_empty() {
                None
            } else {
                Some(PathBuf::from(cleaned))
            }
        })
        .collect()
}

fn merge_windows_path_dirs(base: &[PathBuf], extras: &[PathBuf]) -> (Vec<PathBuf>, bool) {
    let mut dirs: Vec<PathBuf> = Vec::with_capacity(base.len() + extras.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(base.len() + extras.len());
    for dir in base {
        let key = normalize_windows_path_key(dir);
        if key.is_empty() {
            continue;
        }
        seen.insert(key);
        dirs.push(dir.clone());
    }
    let mut added = false;
    for dir in extras {
        let key = normalize_windows_path_key(dir);
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            dirs.push(dir.clone());
            added = true;
        }
    }
    (dirs, added)
}

fn parse_windows_registry_path_bytes<G>(raw_bytes: &[u8], get_env: &G) -> Vec<PathBuf>
where
    G: Fn(&str) -> Option<String>,
{
    let decoded = decode_reg_output(raw_bytes);
    let Some(raw_val) = parse_reg_query_path_output(&decoded) else {
        return Vec::new();
    };
    let expanded = expand_windows_env_vars(&raw_val, get_env);
    split_windows_path_entries(&expanded)
}

fn run_windows_reg_query(key: &str) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let reg_exe = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(|root| PathBuf::from(root).join("System32").join("reg.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("reg.exe"));
        let output = std::process::Command::new(reg_exe)
            .args(["query", key, "/v", "Path"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(output.stdout)
    }
    #[cfg(not(windows))]
    {
        let _ = key;
        None
    }
}

fn current_env_case_insensitive_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in std::env::vars_os() {
        let key = k.to_string_lossy().to_ascii_lowercase();
        let val = v.to_string_lossy().into_owned();
        map.entry(key).or_insert(val);
    }
    map
}

fn query_windows_registry_path_dirs_uncached() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let env_map = current_env_case_insensitive_map();
    let lookup = |name: &str| env_map.get(&name.to_ascii_lowercase()).cloned();
    let system_dirs = run_windows_reg_query(WINDOWS_SYSTEM_ENV_REG_KEY)
        .map(|bytes| parse_windows_registry_path_bytes(&bytes, &lookup))
        .unwrap_or_default();
    let user_dirs = run_windows_reg_query(WINDOWS_USER_ENV_REG_KEY)
        .map(|bytes| parse_windows_registry_path_bytes(&bytes, &lookup))
        .unwrap_or_default();
    let (merged, _) = merge_windows_path_dirs(&system_dirs, &user_dirs);
    merged
}

fn cached_windows_registry_path_dirs() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let now = Instant::now();
    {
        let guard = WINDOWS_REGISTRY_PATH_CACHE.lock();
        if let Some((cached_at, ref dirs)) = *guard
            && now.saturating_duration_since(cached_at) < WINDOWS_REGISTRY_PATH_TTL
        {
            return dirs.clone();
        }
    }
    let fresh = query_windows_registry_path_dirs_uncached();
    let mut guard = WINDOWS_REGISTRY_PATH_CACHE.lock();
    *guard = Some((Instant::now(), fresh.clone()));
    fresh
}

fn windows_process_path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default()
}

/// Builds a refreshed Windows `PATH` value merging missing system (`HKLM`) and user (`HKCU`)
/// registry `Path` entries after the current process `PATH` (preserving process precedence).
pub fn windows_refreshed_path_env() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let proc_dirs = windows_process_path_dirs();
    let reg_dirs = cached_windows_registry_path_dirs();
    let (dirs, added) = merge_windows_path_dirs(&proc_dirs, &reg_dirs);
    if !added {
        return None;
    }
    std::env::join_paths(dirs)
        .ok()
        .map(|os| os.to_string_lossy().into_owned())
}

/// Builds an augmented Windows `PATH` value merging refreshed registry `Path` directories together
/// with `bash_path`'s directory (e.g. `Git\usr\bin`) and sibling MSYS companion bin directories
/// when invoking direct `usr\bin\bash.exe` without the `Git\bin\bash.exe` wrapper hop. Appends
/// missing directories so user Windows tools keep precedence.
pub fn windows_git_bash_path_env(bash_path: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut bash_extras: Vec<PathBuf> = Vec::new();
    if let Some(parent) = bash_path.parent()
        && parent.is_dir()
    {
        bash_extras.push(parent.to_path_buf());
        if dir_name_eq_ci(parent, "bin")
            && let Some(usr_or_root) = parent.parent()
        {
            if dir_name_eq_ci(usr_or_root, "usr") {
                if let Some(root) = usr_or_root.parent() {
                    for sub in ["ucrt64", "mingw64", "mingw32", "clang64"] {
                        let bin = root.join(sub).join("bin");
                        if bin.is_dir() {
                            bash_extras.push(bin);
                        }
                    }
                }
            } else {
                let usr_bin = usr_or_root.join("usr").join("bin");
                if usr_bin.is_dir() {
                    bash_extras.push(usr_bin);
                }
            }
        }
    }

    let proc_dirs = windows_process_path_dirs();
    let mut extras = cached_windows_registry_path_dirs();
    extras.extend(bash_extras);
    let (dirs, added) = merge_windows_path_dirs(&proc_dirs, &extras);
    if !added {
        return None;
    }
    std::env::join_paths(dirs)
        .ok()
        .map(|os| os.to_string_lossy().into_owned())
}

/// Locates Git Bash (`bash.exe`) on Windows for `agyrs-verify` (`apply_edits` inline verify and `agyrs verify`).
pub fn find_windows_git_bash() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let proc_dirs = windows_process_path_dirs();
    let reg_dirs = cached_windows_registry_path_dirs();
    let (path_dirs, _) = merge_windows_path_dirs(&proc_dirs, &reg_dirs);
    find_windows_git_bash_in(|k| std::env::var(k).ok(), &path_dirs, Path::is_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_process_tree_and_does_not_deadlock_on_inherited_stdout() {
        let dir = std::env::temp_dir();
        let mut extra_path: Option<String> = None;
        let (prog, args): (String, Vec<String>) = if cfg!(windows) {
            if let Some(bash) = find_windows_git_bash() {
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
            }
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".to_string(),
                    "--".to_string(),
                    "echo before_sleep; sleep 10 & wait".to_string(),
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

    #[test]
    fn find_windows_git_bash_honors_override_usr_bin_priority_scoop_and_skips_wsl_shims() {
        if !cfg!(windows) {
            assert_eq!(find_windows_git_bash(), None);
            return;
        }

        use std::collections::{HashMap, HashSet};

        let make_set = |paths: &[&str]| -> HashSet<String> {
            paths
                .iter()
                .map(|p| p.replace('/', "\\").to_ascii_lowercase())
                .collect()
        };
        let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();

        // 1. Explicit AGYRS_SHELL_BASH override takes priority over standard paths (and strips quotes).
        let env1: HashMap<&str, &str> = HashMap::from([
            ("AGYRS_SHELL_BASH", r#""D:\CustomGit\usr\bin\bash.exe""#),
            ("ProgramFiles", r"C:\Program Files"),
        ]);
        let files1 = make_set(&[
            r"D:\CustomGit\usr\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ]);
        let found1 = find_windows_git_bash_in(
            |k| env1.get(k).map(|v| (*v).to_string()),
            &[],
            |p| files1.contains(&norm(p)),
        );
        assert_eq!(
            found1,
            Some(PathBuf::from(r"D:\CustomGit\usr\bin\bash.exe"))
        );

        for (canonical, expected) in [
            (r#""D:\NewGit\bin\bash.exe""#, r"D:\NewGit\bin\bash.exe"),
            ("  ", r"D:\CustomGit\usr\bin\bash.exe"),
            (
                r"D:\missing\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
            ),
        ] {
            let mut env = env1.clone();
            env.insert("AGYRS_BASH", canonical);
            let actual = find_windows_git_bash_in(
                |name| env.get(name).map(|v| (*v).to_owned()),
                &[],
                |p| files1.contains(&norm(p)) || p == Path::new(r"D:\NewGit\bin\bash.exe"),
            );
            assert_eq!(actual.as_deref(), Some(Path::new(expected)));
        }

        // 2. Standard install prefers `usr\bin\bash.exe` before `bin\bash.exe`.
        let env2: HashMap<&str, &str> = HashMap::from([("ProgramFiles", r"C:\Program Files")]);
        let files2 = make_set(&[
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ]);
        let found2 = find_windows_git_bash_in(
            |k| env2.get(k).map(|v| (*v).to_string()),
            &[],
            |p| files2.contains(&norm(p)),
        );
        assert_eq!(
            found2,
            Some(PathBuf::from(r"C:\Program Files\Git\usr\bin\bash.exe"))
        );

        // 3. Skips System32 / WindowsApps WSL shims and infers Scoop Git install from `shims\git.exe`.
        let files3 = make_set(&[
            r"C:\Windows\System32\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Users\me\scoop\shims\git.exe",
            r"C:\Users\me\scoop\apps\git\current\usr\bin\bash.exe",
        ]);
        let path_dirs3 = vec![
            PathBuf::from(r"C:\Windows\System32"),
            PathBuf::from(r"C:\Users\me\AppData\Local\Microsoft\WindowsApps"),
            PathBuf::from(r"C:\Users\me\scoop\shims"),
        ];
        let found3 = find_windows_git_bash_in(|_| None, &path_dirs3, |p| files3.contains(&norm(p)));
        assert_eq!(
            found3,
            Some(PathBuf::from(
                r"C:\Users\me\scoop\apps\git\current\usr\bin\bash.exe"
            ))
        );

        // 4. Direct `Git\bin\bash.exe` on PATH upgrades to sibling `Git\usr\bin\bash.exe` when git-bash.exe exists.
        let files4 = make_set(&[
            r"D:\Tools\Git\git-bash.exe",
            r"D:\Tools\Git\bin\bash.exe",
            r"D:\Tools\Git\usr\bin\bash.exe",
        ]);
        let path_dirs4 = vec![PathBuf::from(r"D:\Tools\Git\bin")];
        let found4 = find_windows_git_bash_in(|_| None, &path_dirs4, |p| files4.contains(&norm(p)));
        assert_eq!(
            found4,
            Some(PathBuf::from(r"D:\Tools\Git\usr\bin\bash.exe"))
        );
    }

    #[tokio::test]
    async fn exec_binary_async_preserves_trailing_error_under_small_cap_and_decodes_gb18030() {
        let dir = std::env::temp_dir();
        let (prog, large_args, gb_args): (String, Vec<String>, Vec<String>) = if cfg!(windows) {
            if let Some(bash) = find_windows_git_bash() {
                let p = bash.to_string_lossy().into_owned();
                (
                    p,
                    vec![
                        "-c".to_string(),
                        "--".to_string(),
                        "echo HEAD_LINE; i=0; while [ $i -lt 400 ]; do echo \"noise-line-$i-0123456789\"; i=$((i+1)); done; echo TAIL_ERROR_SENTINEL".to_string(),
                    ],
                    vec![
                        "-c".to_string(),
                        "--".to_string(),
                        r"printf '\xb1\xe0\xd2\xeb\xca\xa7\xb0\xdc\n'".to_string(),
                    ],
                )
            } else {
                return;
            }
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".to_string(),
                    "--".to_string(),
                    "echo HEAD_LINE; i=0; while [ $i -lt 400 ]; do echo \"noise-line-$i-0123456789\"; i=$((i+1)); done; echo TAIL_ERROR_SENTINEL".to_string(),
                ],
                vec![
                    "-c".to_string(),
                    "--".to_string(),
                    r"printf '\261\340\322\353\312\247\260\334\n'".to_string(),
                ],
            )
        };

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

    #[test]
    fn windows_registry_path_parses_expands_dedupes_and_decodes_gb18030() {
        let env_map: HashMap<String, String> = HashMap::from([
            ("systemroot".to_string(), r"C:\Windows".to_string()),
            ("userprofile".to_string(), r"C:\Users\识宝".to_string()),
        ]);
        let lookup = |k: &str| env_map.get(&k.to_ascii_lowercase()).cloned();

        // 1. REG_EXPAND_SZ with mixed-case %VAR%, quoted entry, and literal unknown %KEEP%.
        let reg_expand = concat!(
            "\r\n",
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment\r\n",
            "    Path    REG_EXPAND_SZ    %systemroot%\\System32;\"C:\\Program Files\\Git\\cmd\";%KEEP%\\bin;C:\\50%off;%USERPROFILE%\\.cargo\\bin\r\n",
        );
        let parsed_sys = parse_windows_registry_path_bytes(reg_expand.as_bytes(), &lookup);
        assert_eq!(
            parsed_sys,
            vec![
                PathBuf::from(r"C:\Windows\System32"),
                PathBuf::from(r"C:\Program Files\Git\cmd"),
                PathBuf::from(r"%KEEP%\bin"),
                PathBuf::from(r"C:\50%off"),
                PathBuf::from(r"C:\Users\识宝\.cargo\bin"),
            ]
        );

        // 2. GB18030-encoded REG_SZ output with Chinese username path decodes cleanly.
        let reg_user_text = "\r\nHKEY_CURRENT_USER\\Environment\r\n    PATH    REG_SZ    C:\\Users\\识宝\\.local\\bin;C:\\Windows\\system32\\;D:\\Tools\\bin\r\n";
        let (gb_bytes, _, had_unmapped) = encoding_rs::GB18030.encode(reg_user_text);
        assert!(!had_unmapped);
        let parsed_user = parse_windows_registry_path_bytes(&gb_bytes, &lookup);
        assert_eq!(
            parsed_user,
            vec![
                PathBuf::from(r"C:\Users\识宝\.local\bin"),
                PathBuf::from(r"C:\Windows\system32\"),
                PathBuf::from(r"D:\Tools\bin"),
            ]
        );

        // 3. System-before-user merge + process-PATH precedence with case/slash/trailing-slash dedupe.
        let (reg_merged, _) = merge_windows_path_dirs(&parsed_sys, &parsed_user);
        assert_eq!(
            reg_merged,
            vec![
                PathBuf::from(r"C:\Windows\System32"),
                PathBuf::from(r"C:\Program Files\Git\cmd"),
                PathBuf::from(r"%KEEP%\bin"),
                PathBuf::from(r"C:\50%off"),
                PathBuf::from(r"C:\Users\识宝\.cargo\bin"),
                PathBuf::from(r"C:\Users\识宝\.local\bin"),
                PathBuf::from(r"D:\Tools\bin"),
            ]
        );

        let proc_dirs = vec![
            PathBuf::from(r"D:/Tools/BIN/"),
            PathBuf::from(r"c:\windows\system32"),
        ];
        let (final_dirs, added) = merge_windows_path_dirs(&proc_dirs, &reg_merged);
        assert!(added);
        assert_eq!(final_dirs[0], PathBuf::from(r"D:/Tools/BIN/"));
        assert_eq!(final_dirs[1], PathBuf::from(r"c:\windows\system32"));
        assert_eq!(final_dirs[2], PathBuf::from(r"C:\Program Files\Git\cmd"));
        assert!(
            final_dirs
                .iter()
                .any(|p| p == Path::new(r"C:\Users\识宝\.local\bin"))
        );
        // No duplicates when merging the same entries again.
        let (_, added_again) = merge_windows_path_dirs(&final_dirs, &reg_merged);
        assert!(!added_again);

        // 4. Adjacent unknown + known env vars expand known var without swallowing its leading '%'.
        assert_eq!(
            expand_windows_env_vars(r"%UNKNOWN%%SystemRoot%\System32", &lookup),
            r"%UNKNOWN%C:\Windows\System32"
        );

        // 5. Ignores unrelated values like PathExt or unsupported registry types.
        assert_eq!(
            parse_reg_query_path_output("    PathExt    REG_SZ    .COM;.EXE\r\n"),
            None
        );
        assert_eq!(
            parse_reg_query_path_output("    Path    REG_DWORD    0x1\r\n"),
            None
        );
    }

    #[test]
    fn windows_registry_path_cache_reads_real_entries_on_windows() {
        if !cfg!(windows) {
            assert!(cached_windows_registry_path_dirs().is_empty());
            assert_eq!(windows_refreshed_path_env(), None);
            return;
        }
        let first = cached_windows_registry_path_dirs();
        assert!(
            !first.is_empty(),
            "expected non-empty Windows registry Path entries from HKLM/HKCU"
        );
        assert!(
            !first.iter().any(|p| p
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("%systemroot%")),
            "expected %SystemRoot% to be expanded in cached registry dirs: {first:?}"
        );
        let second = cached_windows_registry_path_dirs();
        assert_eq!(first, second, "5s TTL cache must return consistent dirs");
    }
}
