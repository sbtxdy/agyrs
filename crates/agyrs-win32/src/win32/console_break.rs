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
use std::time::Duration;

use windows_sys::Win32::Foundation::{ERROR_INVALID_HANDLE, FALSE, TRUE};
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleProcessList,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcessId};
use windows_sys::Win32::System::WindowsProgramming::QueryInterruptTimePrecise;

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

// Under concurrent CreateProcessW calls a new console may take several hundred
// milliseconds to appear. Only a requested, still-starting console needs this
// extra time. A detached process must not consume the caller's whole grace period.
const CONSOLE_STARTUP_MS: u64 = 1500;
const ATTACH_PROBE_MS: u64 = 200;

/// Monotonic milliseconds since boot, shared by the parent and the helper.
pub(super) fn uptime_ms() -> u64 {
    let mut ticks = 0;
    // SAFETY: The output is a writable u64 receiving the 100 ns interrupt count.
    unsafe { QueryInterruptTimePrecise(&mut ticks) };
    ticks / 10_000
}

fn helper_args(deadline_ms: u64, pids: &[u32], private_console: Option<(u32, u64)>) -> Vec<String> {
    let mut args = vec![format!("--deadline-ms={deadline_ms}")];
    // A lone surviving descendant may be detached, even if the root had a console.
    if let ([pid], Some((root, started_ms))) = (pids, private_console)
        && *pid == root
    {
        args.push(format!("--console-start-ms={started_ms}"));
    }
    args.extend(pids.iter().map(u32::to_string));
    args
}

fn parse_helper_args(args: &[String], now_ms: u64) -> Option<(u64, u64, Vec<u32>)> {
    let rest = args
        .first()
        .is_some_and(|first| first == CONSOLE_BREAK_HELPER_ARG)
        .then(|| &args[1..])?;
    let (grace_str, mut pid_strs) = rest.split_first()?;
    let deadline_ms = if let Some(raw) = grace_str.strip_prefix("--deadline-ms=") {
        raw.parse().ok()?
    } else {
        // Older callers passed a relative grace period as the first number.
        now_ms.saturating_add(grace_str.parse().ok()?)
    };
    let mut attach_until_ms = now_ms.saturating_add(ATTACH_PROBE_MS);
    if let Some((arg, rest)) = pid_strs.split_first()
        && let Some(raw) = arg.strip_prefix("--console-start-ms=")
    {
        let started_ms = raw.parse::<u64>().ok()?.min(now_ms);
        attach_until_ms = attach_until_ms.max(started_ms.saturating_add(CONSOLE_STARTUP_MS));
        pid_strs = rest;
    }
    let mut pids = Vec::with_capacity(pid_strs.len());
    for raw in pid_strs {
        let pid: u32 = raw.parse().ok()?;
        if pid == 0 {
            return None;
        }
        pids.push(pid);
    }
    Some((deadline_ms, attach_until_ms.min(deadline_ms), pids))
}

fn configure_helper_command(cmd: &mut Command, args: &[String]) {
    #[cfg(not(test))]
    cmd.arg(CONSOLE_BREAK_HELPER_ARG).args(args);
    #[cfg(test)]
    cmd.arg("--exact")
        .arg("win32::console_break::tests::console_break_helper_subprocess")
        .arg("--nocapture")
        .env("AGYRS_WIN32_TEST_BREAK_ARGS", args.join(" "));
}

/// Spawns `current_exe()` in helper mode (`__win32-console-break`) with a hidden window and null stdio.
///
/// Returns `Ok(true)` when at least one `CTRL_BREAK_EVENT` was sent, `Ok(false)` when no target
/// console attached or the attempt expired or was interrupted, and `Err(...)` if the
/// helper failed to spawn, timed out, or exited unexpectedly.
pub(crate) fn send_ctrl_break_via_helper(
    target_pids: &[u32],
    deadline_ms: u64,
    private_console: Option<(u32, u64)>,
    wait: &mut impl FnMut(Duration) -> bool,
) -> io::Result<bool> {
    if uptime_ms() >= deadline_ms || target_pids.is_empty() {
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
    let args = helper_args(deadline_ms, &unique_pids, private_console);
    configure_helper_command(&mut cmd, &args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    // Allow cleanup time only. The helper cannot send another signal past deadline_ms.
    let cleanup_ms = deadline_ms.saturating_add(500);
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
                let remaining_ms = cleanup_ms.saturating_sub(uptime_ms());
                if remaining_ms == 0 || wait(Duration::from_millis(remaining_ms.min(20))) {
                    child.kill()?;
                    child.wait()?;
                    if remaining_ms > 0 {
                        return Ok(false);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "console break helper timed out",
                    ));
                }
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
fn attach_ready_console(pid: u32, attach_until_ms: u64) -> bool {
    let process = super::handle::open_process_query(pid);
    loop {
        // SAFETY: Only the isolated helper thread switches consoles.
        if unsafe { AttachConsole(pid) } != 0 {
            return true;
        }
        if super::handle::last_error_code() != ERROR_INVALID_HANDLE
            || process.is_none()
            || uptime_ms() >= attach_until_ms
            || !super::is_owned_pid_alive(pid)
        {
            return false;
        }
        let remaining_ms = attach_until_ms.saturating_sub(uptime_ms());
        std::thread::sleep(Duration::from_millis(remaining_ms.min(5)));
    }
}

/// Entrypoint invoked by `main.rs` when spawned with [`CONSOLE_BREAK_HELPER_ARG`].
///
/// Expects `__win32-console-break --deadline-ms=N [--console-start-ms=N] <pid1> ...`.
/// Returns `0` when at least one `CTRL_BREAK_EVENT` was dispatched, `3` when no target had an
/// attachable console, and `2` on invalid arguments.
pub fn run_console_break_helper(args: &[String]) -> i32 {
    let Some((deadline_ms, attach_until_ms, mut pending)) = parse_helper_args(args, uptime_ms())
    else {
        return INVALID_ARGS_EXIT;
    };

    super::suppress_wer_dialogs();
    if uptime_ms() >= deadline_ms || pending.is_empty() {
        return NO_CONSOLE_ATTACHED_EXIT;
    }

    let (lock, cvar) = BREAK_SIGNAL.get_or_init(|| (Mutex::new(0u64), Condvar::new()));
    // SAFETY: GetCurrentProcessId takes no arguments and returns this process's PID.
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut any_sent = false;

    while !pending.is_empty() && uptime_ms() < deadline_ms {
        let pid = pending.remove(0);

        // SAFETY: Isolated short-lived helper process; detaching cannot affect the parent MCP server.
        unsafe {
            FreeConsole();
        }
        if !attach_ready_console(pid, attach_until_ms) {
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
        // Attachment and enumeration may have exhausted the parent's grace period.
        if uptime_ms() < deadline_ms
            // SAFETY: `CTRL_BREAK_EVENT` targets process group 0 on the attached child console.
            && unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) } != 0
        {
            any_sent = true;
            if let Some(members) = members {
                pending.retain(|p| !members.contains(p));
            }
            // Detaching resets the console handler; wait until we observe our own BREAK
            // before switching to another console or exiting.
            let mut guard = lock.lock();
            while *guard == before_seq {
                let remaining = Duration::from_millis(deadline_ms.saturating_sub(uptime_ms()));
                if cvar.wait_for(&mut guard, remaining).timed_out() {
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
            parse_helper_args(&with_sentinel, 500),
            Some((2000, 700, vec![100, 200]))
        );
    }

    #[test]
    fn startup_probe_only_extends_the_original_process_within_the_parent_deadline() {
        let parse = |pids: &[u32], deadline, now| {
            let mut args = vec![CONSOLE_BREAK_HELPER_ARG.to_owned()];
            args.extend(helper_args(deadline, pids, Some((100, 1000))));
            parse_helper_args(&args, now).unwrap().1
        };
        assert_eq!(parse(&[100], 6000, 1100), 2500);
        assert_eq!(parse(&[200], 6000, 1100), 1300);
        assert_eq!(parse(&[100, 200], 6000, 1100), 1300);
        assert_eq!(parse(&[100], 6000, 3000), 3200);
        assert_eq!(parse(&[100], 1200, 1100), 1200);
        assert_eq!(parse(&[100], 1200, 1300), 1200);
        let args = [CONSOLE_BREAK_HELPER_ARG, "--deadline-ms=0", "100"].map(str::to_owned);
        assert_eq!(run_console_break_helper(&args), NO_CONSOLE_ATTACHED_EXIT);
    }

    #[test]
    fn rejects_invalid_helper_args() {
        for args in [
            &[][..],
            &["500", "42"],
            &[CONSOLE_BREAK_HELPER_ARG, "not-a-number"],
            &[CONSOLE_BREAK_HELPER_ARG, "100", "0"],
            &[CONSOLE_BREAK_HELPER_ARG, "100", "abc"],
            &[CONSOLE_BREAK_HELPER_ARG, "--deadline-ms=x", "42"],
            &[
                CONSOLE_BREAK_HELPER_ARG,
                "--deadline-ms=20",
                "--console-start-ms=x",
                "42",
            ],
        ] {
            let args = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            assert_eq!(parse_helper_args(&args, 0), None, "{args:?}");
        }
        assert_eq!(run_console_break_helper(&[]), INVALID_ARGS_EXIT);
        assert_eq!(
            run_console_break_helper(&[CONSOLE_BREAK_HELPER_ARG.to_string(), "0".to_string()]),
            NO_CONSOLE_ATTACHED_EXIT
        );
    }

    #[test]
    fn console_break_helper_subprocess() {
        let Ok(raw) = std::env::var("AGYRS_WIN32_TEST_BREAK_ARGS") else {
            return;
        };
        let mut args = vec![CONSOLE_BREAK_HELPER_ARG.to_string()];
        args.extend(raw.split_ascii_whitespace().map(str::to_owned));
        std::process::exit(run_console_break_helper(&args));
    }
}
