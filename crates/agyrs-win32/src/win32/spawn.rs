//! Native Windows process spawning with MSYS2-safe quoting, long-CWD short-path resolution,
//! sorted Unicode environment blocks, non-leaking stdio pipes, optional private consoles,
//! and atomic `PROC_THREAD_ATTRIBUTE_JOB_LIST` `CommandJob` attachment (with suspended fallback).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, LazyLock};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED, ERROR_BAD_LENGTH,
    ERROR_GEN_FAILURE, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, FALSE, GENERIC_READ, HANDLE,
    HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetShortPathNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, PROCESS_INFORMATION, ResumeThread, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use super::attr_list::with_proc_thread_attrs;
use super::cmd_batch::{
    MAX_CMD_EXE_CMDLINE_UTF16, MAX_WIN32_CMDLINE_UTF16, build_cmd_batch_command_line,
    check_cmdline_utf16_limit, quote_win32_arg,
};
use super::handle::{
    OwnedHandle, ensure_no_interior_nul, ensure_os_str_no_interior_nul, last_os_error,
    os_str_to_wide_null, to_wide_null,
};
use super::iocp_pipe::{OverlappedPipe, PIPE_BUFFER_BYTES, create_overlapped_pipe_pair};
use super::job::CommandJob;

const SW_HIDE: u16 = 0;

/// Tiny exact-match cache of pre-sorted UTF-16LE environment blocks to skip repeated sorting & encoding.
const ENV_BLOCK_CACHE_SLOTS: usize = 8;

struct CachedEnvBlock {
    hash: u64,
    input: Vec<(String, String)>,
    block: Arc<[u16]>,
}

static ENV_BLOCK_CACHE: LazyLock<Mutex<Vec<CachedEnvBlock>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Serializes the brief inherit-handle + `CreateProcessW` + close-child-ends window so concurrent
/// spawns (e.g. `exec_batch`) can never accidentally inherit each other's pipe write handles.
static SPAWN_INHERIT_LOCK: Mutex<()> = Mutex::new(());

/// Parameters for spawning a native Windows child process.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Explicit environment variables. When empty, the child inherits the current process environment.
    pub env: Vec<(String, String)>,
    pub has_stdin: bool,
    pub merge_stderr: bool,
    pub use_job: bool,
}

/// Owned handles and pipes for a spawned child process.
#[derive(Debug)]
pub struct SpawnedProcess {
    pub process_handle: OwnedHandle,
    pub pid: u32,
    pub job: Option<CommandJob>,
    pub stdin: Option<File>,
    pub stdout: OverlappedPipe,
    pub stderr: Option<OverlappedPipe>,
}

/// Resolves working directories >= 248 UTF-16 code units via `\\?\` extended prefix and `GetShortPathNameW`
/// so Win32 `CreateProcessW` can start processes inside deeply nested folders.
fn resolve_working_directory(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    if raw.is_empty() || raw.encode_utf16().count() < 248 || raw.starts_with(r"\\?\") {
        return raw.into_owned();
    }
    let normalized = raw.replace('/', "\\");
    let extended = if let Some(rest) = normalized.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{normalized}")
    };

    let wide_extended = to_wide_null(&extended);
    // SAFETY: Querying required length with null output buffer and 0 length is standard Win32 usage.
    let needed = unsafe { GetShortPathNameW(wide_extended.as_ptr(), ptr::null_mut(), 0) };
    if needed > 0 {
        let mut buf = vec![0u16; needed as usize];
        // SAFETY: `buf` has capacity for `needed` UTF-16 code units including the NUL terminator.
        let written =
            unsafe { GetShortPathNameW(wide_extended.as_ptr(), buf.as_mut_ptr(), needed) };
        if written > 0 && written < needed {
            let short_path = String::from_utf16_lossy(&buf[..written as usize]);
            if let Some(rest) = short_path.strip_prefix(r"\\?\UNC\") {
                return format!(r"\\{rest}");
            }
            if let Some(rest) = short_path.strip_prefix(r"\\?\") {
                return rest.to_string();
            }
            return short_path;
        }
    }

    extended
}

fn env_key_sort_units(key: &str) -> Vec<u16> {
    let mut units = Vec::with_capacity(key.len());
    for ch in key.chars() {
        for upper in ch.to_uppercase() {
            let mut buf = [0u16; 2];
            units.extend_from_slice(upper.encode_utf16(&mut buf));
        }
    }
    units
}

/// Builds a double-NUL-terminated UTF-16 environment block sorted case-insensitively by variable name.
///
/// If duplicate keys differ only by case, the last occurrence wins.
pub(crate) fn build_environment_block(env: &[(String, String)]) -> io::Result<Vec<u16>> {
    let mut entries: Vec<(Vec<u16>, usize, &str, &str)> = Vec::with_capacity(env.len());
    for (idx, (key, val)) in env.iter().enumerate() {
        ensure_no_interior_nul(key, "environment key")?;
        ensure_no_interior_nul(val, "environment value")?;
        // Windows permits special per-drive hidden variables like `=C:`, so '=' is only allowed at index 0.
        let rest_after_leading_eq = key.strip_prefix('=').unwrap_or(key);
        if key.is_empty() || key == "=" || rest_after_leading_eq.contains('=') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid Windows environment variable name: {key:?}"),
            ));
        }
        entries.push((env_key_sort_units(key), idx, key.as_str(), val.as_str()));
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let estimated_units: usize = env
        .iter()
        .map(|(k, v)| k.len() + v.len() + 2)
        .sum::<usize>()
        + 2;
    let mut block = Vec::with_capacity(estimated_units);
    let mut iter = entries.iter().peekable();
    while let Some((sort_key, _, key, val)) = iter.next() {
        if iter
            .peek()
            .is_some_and(|(next_key, ..)| next_key == sort_key)
        {
            continue;
        }
        block.extend(key.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(val.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn hash_env_pairs(env: &[(String, String)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (k, v) in env {
        for &b in k.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= u64::from(b'=');
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        for &b in v.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn build_environment_block_cached(env: &[(String, String)]) -> io::Result<Arc<[u16]>> {
    let hash = hash_env_pairs(env);
    {
        let mut cache = ENV_BLOCK_CACHE.lock();
        if let Some(pos) = cache
            .iter()
            .position(|entry| entry.hash == hash && entry.input.as_slice() == env)
        {
            if pos > 0 {
                let entry = cache.remove(pos);
                cache.insert(0, entry);
            }
            return Ok(Arc::clone(&cache[0].block));
        }
    }
    let block: Arc<[u16]> = Arc::from(build_environment_block(env)?);
    let mut cache = ENV_BLOCK_CACHE.lock();
    if !cache
        .iter()
        .any(|entry| entry.hash == hash && entry.input.as_slice() == env)
    {
        if cache.len() >= ENV_BLOCK_CACHE_SLOTS {
            cache.pop();
        }
        cache.insert(
            0,
            CachedEnvBlock {
                hash,
                input: env.to_vec(),
                block: Arc::clone(&block),
            },
        );
    }
    Ok(block)
}

fn create_pipe_pair() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        // Start non-inheritable; only child ends are transiently marked inheritable inside SPAWN_INHERIT_LOCK.
        bInheritHandle: FALSE,
    };
    let mut read_raw = ptr::null_mut();
    let mut write_raw = ptr::null_mut();
    // SAFETY: `read_raw`, `write_raw`, and `sa` are valid pointers for `CreatePipe`.
    let ok = unsafe { CreatePipe(&mut read_raw, &mut write_raw, &sa, PIPE_BUFFER_BYTES) };
    if ok == 0 {
        return Err(last_os_error());
    }
    // SAFETY: `CreatePipe` succeeded and returned two freshly created owned pipe handles.
    let read = unsafe { OwnedHandle::from_raw(read_raw) }
        .ok_or_else(|| io::Error::other("CreatePipe returned invalid read handle"))?;
    // SAFETY: `write_raw` is the matching owned write handle from `CreatePipe`.
    let write = unsafe { OwnedHandle::from_raw(write_raw) }
        .ok_or_else(|| io::Error::other("CreatePipe returned invalid write handle"))?;
    Ok((read, write))
}

fn set_inheritable(handle: &OwnedHandle, inherit: bool) -> io::Result<()> {
    let flags = if inherit { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: `handle` is a valid owned handle.
    let ok = unsafe { SetHandleInformation(handle.as_raw(), HANDLE_FLAG_INHERIT, flags) };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(())
}

fn open_inheritable_nul_read() -> io::Result<OwnedHandle> {
    let wide_nul = to_wide_null("NUL");
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: TRUE,
    };
    // SAFETY: Opening the standard Win32 `NUL` device with valid NUL-terminated path and attributes.
    let raw = unsafe {
        CreateFileW(
            wide_nul.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    // SAFETY: Ownership of the newly opened `NUL` handle transfers exclusively to `OwnedHandle`.
    unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(last_os_error)
}

fn duplicate_inheritable(handle: &OwnedHandle) -> io::Result<OwnedHandle> {
    let mut dup_raw = ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns the valid current-process pseudo-handle and `handle` is valid.
    let self_proc = unsafe { GetCurrentProcess() };
    // SAFETY: Duplicating a valid handle within the current process with `DUPLICATE_SAME_ACCESS`.
    let ok = unsafe {
        DuplicateHandle(
            self_proc,
            handle.as_raw(),
            self_proc,
            &mut dup_raw,
            0,
            TRUE,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(last_os_error());
    }
    // SAFETY: Ownership of the duplicated handle transfers exclusively to `OwnedHandle`.
    unsafe { OwnedHandle::from_raw(dup_raw) }
        .ok_or_else(|| io::Error::other("DuplicateHandle returned invalid handle"))
}

fn is_job_list_fallback_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error().map(|code| code as u32),
        Some(
            ERROR_ACCESS_DENIED
                | ERROR_BAD_LENGTH
                | ERROR_GEN_FAILURE
                | ERROR_NOT_SUPPORTED
                | ERROR_INVALID_PARAMETER
        )
    )
}

struct TerminateOnFail<'a> {
    handle: &'a OwnedHandle,
    armed: bool,
}

impl Drop for TerminateOnFail<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = terminate_process_handle(self.handle, 1);
        }
    }
}

enum CmdLineMode<'a> {
    Win32Args,
    CmdCommand(&'a str),
    PrebuiltCmdLine(&'a str),
}

impl SpawnSpec {
    /// Check literal argv against the same quoting and UTF-16 limit as Win32Args.
    /// Batch shims have their own cmd.exe command line and a separate limit.
    pub fn win32_command_line_fits(program: &str, args: &[String]) -> bool {
        super::cmd_batch::win32_command_line_fits(program, args)
    }

    /// Request a private hidden console only when the caller can send `CTRL_BREAK_EVENT`.
    /// Job membership and redirected standard handles are independent of console allocation.
    pub fn spawn(&self, private_console: bool) -> io::Result<SpawnedProcess> {
        spawn_process_inner(self, private_console, CmdLineMode::Win32Args)
    }

    /// Launch a verbatim cmd.exe command with the same console policy as [`Self::spawn`].
    pub fn spawn_cmd_command(
        &self,
        command: &str,
        private_console: bool,
    ) -> io::Result<SpawnedProcess> {
        ensure_no_interior_nul(command, "command")?;
        spawn_process_inner(self, private_console, CmdLineMode::CmdCommand(command))
    }

    /// Launch a quoted batch shim with the same console policy as [`Self::spawn`].
    pub fn spawn_cmd_batch(
        &self,
        batch_path: &Path,
        private_console: bool,
    ) -> io::Result<SpawnedProcess> {
        let cmdline = build_cmd_batch_command_line(&self.executable, batch_path, &self.args)?;
        spawn_process_inner(
            self,
            private_console,
            CmdLineMode::PrebuiltCmdLine(&cmdline),
        )
    }
}

/// Spawns a native Windows process according to `spec`.
///
/// The child is launched inside its own hidden console (`SW_HIDE`, `CREATE_NEW_CONSOLE`,
/// `CREATE_NEW_PROCESS_GROUP`) so graceful `CTRL_BREAK_EVENT` signaling is isolated, and when
/// `spec.use_job` is true it attaches to a [`CommandJob`] atomically via
/// `PROC_THREAD_ATTRIBUTE_JOB_LIST` (falling back to `CREATE_SUSPENDED` + `AssignProcessToJobObject`
/// + `ResumeThread` on attribute incompatibilities). Any intermediate failure terminates the child.
pub fn spawn_process(spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
    spec.spawn(true)
}

/// Start the Windows command interpreter with a verbatim /D /S /C command, preserving its
/// own quoting rules (cmd.exe does not use the C runtime argv parser).
pub fn spawn_cmd_command(spec: &SpawnSpec, command: &str) -> io::Result<SpawnedProcess> {
    spec.spawn_cmd_command(command, false)
}

/// Spawns `cmd.exe /D /E:ON /V:OFF /S /C` for a `.bat`/`.cmd` file using BatBadBut-hardened argument quoting
/// inside a hidden exclusive console (`CREATE_NEW_CONSOLE | CREATE_NEW_PROCESS_GROUP`) so
/// graceful `CTRL_BREAK_EVENT` signaling remains available.
pub fn spawn_cmd_batch(spec: &SpawnSpec, batch_path: &Path) -> io::Result<SpawnedProcess> {
    spec.spawn_cmd_batch(batch_path, true)
}

fn spawn_process_inner(
    spec: &SpawnSpec,
    private_console: bool,
    mode: CmdLineMode<'_>,
) -> io::Result<SpawnedProcess> {
    ensure_os_str_no_interior_nul(spec.executable.as_os_str(), "executable")?;
    ensure_os_str_no_interior_nul(spec.cwd.as_os_str(), "cwd")?;
    for arg in &spec.args {
        ensure_no_interior_nul(arg, "arg")?;
    }

    let cmdline = match mode {
        CmdLineMode::PrebuiltCmdLine(prebuilt) => {
            check_cmdline_utf16_limit(
                prebuilt,
                MAX_CMD_EXE_CMDLINE_UTF16,
                "cmd.exe batch command line",
            )?;
            prebuilt.to_string()
        }
        CmdLineMode::Win32Args | CmdLineMode::CmdCommand(_) => {
            let exe_display = spec.executable.to_string_lossy();
            let mut built = quote_win32_arg(&exe_display);
            for arg in &spec.args {
                built.push(' ');
                built.push_str(&quote_win32_arg(arg));
            }
            if let CmdLineMode::CmdCommand(command) = mode {
                built.push_str(" /D /S /C \"");
                built.push_str(command);
                built.push('"');
                check_cmdline_utf16_limit(
                    &built,
                    MAX_CMD_EXE_CMDLINE_UTF16,
                    "cmd.exe command line",
                )?;
            } else {
                check_cmdline_utf16_limit(&built, MAX_WIN32_CMDLINE_UTF16, "Win32 command line")?;
            }
            built
        }
    };

    let env_block = if spec.env.is_empty() {
        None
    } else {
        Some(build_environment_block_cached(&spec.env)?)
    };

    let wide_app = os_str_to_wide_null(spec.executable.as_os_str());
    let mut wide_cmdline = to_wide_null(&cmdline);

    let resolved_cwd = resolve_working_directory(&spec.cwd);
    if matches!(mode, CmdLineMode::PrebuiltCmdLine(_))
        && (resolved_cwd.starts_with(r"\\") || resolved_cwd.starts_with("//"))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cmd.exe batch execution does not support UNC or extended-length working directories",
        ));
    }
    let wide_cwd = if resolved_cwd.is_empty() {
        None
    } else {
        Some(to_wide_null(&resolved_cwd))
    };

    let (parent_stdin, mut child_stdin_pipe) = if spec.has_stdin {
        let (read_end, write_end) = create_pipe_pair()?;
        (Some(write_end), Some(read_end))
    } else {
        (None, None)
    };
    let (parent_stdout, child_stdout) = create_overlapped_pipe_pair()?;
    let (parent_stderr, mut child_stderr_pipe) = if spec.merge_stderr {
        (None, None)
    } else {
        let (read_end, write_end) = create_overlapped_pipe_pair()?;
        (Some(read_end), Some(write_end))
    };

    let mut job = spec.use_job.then(CommandJob::create).transpose()?;

    // Hold SPAWN_INHERIT_LOCK while child stdio handles are inheritable through CreateProcessW
    // and drop all child-side handles before unlocking so concurrent spawns never leak pipes.
    let (process_handle, thread_handle, pid, attached_via_attr) = {
        let _lock = SPAWN_INHERIT_LOCK.lock();
        let child_stdout = child_stdout;

        let child_stdin = match child_stdin_pipe.take() {
            Some(pipe) => {
                set_inheritable(&pipe, true)?;
                pipe
            }
            None => open_inheritable_nul_read()?,
        };
        set_inheritable(&child_stdout, true)?;
        // One pipe preserves write order; duplicate so child can close stdout/stderr independently.
        let child_stderr = match child_stderr_pipe.take() {
            Some(pipe) => {
                set_inheritable(&pipe, true)?;
                pipe
            }
            None => duplicate_inheritable(&child_stdout)?,
        };

        // GUI executables ignore CREATE_NO_WINDOW. Keep SW_HIDE effective for them too.
        let startup_flags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
        // Omit CREATE_DEFAULT_ERROR_MODE so children inherit WER dialog suppression.
        // EXTENDED_STARTUPINFO_PRESENT + PROC_THREAD_ATTRIBUTE_HANDLE_LIST restricts handle
        // inheritance strictly to `[child_stdin, child_stdout, child_stderr]`.
        let console_flag = if private_console {
            CREATE_NEW_CONSOLE
        } else {
            CREATE_NO_WINDOW
        };
        let base_flags = CREATE_NEW_PROCESS_GROUP
            | console_flag
            | CREATE_UNICODE_ENVIRONMENT
            | EXTENDED_STARTUPINFO_PRESENT;

        let env_ptr = env_block
            .as_ref()
            .map_or(ptr::null(), |b| b.as_ptr().cast());
        let cwd_ptr = wide_cwd.as_ref().map_or(ptr::null(), |w| w.as_ptr());
        let child_handles = [
            child_stdin.as_raw(),
            child_stdout.as_raw(),
            child_stderr.as_raw(),
        ];

        let launch_attempt = |job_attr: Option<HANDLE>,
                              suspended: bool,
                              cmdline_buf: &mut [u16]|
         -> io::Result<(PROCESS_INFORMATION, Option<io::Error>)> {
            let flags = if suspended {
                base_flags | CREATE_SUSPENDED
            } else {
                base_flags
            };
            with_proc_thread_attrs(&child_handles, job_attr, |attr_list| {
                let startup_ex = STARTUPINFOEXW {
                    StartupInfo: STARTUPINFOW {
                        cb: size_of::<STARTUPINFOEXW>() as u32,
                        dwFlags: startup_flags,
                        wShowWindow: SW_HIDE,
                        hStdInput: child_stdin.as_raw(),
                        hStdOutput: child_stdout.as_raw(),
                        hStdError: child_stderr.as_raw(),
                        ..Default::default()
                    },
                    lpAttributeList: attr_list,
                };
                let mut pi = PROCESS_INFORMATION::default();
                // SAFETY: All wide strings are NUL-terminated, `cmdline_buf` is mutable as required by
                // `CreateProcessW`, `env_ptr` is double-NUL UTF-16 or null, `startup_ex` has
                // `cb == size_of::<STARTUPINFOEXW>()` with `EXTENDED_STARTUPINFO_PRESENT`, and both
                // `attr_list` and all whitelisted child/job handles remain live until `CreateProcessW` returns.
                let ok = unsafe {
                    CreateProcessW(
                        wide_app.as_ptr(),
                        cmdline_buf.as_mut_ptr(),
                        ptr::null(),
                        ptr::null(),
                        TRUE,
                        flags,
                        env_ptr,
                        cwd_ptr,
                        &startup_ex.StartupInfo,
                        &mut pi,
                    )
                };
                // Capture GetLastError before cleanup Win32 calls (DeleteProcThreadAttributeList / CloseHandle).
                let err = (ok == 0).then(last_os_error);
                (pi, err)
            })
        };

        // Prefer atomic `PROC_THREAD_ATTRIBUTE_JOB_LIST` so the child enters `CommandJob`
        // directly at kernel creation (zero orphan window). Fall back to `CREATE_SUSPENDED` +
        // `AssignProcessToJobObject` only on job-attribute incompatibilities.
        let (pi, spawn_err, attached_via_attr) = if let Some(ref cmd_job) = job {
            let mut cmdline_atomic = wide_cmdline.clone();
            match launch_attempt(Some(cmd_job.as_raw()), false, &mut cmdline_atomic) {
                Ok((pi, None)) => (pi, None, true),
                Ok((_, Some(err))) if !is_job_list_fallback_error(&err) => {
                    (PROCESS_INFORMATION::default(), Some(err), false)
                }
                Ok(_) | Err(_) => {
                    let (pi, err) = launch_attempt(None, true, &mut wide_cmdline)?;
                    (pi, err, false)
                }
            }
        } else {
            let (pi, err) = launch_attempt(None, false, &mut wide_cmdline)?;
            (pi, err, true)
        };

        // Explicitly close child ends before releasing SPAWN_INHERIT_LOCK.
        drop(child_stdin);
        drop(child_stdout);
        drop(child_stderr);

        if let Some(err) = spawn_err {
            return Err(err);
        }

        // SAFETY: `CreateProcessW` succeeded and returned freshly created owned handles.
        let proc_opt = unsafe { OwnedHandle::from_raw(pi.hProcess) };
        // SAFETY: `pi.hThread` is the owned primary thread handle from `CreateProcessW`.
        let thrd_opt = unsafe { OwnedHandle::from_raw(pi.hThread) };
        let Some(proc_handle) = proc_opt else {
            if let Some(ref cmd_job) = job {
                let _ = cmd_job.terminate(1);
            }
            return Err(io::Error::other(
                "CreateProcessW returned null process handle",
            ));
        };
        let Some(thrd_handle) = thrd_opt else {
            if let Some(ref cmd_job) = job {
                let _ = cmd_job.terminate(1);
            } else {
                let _ = terminate_process_handle(&proc_handle, 1);
            }
            return Err(io::Error::other(
                "CreateProcessW returned null thread handle",
            ));
        };
        (proc_handle, thrd_handle, pi.dwProcessId, attached_via_attr)
    };

    if !attached_via_attr {
        let mut cleanup = TerminateOnFail {
            handle: &process_handle,
            armed: true,
        };
        if let Some(ref cmd_job) = job {
            cmd_job.assign_process_handle(&process_handle)?;
        }
        // SAFETY: `thread_handle` is the valid primary thread of the suspended child process.
        if unsafe { ResumeThread(thread_handle.as_raw()) } == u32::MAX {
            return Err(last_os_error());
        }
        cleanup.armed = false;
    }

    if private_console && let Some(job) = &mut job {
        job.note_console_start(pid);
    }
    drop(thread_handle);

    Ok(SpawnedProcess {
        process_handle,
        pid,
        job,
        stdin: parent_stdin.map(OwnedHandle::into_file),
        stdout: parent_stdout,
        stderr: parent_stderr,
    })
}

/// Blocks until the process identified by `handle` terminates and returns its Win32 exit code.
pub fn wait_process_handle(handle: &OwnedHandle) -> io::Result<u32> {
    // SAFETY: `handle` is a valid owned process handle.
    let wait = unsafe { WaitForSingleObject(handle.as_raw(), INFINITE) };
    if wait != WAIT_OBJECT_0 {
        return Err(last_os_error());
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is valid and `exit_code` is writable.
    let ok = unsafe { GetExitCodeProcess(handle.as_raw(), &mut exit_code) };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(exit_code)
}

/// Force-terminates the single process identified by `handle` with `code`.
pub fn terminate_process_handle(handle: &OwnedHandle, code: u32) -> io::Result<()> {
    // SAFETY: `handle` is a valid owned process handle.
    let ok = unsafe { TerminateProcess(handle.as_raw(), code) };
    if ok == 0 {
        return Err(last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[path = "spawn_tests.rs"]
mod tests;
