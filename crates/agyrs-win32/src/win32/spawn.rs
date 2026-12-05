//! Native Windows process spawning with MSYS2-safe quoting, long-CWD short-path resolution,
//! sorted Unicode environment blocks, non-leaking stdio pipes, hidden exclusive consoles,
//! and suspended `CommandJob` attachment.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use std::marker::PhantomData;
use std::mem::{size_of, size_of_val};
use std::ptr;
use std::sync::{Arc, LazyLock};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, FALSE, GENERIC_READ, HANDLE,
    HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetShortPathNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::handle::{
    OwnedHandle, ensure_no_interior_nul, ensure_os_str_no_interior_nul, last_error_code,
    last_os_error, os_str_to_wide_null, to_wide_null,
};
use super::job::CommandJob;

/// Characters that require quoting at the Win32 `CreateProcessW` boundary so MSYS2 `build_argv`
/// passes the exact literal string without whitespace splitting, glob expansion, or `@file` parsing.
const QUOTE_TRIGGERS: &[char] = &[
    ' ', '\t', '"', '\r', '\n', '\x0B', '\x0C', '\'', '@', '*', '?', '[', '{',
];

const SW_HIDE: u16 = 0;

/// 64 KiB kernel pipe buffer (matches `OutputChannel` spill buffer and cuts bulk-I/O pipe stalls 16x).
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

/// Tiny exact-match cache of pre-sorted UTF-16LE environment blocks to skip repeated sorting & encoding.
const ENV_BLOCK_CACHE_SLOTS: usize = 8;

struct CachedEnvBlock {
    hash: u64,
    input: Vec<(String, String)>,
    block: Arc<Vec<u16>>,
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
    pub stdout: File,
    pub stderr: Option<File>,
}

/// Quotes a single Win32 argv element preserving exact literal text across both MSVC CRT and MSYS2 `build_argv`.
pub fn quote_win32_arg(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| QUOTE_TRIGGERS.contains(&c)) {
        return value.to_string();
    }
    let mut result = String::with_capacity(value.len() + 2);
    result.push('"');
    let mut slashes: usize = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        let repeat = if ch == '"' { 2 * slashes + 1 } else { slashes };
        for _ in 0..repeat {
            result.push('\\');
        }
        result.push(ch);
        slashes = 0;
    }
    for _ in 0..(2 * slashes) {
        result.push('\\');
    }
    result.push('"');
    result
}

/// Resolves working directories >= 248 UTF-16 code units via `\\?\` extended prefix and `GetShortPathNameW`
/// so Win32 `CreateProcessW` can start processes inside deeply nested folders.
pub fn resolve_working_directory(cwd: &Path) -> String {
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

fn build_environment_block_cached(env: &[(String, String)]) -> io::Result<Arc<Vec<u16>>> {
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
    let block = Arc::new(build_environment_block(env)?);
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

/// Scoped RAII guard over a Win32 `PROC_THREAD_ATTRIBUTE_LIST` whose lifetime `'a` borrows both
/// the attribute storage buffer and the whitelisted handle slice, statically preventing moves or
/// mutation of either backing allocation until `DeleteProcThreadAttributeList` completes.
struct ScopedAttrList<'a> {
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    _borrow: PhantomData<(&'a mut [u64], &'a [HANDLE])>,
}

impl<'a> ScopedAttrList<'a> {
    fn init(buf: &'a mut [u64], handles: &'a [HANDLE], mut size: usize) -> io::Result<Self> {
        let list_ptr: LPPROC_THREAD_ATTRIBUTE_LIST = buf.as_mut_ptr().cast();
        // SAFETY: `buf` is 8-byte aligned, at least `size` bytes long, and remains exclusively
        // borrowed for `'a` until `Drop` finishes calling `DeleteProcThreadAttributeList`.
        if unsafe { InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut size) } == 0 {
            return Err(last_os_error());
        }
        let guard = Self {
            ptr: list_ptr,
            _borrow: PhantomData,
        };
        // SAFETY: `guard.ptr` is initialized and `handles` remains immutably borrowed for `'a`
        // until after `guard` drops and deletes the attribute list.
        let updated = unsafe {
            UpdateProcThreadAttribute(
                guard.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if updated == 0 {
            return Err(last_os_error());
        }
        Ok(guard)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.ptr
    }
}

impl Drop for ScopedAttrList<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList` inside the
        // backing slice borrowed for `'a`, which outlives this guard.
        unsafe { DeleteProcThreadAttributeList(self.ptr) };
    }
}

/// Initialize a `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` in place on the current stack frame and invoke
/// `f` with the initialized attribute list pointer, guaranteeing deterministic teardown before
/// either the attribute storage or the whitelisted handle array is dropped.
fn with_handle_list_attr<T>(
    raw_handles: &[HANDLE],
    f: impl FnOnce(LPPROC_THREAD_ATTRIBUTE_LIST) -> T,
) -> io::Result<T> {
    let mut handles: Vec<HANDLE> = Vec::with_capacity(raw_handles.len());
    for &h in raw_handles {
        if !h.is_null() && !handles.contains(&h) {
            handles.push(h);
        }
    }
    let mut size: usize = 0;
    // SAFETY: First call queries required byte size for a 1-attribute list.
    let ok = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
    if ok == 0 && last_error_code() != ERROR_INSUFFICIENT_BUFFER {
        return Err(last_os_error());
    }
    let words = size.div_ceil(size_of::<u64>()).max(1);
    let mut buf = vec![0u64; words];
    let guard = ScopedAttrList::init(&mut buf, &handles, size)?;
    let result = f(guard.as_ptr());
    drop(guard);
    Ok(result)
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

/// Spawns a native Windows process according to `spec`.
///
/// The child is launched suspended inside its own hidden console (`SW_HIDE`, `CREATE_NEW_CONSOLE`,
/// `CREATE_NEW_PROCESS_GROUP`) so graceful `CTRL_BREAK_EVENT` signaling is isolated, attached to an
/// optional [`CommandJob`] when `spec.use_job` is true, and resumed. Any intermediate failure
/// terminates the suspended child to prevent orphan processes.
pub fn spawn_process(spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
    spawn_process_inner(spec, false, None)
}

/// Spawns a native Windows process with `CREATE_NO_WINDOW` instead of allocating a hidden
/// `conhost.exe` console. Only use for runtimes whose tree teardown never relies on Win32
/// `CTRL_BREAK_EVENT` (such as `wsl.exe`, which signals guests via Linux `systemd`).
pub fn spawn_process_no_console(spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
    spawn_process_inner(spec, true, None)
}

/// Start the Windows command interpreter with a verbatim /D /S /C command, preserving its
/// own quoting rules (cmd.exe does not use the C runtime argv parser).
pub fn spawn_cmd_command(spec: &SpawnSpec, command: &str) -> io::Result<SpawnedProcess> {
    ensure_no_interior_nul(command, "command")?;
    spawn_process_inner(spec, true, Some(command))
}

fn spawn_process_inner(
    spec: &SpawnSpec,
    no_console: bool,
    cmd_command: Option<&str>,
) -> io::Result<SpawnedProcess> {
    ensure_os_str_no_interior_nul(spec.executable.as_os_str(), "executable")?;
    ensure_os_str_no_interior_nul(spec.cwd.as_os_str(), "cwd")?;
    for arg in &spec.args {
        ensure_no_interior_nul(arg, "arg")?;
    }

    let env_block = if spec.env.is_empty() {
        None
    } else {
        Some(build_environment_block_cached(&spec.env)?)
    };

    let wide_app = os_str_to_wide_null(spec.executable.as_os_str());
    let exe_display = spec.executable.to_string_lossy();
    let mut cmdline = quote_win32_arg(&exe_display);
    for arg in &spec.args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win32_arg(arg));
    }
    if let Some(command) = cmd_command {
        cmdline.push_str(" /D /S /C \"");
        cmdline.push_str(command);
        cmdline.push('"');
    }
    let mut wide_cmdline = to_wide_null(&cmdline);

    let resolved_cwd = resolve_working_directory(&spec.cwd);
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
    let (parent_stdout, child_stdout) = create_pipe_pair()?;
    let (parent_stderr, mut child_stderr_pipe) = if spec.merge_stderr {
        (None, None)
    } else {
        let (read_end, write_end) = create_pipe_pair()?;
        (Some(read_end), Some(write_end))
    };

    // Hold SPAWN_INHERIT_LOCK while child stdio handles are inheritable through CreateProcessW
    // and drop all child-side handles before unlocking so concurrent spawns never leak pipes.
    let (process_handle, thread_handle, pid) = {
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

        let startup_flags = if no_console {
            STARTF_USESTDHANDLES
        } else {
            STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW
        };
        // Omit CREATE_DEFAULT_ERROR_MODE so children inherit WER dialog suppression.
        // EXTENDED_STARTUPINFO_PRESENT + PROC_THREAD_ATTRIBUTE_HANDLE_LIST restricts handle
        // inheritance strictly to `[child_stdin, child_stdout, child_stderr]`.
        let console_flag = if no_console {
            CREATE_NO_WINDOW
        } else {
            CREATE_NEW_CONSOLE
        };
        let creation_flags = CREATE_SUSPENDED
            | CREATE_NEW_PROCESS_GROUP
            | console_flag
            | CREATE_UNICODE_ENVIRONMENT
            | EXTENDED_STARTUPINFO_PRESENT;

        let env_ptr = env_block
            .as_ref()
            .map_or(ptr::null(), |b| b.as_ptr().cast());
        let cwd_ptr = wide_cwd.as_ref().map_or(ptr::null(), |w| w.as_ptr());

        let (pi, spawn_err) = with_handle_list_attr(
            &[
                child_stdin.as_raw(),
                child_stdout.as_raw(),
                child_stderr.as_raw(),
            ],
            |attr_list| {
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
                // SAFETY: All wide strings are NUL-terminated, `wide_cmdline` is mutable as required by
                // `CreateProcessW`, `env_ptr` is double-NUL UTF-16 or null, `startup_ex` has
                // `cb == size_of::<STARTUPINFOEXW>()` with `EXTENDED_STARTUPINFO_PRESENT`, and both
                // `attr_list` and all whitelisted child handles remain live until `CreateProcessW` returns.
                let ok = unsafe {
                    CreateProcessW(
                        wide_app.as_ptr(),
                        wide_cmdline.as_mut_ptr(),
                        ptr::null(),
                        ptr::null(),
                        TRUE,
                        creation_flags,
                        env_ptr,
                        cwd_ptr,
                        &startup_ex.StartupInfo,
                        &mut pi,
                    )
                };
                // Capture GetLastError before cleanup Win32 calls (DeleteProcThreadAttributeList / CloseHandle).
                let err = (ok == 0).then(last_os_error);
                (pi, err)
            },
        )?;

        // Explicitly close child ends before releasing SPAWN_INHERIT_LOCK.
        drop(child_stdin);
        drop(child_stdout);
        drop(child_stderr);

        if let Some(err) = spawn_err {
            return Err(err);
        }

        // SAFETY: `CreateProcessW` succeeded and returned freshly created owned handles.
        let proc_handle = unsafe { OwnedHandle::from_raw(pi.hProcess) }
            .ok_or_else(|| io::Error::other("CreateProcessW returned null process handle"))?;
        // SAFETY: `pi.hThread` is the owned primary thread handle from `CreateProcessW`.
        let Some(thrd_handle) = (unsafe { OwnedHandle::from_raw(pi.hThread) }) else {
            let _ = terminate_process_handle(&proc_handle, 1);
            return Err(io::Error::other(
                "CreateProcessW returned null thread handle",
            ));
        };
        (proc_handle, thrd_handle, pi.dwProcessId)
    };

    let mut cleanup = TerminateOnFail {
        handle: &process_handle,
        armed: true,
    };

    let job = if spec.use_job {
        let job = CommandJob::create()?;
        job.assign_process_handle(&process_handle)?;
        Some(job)
    } else {
        None
    };

    // SAFETY: `thread_handle` is the valid primary thread of the suspended child process.
    if unsafe { ResumeThread(thread_handle.as_raw()) } == u32::MAX {
        return Err(last_os_error());
    }

    cleanup.armed = false;
    drop(cleanup);
    drop(thread_handle);

    Ok(SpawnedProcess {
        process_handle,
        pid,
        job,
        stdin: parent_stdin.map(OwnedHandle::into_file),
        stdout: parent_stdout.into_file(),
        stderr: parent_stderr.map(OwnedHandle::into_file),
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

/// Non-blocking liveness probe: returns `true` only while the OS process is still running.
pub fn is_process_alive(handle: &OwnedHandle) -> bool {
    // SAFETY: `handle` is a valid owned process handle.
    unsafe { WaitForSingleObject(handle.as_raw(), 0) == WAIT_TIMEOUT }
}

/// Waits up to `timeout_ms` for `handle` to exit, returning `true` if it exited within the window.
pub fn wait_process_handle_timeout(handle: &OwnedHandle, timeout_ms: u32) -> bool {
    // SAFETY: `handle` is a valid owned process handle.
    unsafe { WaitForSingleObject(handle.as_raw(), timeout_ms) == WAIT_OBJECT_0 }
}

#[cfg(test)]
#[path = "spawn_tests.rs"]
mod tests;
