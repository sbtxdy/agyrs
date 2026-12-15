//! Process startup environment and host lifetime observation.
use super::handle::{OwnedHandle, open_process_query, process_creation_100ns};
use super::proc_info::{query_command_line, query_image_path};
use std::ffi::c_void;
use std::io;
use std::path::Path;
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    INFINITE, OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE,
};

/// Set a process default before starting runtimes or spawning children.
pub fn set_startup_env(key: &str, value: &std::ffi::OsStr) {
    // SAFETY: std::env::set_var is always safe on Windows, including in multithreaded processes.
    unsafe { std::env::set_var(key, value) }
}

/// None means that the identified parent has already exited (including a reused PID).
fn open_parent(child: &OwnedHandle) -> io::Result<Option<OwnedHandle>> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    // SAFETY: child is a live handle and info is the correctly sized writable output structure.
    let status = unsafe {
        NtQueryInformationProcess(
            child.as_raw(),
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status < 0 || info.InheritedFromUniqueProcessId == 0 {
        return Err(io::Error::other(format!(
            "parent PID unavailable (NTSTATUS {status:#x})"
        )));
    }
    let pid = u32::try_from(info.InheritedFromUniqueProcessId).map_err(io::Error::other)?;
    // SAFETY: OpenProcess takes a PID and returns either null or an owned kernel handle.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    // SAFETY: this handle was returned by OpenProcess and has no other owner.
    let Some(parent) = (unsafe { OwnedHandle::from_raw(raw) }) else {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    };
    let child_created = process_creation_100ns(child).ok_or_else(io::Error::last_os_error)?;
    let parent_created = process_creation_100ns(&parent).ok_or_else(io::Error::last_os_error)?;
    Ok((parent_created <= child_created).then_some(parent))
}

// Older Codex packages launch `cmd /d /c bin\start-mcp.cmd` from the plugin root.
// The script leaves its cwd intact. Resolve the entire command, including any quotes,
// so a script in another directory or a hook invocation cannot match by basename.
fn is_legacy_mcp_launcher(args: &str, exe: &Path) -> bool {
    let mut target = args.trim_end();
    for _ in 0..2 {
        let Some(inner) = target.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            break;
        };
        target = inner;
    }
    if target.contains('"')
        || (!args.starts_with('"') && target.contains([' ', '\t']))
        || !Path::new(target)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("start-mcp.cmd"))
    {
        return false;
    }
    let Ok(launcher) = std::path::absolute(target) else {
        return false;
    };
    launcher
        .as_os_str()
        .eq_ignore_ascii_case(exe.with_file_name("start-mcp.cmd").as_os_str())
}

// Only skip a shell explicitly forwarding a single agyrs invocation. An interactive
// shell or a script that happens to mention agyrs can itself be the actual MCP host.
fn is_cmd_forwarder(image: &Path, command: &str, exe: &Path) -> bool {
    if !image
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe"))
    {
        return false;
    }
    let command = command.trim_start();
    let mut args = if let Some(quoted) = command.strip_prefix('"') {
        quoted.split_once('"').map(|(_, rest)| rest)
    } else {
        command
            .split_once(char::is_whitespace)
            .map(|(_, rest)| rest)
    }
    .unwrap_or("")
    .trim_start();
    while let Some((flag, rest)) = args.split_once(char::is_whitespace) {
        args = rest.trim_start();
        if flag.eq_ignore_ascii_case("/c") {
            if args.contains(['&', '|', '<', '>', '\r', '\n']) {
                return false;
            }
            if is_legacy_mcp_launcher(args, exe) {
                return true;
            }
            let target = args.trim_start_matches('"');
            return [
                exe.to_str(),
                exe.file_name().and_then(|n| n.to_str()),
                Some("agyrs"),
            ]
            .into_iter()
            .flatten()
            .any(|name| {
                target
                    .get(..name.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(name))
                    && (target.len() == name.len()
                        || target[name.len()..].starts_with([' ', '\t', '"']))
            });
        }
        if !["/d", "/s", "/q"]
            .iter()
            .any(|known| flag.eq_ignore_ascii_case(known))
        {
            break;
        }
    }
    false
}

type ProcessKey = (u32, u64);

fn process_key(process: &OwnedHandle) -> Option<ProcessKey> {
    // SAFETY: the borrowed process handle remains open for the entire query.
    let pid = unsafe { windows_sys::Win32::System::Threading::GetProcessId(process.as_raw()) };
    (pid != 0).then_some((pid, process_creation_100ns(process)?))
}

fn is_language_server(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case("language_server.exe")
        || name.eq_ignore_ascii_case("language_server_windows_x64.exe")
        || name.eq_ignore_ascii_case("language_server_windows_arm64.exe")
}

/// Associate an MCP worker and a one-shot hook with the same CLI instance.
/// The supervisor and host command wrappers can sit between them and the CLI.
pub fn host_process_identity(pid: u32) -> Option<ProcessKey> {
    let mut child = open_process_query(pid)?;
    for _ in 0..8 {
        let parent = open_parent(&child).ok()??;
        let image = query_image_path(&parent);
        if Path::new(&image).file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case("agy.exe")
                || name.eq_ignore_ascii_case("codex.exe")
                || is_language_server(name)
        }) {
            return process_key(&parent);
        }
        child = parent;
    }
    None
}

#[derive(Clone, Copy)]
enum AntigravityParent {
    Instance(ProcessKey),
    Desktop(ProcessKey),
    Standalone,
}

// Stop at the nearest instance. Another agy or language server higher in the
// tree must not connect two distinct windows through a shared desktop.
fn antigravity_parent(owner: ProcessKey, terminal: bool) -> Option<AntigravityParent> {
    let mut process = open_process_query(owner.0)?;
    if process_key(&process)? != owner {
        return None;
    }
    let image = query_image_path(&process);
    let name = Path::new(&image).file_name()?;
    if (terminal && !name.eq_ignore_ascii_case("agy.exe"))
        || (!terminal && !is_language_server(name))
    {
        return None;
    }
    for _ in 0..8 {
        let Ok(Some(parent)) = open_parent(&process) else {
            break;
        };
        let image = query_image_path(&parent);
        let name = Path::new(&image).file_name()?;
        if name.eq_ignore_ascii_case("agy.exe") || is_language_server(name) {
            return Some(AntigravityParent::Instance(process_key(&parent)?));
        }
        if name.eq_ignore_ascii_case("Antigravity.exe") {
            return Some(AntigravityParent::Desktop(process_key(&parent)?));
        }
        if name.eq_ignore_ascii_case("codex.exe") {
            break;
        }
        process = parent;
    }
    Some(AntigravityParent::Standalone)
}

fn terminal_matches(
    caller: ProcessKey,
    server: ProcessKey,
    terminal_parent: Option<AntigravityParent>,
    server_parent: Option<AntigravityParent>,
) -> bool {
    use AntigravityParent::{Desktop, Instance};
    match (terminal_parent, server_parent) {
        (None, _) | (_, None) => false,
        (Some(Instance(parent)), _) if parent == server => true,
        (_, Some(Instance(parent))) if parent == caller => true,
        (Some(Desktop(left)), Some(Desktop(right))) => left == right,
        _ => false,
    }
}

/// Allow a verified single resident to serve the same Antigravity desktop's terminal.
pub fn is_antigravity_terminal_peer(caller: ProcessKey, server: ProcessKey) -> bool {
    terminal_matches(
        caller,
        server,
        antigravity_parent(caller, true),
        antigravity_parent(server, false),
    )
}

struct WaitState {
    process: OwnedHandle,
    on_exit: Box<dyn Fn() + Send + Sync>,
}

unsafe extern "system" fn process_exited(context: *mut c_void, _: bool) {
    // SAFETY: registration owns this boxed state until synchronous unregistration finishes.
    let state = unsafe { &*context.cast::<WaitState>() };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.on_exit)()));
}

/// Dropping the registration removes the wait and joins any callback already in progress.
pub struct ParentExitWatch {
    registration: *mut c_void,
    state: Option<Box<WaitState>>,
}

// SAFETY: the process handle and its registered wait are process-wide. WaitState is Send + Sync.
unsafe impl Send for ParentExitWatch {}

impl ParentExitWatch {
    pub(super) fn register(
        process: OwnedHandle,
        on_exit: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let state = Box::new(WaitState {
            process,
            on_exit: Box::new(on_exit),
        });
        let mut registration = std::ptr::null_mut();
        // SAFETY: the process handle and the immutable boxed callback state remain live through
        // UnregisterWaitEx in Drop. An infinite timeout fires only when the process is signaled.
        if unsafe {
            RegisterWaitForSingleObject(
                &mut registration,
                state.process.as_raw(),
                Some(process_exited),
                (&raw const *state).cast(),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            registration,
            state: Some(state),
        })
    }
}

impl Drop for ParentExitWatch {
    fn drop(&mut self) {
        // SAFETY: only this guard unregisters its wait; INVALID_HANDLE_VALUE joins the callback.
        if unsafe { UnregisterWaitEx(self.registration, INVALID_HANDLE_VALUE) } == 0 {
            // Without confirmed unregistration Windows might still use both the context and handle.
            // Keep them alive on this exceptional OS error.
            std::mem::forget(self.state.take());
        }
    }
}

/// Notify once when the process that owns this stdio session exits. A hot-reload worker must
/// observe its immediate supervisor. Other sessions may skip a recognized cmd /c forwarder.
/// The callback must only signal shutdown and must never drop its own registration.
pub fn watch_parent_exit(
    skip_forwarder: bool,
    on_exit: impl Fn() + Send + Sync + 'static,
) -> io::Result<Option<ParentExitWatch>> {
    let child = open_process_query(std::process::id()).ok_or_else(io::Error::last_os_error)?;
    let mut owner = open_parent(&child)?;
    if skip_forwarder
        && let Some(parent) = &owner
        && let Ok(exe) = std::env::current_exe()
        && is_cmd_forwarder(
            Path::new(&query_image_path(parent)),
            &query_command_line(parent),
            &exe,
        )
        && let Ok(host) = open_parent(parent)
    {
        owner = host;
    }
    match owner {
        Some(process) => ParentExitWatch::register(process, on_exit).map(Some),
        None => {
            on_exit();
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn terminal_and_language_server_must_share_the_nearest_owner() {
        use AntigravityParent::{Desktop, Instance, Standalone};
        let terminal = (11, 100);
        let server = (12, 101);
        let desktop = Some(Desktop((1, 1)));
        let matches = |left, right| terminal_matches(terminal, server, left, right);
        assert!(matches(desktop, desktop));
        assert!(matches(Some(Standalone), Some(Instance(terminal))));
        assert!(matches(Some(Instance(server)), Some(Standalone)));
        assert!(!matches(Some(Instance(server)), None));
        assert!(!matches(desktop, Some(Instance((13, 102)))));
        assert!(!matches(desktop, Some(Desktop((1, 2)))));
        assert!(!matches(None, None));
    }

    #[test]
    fn recognize_only_a_forwarding_cmd_invocation() {
        let image = Path::new(r"C:\Windows\System32\cmd.exe");
        let exe = Path::new(r"C:\Program Files\agyrs.exe");
        assert!(is_cmd_forwarder(
            image,
            r#"cmd /D /s /C ""C:\Program Files\agyrs.exe" mcp""#,
            exe
        ));
        assert!(is_cmd_forwarder(image, "cmd /c agyrs mcp", exe));
        assert!(is_cmd_forwarder(image, "cmd /c agyrs", exe));
        assert!(is_cmd_forwarder(
            image,
            r"cmd /c C:\bin\agyrs.exe",
            Path::new(r"C:\bin\agyrs.exe")
        ));
        assert!(!is_cmd_forwarder(image, "cmd /c agyrs-other", exe));
        for cmd in [
            "cmd /k agyrs mcp",
            "cmd /c launch.cmd agyrs",
            "cmd /c agyrs mcp & other",
        ] {
            assert!(!is_cmd_forwarder(image, cmd, exe));
        }
    }

    #[test]
    fn legacy_codex_launcher_must_be_the_only_command_beside_the_executable() {
        let image = Path::new(r"C:\Windows\System32\cmd.exe");
        let plugin = std::env::current_dir().expect("plugin cwd");
        let exe = plugin.join("bin").join("agyrs.exe");
        for command in [
            r#""C:\Windows\system32\cmd.exe" /d /c bin\start-mcp.cmd"#,
            r#"cmd /Q /S /C "".\bin\START-MCP.CMD"""#,
            r"cmd /c ./bin/start-mcp.cmd",
        ] {
            assert!(is_cmd_forwarder(image, command, &exe), "{command}");
        }
        assert!(is_cmd_forwarder(
            image,
            r#"cmd /d /c "C:\中文 路径\bin\start-mcp.cmd""#,
            Path::new(r"C:\中文 路径\bin\agyrs.exe")
        ));
        for command in [
            r"cmd /k bin\start-mcp.cmd",
            r"cmd /c other\start-mcp.cmd",
            r"cmd /c bin\start-mcp.cmd.old",
            r"cmd /c bin\start-mcp.cmd hook-codex SessionStart",
            r"cmd /c call bin\start-mcp.cmd",
            r"cmd /c bin\start-mcp.cmd & echo done",
            r#"cmd /c "bin\start-mcp.cmd" | other"#,
        ] {
            assert!(!is_cmd_forwarder(image, command, &exe), "{command}");
        }
    }

    #[test]
    fn registered_wait_notifies_on_exit_and_disarms_on_drop() {
        for disarm in [false, true] {
            let mut child = Command::new("cmd.exe")
                .args(["/d", "/q"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(super::super::CREATE_NO_WINDOW)
                .spawn()
                .expect("start child");
            let process = super::super::handle::open_process_query(child.id()).expect("open child");
            let parent = open_parent(&process)
                .expect("find parent")
                .expect("test process alive");
            assert_eq!(
                process_creation_100ns(&parent),
                super::super::process_creation_time_100ns(std::process::id())
            );
            // Open a handle with the synchronization right used by real parent watches.
            // SAFETY: `OpenProcess` with query and synchronize rights is safe for a live child PID.
            let raw_process = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    child.id(),
                )
            };
            // SAFETY: Non-null `raw_process` is a new, exclusively owned process handle from `OpenProcess`.
            let process = unsafe { OwnedHandle::from_raw(raw_process) }.expect("watch child");
            let (tx, rx) = mpsc::channel();
            let mut watch = Some(
                ParentExitWatch::register(process, move || {
                    let _ = tx.send(());
                })
                .expect("register"),
            );
            if disarm {
                drop(watch.take());
            }
            drop(child.stdin.take());
            child.wait().expect("child exits");
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), !disarm);
        }
    }
}
