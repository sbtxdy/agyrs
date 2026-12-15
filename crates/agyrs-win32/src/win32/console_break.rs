//! Isolated short-lived helper subprocess for sending `CTRL_BREAK_EVENT` to a command job's consoles.
//!
//! Safety invariant: the MCP server main process must NEVER call `FreeConsole()` or `AttachConsole()`,
//! which would detach the host terminal or race across concurrent `job_kill` calls. Instead,
//! `CommandJob::graceful_stop` spawns `current_exe()` with [`CONSOLE_BREAK_HELPER_ARG`] so console
//! attachment is isolated to a dedicated short-lived child process.

use parking_lot::{Condvar, Mutex};
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_INVALID_HANDLE, FALSE, TRUE};
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleProcessList,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcessId};

/// Internal CLI sentinel argument handled at the top of `main.rs` via [`run_console_break_helper`].
pub const CONSOLE_BREAK_HELPER_ARG: &str = "__win32-console-break";

/// Helper exit code when arguments are malformed.
const INVALID_ARGS_EXIT: i32 = 2;

/// Helper exit code when no target process had an attachable console to receive `CTRL_BREAK_EVENT`.
const NO_CONSOLE_ATTACHED_EXIT: i32 = 3;

static BREAK_SIGNAL: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

unsafe extern "system" fn observe_break_handler(ctrl_type: u32) -> i32 {
    if ctrl_type != CTRL_BREAK_EVENT {
        return FALSE;
    }
    if let Some((lock, cvar)) = BREAK_SIGNAL.get() {
        let mut seq = lock.lock();
        *seq = seq.saturating_add(1);
        cvar.notify_all();
    }
    // Returning TRUE suppresses default termination so the helper can finish observing
    // its own BREAK before detaching or moving to another console in the same job.
    TRUE
}

fn parse_helper_args(args: &[String]) -> Option<(u64, Vec<u32>)> {
    let rest = args
        .first()
        .is_some_and(|first| first == CONSOLE_BREAK_HELPER_ARG)
        .then(|| &args[1..])?;
    let (grace_str, pid_strs) = rest.split_first()?;
    let grace_ms: u64 = grace_str.parse().ok()?;
    let mut pids = Vec::with_capacity(pid_strs.len());
    for raw in pid_strs {
        let pid: u32 = raw.parse().ok()?;
        if pid == 0 {
            return None;
        }
        pids.push(pid);
    }
    Some((grace_ms, pids))
}

#[cfg(not(test))]
fn configure_helper_command(cmd: &mut Command, grace_ms: u64, unique_pids: &[u32]) {
    cmd.arg(CONSOLE_BREAK_HELPER_ARG)
        .arg(grace_ms.to_string())
        .args(unique_pids.iter().map(u32::to_string));
}

#[cfg(test)]
fn configure_helper_command(cmd: &mut Command, grace_ms: u64, unique_pids: &[u32]) {
    let pids_csv = unique_pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    cmd.arg("--exact")
        .arg("win32::console_break::tests::console_break_helper_subprocess")
        .arg("--nocapture")
        .env("AGYRS_WIN32_TEST_BREAK_HELPER", "1")
        .env("AGYRS_WIN32_TEST_BREAK_GRACE_MS", grace_ms.to_string())
        .env("AGYRS_WIN32_TEST_BREAK_PIDS", pids_csv);
}

/// Spawns `current_exe()` in helper mode (`__win32-console-break`) with a hidden window and null stdio.
///
/// Returns `Ok(true)` when at least one `CTRL_BREAK_EVENT` was sent, `Ok(false)` when no target
/// process had an attachable console (or `grace_ms == 0` / no valid PIDs), and `Err(...)` if the
/// helper failed to spawn, timed out, or exited unexpectedly.
pub(crate) fn send_ctrl_break_via_helper(target_pids: &[u32], grace_ms: u64) -> io::Result<bool> {
    if grace_ms == 0 || target_pids.is_empty() {
        return Ok(false);
    }
    let mut unique_pids = Vec::with_capacity(target_pids.len());
    for &pid in target_pids {
        if pid != 0 && !unique_pids.contains(&pid) {
            unique_pids.push(pid);
        }
    }
    if unique_pids.is_empty() {
        return Ok(false);
    }

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    configure_helper_command(&mut cmd, grace_ms, &unique_pids);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_millis(grace_ms.saturating_add(500));
    loop {
        match child.try_wait()? {
            Some(status) if status.success() => return Ok(true),
            Some(status) if status.code() == Some(NO_CONSOLE_ATTACHED_EXIT) => return Ok(false),
            Some(status) => {
                return Err(io::Error::other(format!(
                    "console break helper exited with {status}"
                )));
            }
            None => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "console break helper timed out",
                    ));
                }
                let step = Duration::from_millis(20).min(deadline.saturating_duration_since(now));
                std::thread::sleep(step);
            }
        }
    }
}

fn console_process_list() -> Option<Vec<u32>> {
    let mut buf = vec![0u32; 64];
    for _ in 0..4 {
        // SAFETY: `buf` is writable for `buf.len()` `u32` elements.
        let count = unsafe { GetConsoleProcessList(buf.as_mut_ptr(), buf.len() as u32) };
        if count == 0 {
            return None;
        }
        let count = count as usize;
        if count <= buf.len() {
            buf.truncate(count);
            return Some(buf);
        }
        if count > 4_096 {
            return None;
        }
        buf.resize(count.saturating_add(16), 0);
    }
    None
}

// CreateProcess can return before Windows has attached the child's new console.
// Keep the process object alive across retries so its PID cannot be reused.
fn attach_ready_console(pid: u32, deadline: Instant) -> bool {
    let process = super::handle::open_process_query(pid);
    loop {
        // SAFETY: Only the isolated helper thread switches consoles.
        if unsafe { AttachConsole(pid) } != 0 {
            return true;
        }
        if super::handle::last_error_code() != ERROR_INVALID_HANDLE
            || process.is_none()
            || Instant::now() >= deadline
            || !super::is_owned_pid_alive(pid)
        {
            return false;
        }
        std::thread::sleep(
            Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Entrypoint invoked by `main.rs` when spawned with [`CONSOLE_BREAK_HELPER_ARG`].
///
/// Expects `["__win32-console-break", "<grace_ms>", "<pid1>", ...]`.
/// Returns `0` when at least one `CTRL_BREAK_EVENT` was dispatched, `3` when no target had an
/// attachable console, and `2` on invalid arguments.
pub fn run_console_break_helper(args: &[String]) -> i32 {
    let Some((grace_ms, mut pending)) = parse_helper_args(args) else {
        return INVALID_ARGS_EXIT;
    };

    super::suppress_wer_dialogs();
    if grace_ms == 0 || pending.is_empty() {
        return NO_CONSOLE_ATTACHED_EXIT;
    }

    let (lock, cvar) = BREAK_SIGNAL.get_or_init(|| (Mutex::new(0u64), Condvar::new()));
    // SAFETY: GetCurrentProcessId takes no arguments and returns this process's PID.
    let self_pid = unsafe { GetCurrentProcessId() };
    let start = Instant::now();
    let budget = Duration::from_millis(grace_ms);
    let attach_deadline = start + budget.min(Duration::from_millis(200));
    let mut any_sent = false;

    while !pending.is_empty() && start.elapsed() < budget {
        let pid = pending.remove(0);

        // SAFETY: Isolated short-lived helper process; detaching cannot affect the parent MCP server.
        unsafe {
            FreeConsole();
        }
        if !attach_ready_console(pid, attach_deadline) {
            continue;
        }
        // SAFETY: `observe_break_handler` is a valid `extern "system"` console handler for this process.
        if unsafe { SetConsoleCtrlHandler(Some(observe_break_handler), TRUE) } == 0 {
            continue;
        }

        let members = console_process_list().map(|mut list| {
            list.retain(|&m| m != self_pid);
            list
        });

        let before_seq = *lock.lock();
        // SAFETY: `CTRL_BREAK_EVENT` targets process group 0 on the attached child console.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) };
        if sent != 0 {
            any_sent = true;
            if let Some(members) = members {
                pending.retain(|p| !members.contains(p));
            }
            // Detaching resets the console handler; wait until we observe our own BREAK
            // before switching to another console or exiting.
            let deadline = start + budget;
            let mut guard = lock.lock();
            while *guard == before_seq {
                if cvar.wait_until(&mut guard, deadline).timed_out() {
                    break;
                }
            }
            if *guard == before_seq {
                // Timed out before observing our own BREAK; stop switching consoles.
                return 0;
            }
        }

        // SAFETY: Remove our handler before detaching so handlers never stack across iterations.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(observe_break_handler), FALSE);
        }
    }

    // SAFETY: Cleanly detach from the last attached console before helper exit.
    unsafe {
        FreeConsole();
    }
    if any_sent {
        0
    } else {
        NO_CONSOLE_ATTACHED_EXIT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_helper_args_with_sentinel() {
        let with_sentinel = vec![
            CONSOLE_BREAK_HELPER_ARG.to_string(),
            "1500".to_string(),
            "100".to_string(),
            "200".to_string(),
        ];
        assert_eq!(
            parse_helper_args(&with_sentinel),
            Some((1500, vec![100, 200]))
        );
    }

    #[test]
    fn rejects_invalid_helper_args() {
        assert_eq!(parse_helper_args(&[]), None);
        assert_eq!(
            parse_helper_args(&["500".to_string(), "42".to_string()]),
            None
        );
        assert_eq!(
            parse_helper_args(&[
                CONSOLE_BREAK_HELPER_ARG.to_string(),
                "not-a-number".to_string()
            ]),
            None
        );
        assert_eq!(
            parse_helper_args(&[
                CONSOLE_BREAK_HELPER_ARG.to_string(),
                "100".to_string(),
                "0".to_string()
            ]),
            None
        );
        assert_eq!(
            parse_helper_args(&[
                CONSOLE_BREAK_HELPER_ARG.to_string(),
                "100".to_string(),
                "abc".to_string()
            ]),
            None
        );
        assert_eq!(run_console_break_helper(&[]), INVALID_ARGS_EXIT);
        assert_eq!(
            run_console_break_helper(&[CONSOLE_BREAK_HELPER_ARG.to_string(), "0".to_string()]),
            NO_CONSOLE_ATTACHED_EXIT
        );
    }

    #[test]
    fn console_break_helper_subprocess() {
        if std::env::var_os("AGYRS_WIN32_TEST_BREAK_HELPER").is_none() {
            return;
        }
        let grace_ms = std::env::var("AGYRS_WIN32_TEST_BREAK_GRACE_MS").unwrap_or_default();
        let mut args = vec![CONSOLE_BREAK_HELPER_ARG.to_string(), grace_ms];
        if let Ok(pids) = std::env::var("AGYRS_WIN32_TEST_BREAK_PIDS") {
            args.extend(
                pids.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        }
        std::process::exit(run_console_break_helper(&args));
    }
}
