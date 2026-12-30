//! Only fixed, native preverification commands may run against a private copy.
use agyrs_core::paths::{
    has_windows_ntfs_ads, is_windows_reserved_device_path, strip_windows_verbatim_if_short,
};
use agyrs_verify::runner::VERIFY_MAX_CAPTURE_BYTES;
use agyrs_win32::win32::{
    OverlappedPipe, PipeEventSink, PipeRearmHandle, SpawnSpec, SpawnedProcess,
    file_identity_and_links, file_snapshot, pin_directory, register_overlapped_pipe,
    wait_process_handle,
};
use parking_lot::Mutex;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Write;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const MAX_TAP_BYTES: usize = 2 * 1024 * 1024;
const MAX_FORMAT_BYTES: usize = 2 * 1024 * 1024;
const FILE_SHARE_READ: u32 = 1;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub(super) struct Output {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) exit_code: i32,
    pub(super) tool: String,
}

pub(super) fn validate_test(test: &str) -> Result<(), String> {
    if test.len() > 240 {
        return Err("preverify.test must be at most 240 bytes.".into());
    }
    if !test.ends_with(".mjs") {
        return Err("preverify.test must end in .mjs.".into());
    }
    if test.starts_with('-') {
        return Err("preverify.test cannot start with '-'.".into());
    }
    if !test
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-_/".contains(&b))
    {
        return Err(
            "preverify.test allows only ASCII letters, digits and . - _ / characters.".into(),
        );
    }
    super::input::validate_path(test).map_err(|err| format!("preverify.test: {err}"))
}

pub(super) fn argv(test: &str) -> [&str; 8] {
    [
        "--permission",
        "--allow-fs-read=.",
        "--test",
        "--test-isolation=none",
        "--test-reporter=tap",
        "--test-reporter-destination=stderr",
        "--",
        test,
    ]
}

/// Retain the image and every directory name through execution or the locked
/// commit check. No lookup by bare executable name ever reaches CreateProcess.
pub(super) struct PinnedTool {
    program: PathBuf,
    tool: String,
    _handles: Vec<File>,
}

pub(super) type NodePin = PinnedTool;

impl PinnedTool {
    pub(super) fn tool(&self) -> &str {
        &self.tool
    }

    fn command(&self, cwd: &Path, args: Vec<String>, has_stdin: bool) -> Result<SpawnSpec, String> {
        Ok(SpawnSpec {
            executable: self.program.clone(),
            args,
            cwd: cwd.to_owned(),
            env: vec![(
                "SystemRoot".into(),
                env::var("SystemRoot").map_err(|_| "Invalid SystemRoot.")?,
            )],
            has_stdin,
            merge_stderr: false,
            use_job: true,
        })
    }
}

fn local_directory(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && path
            .to_str()
            .is_some_and(|s| !has_windows_ntfs_ads(s) && !is_windows_reserved_device_path(s))
        && !path.components().any(|c| matches!(c, Component::ParentDir))
}

fn directory_id(path: &Path) -> Result<(u32, u64), String> {
    let id = file_identity_and_links(path, true).map_err(|_| "Cannot identify tool directory.")?;
    if id.file_index == 0 {
        return Err("Missing tool directory identity.".into());
    }
    Ok((id.volume_serial, id.file_index))
}

fn open_image(path: &Path) -> Result<File, String> {
    File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| "Cannot pin executable for preverification.".into())
}

fn pin_from_path(
    workspace: &Path,
    root: Option<&Path>,
    name: &str,
    path: &OsStr,
) -> Result<PinnedTool, String> {
    // Only absolute local PATH entries participate. Validate the first matching
    // image there and reject an unsafe match without falling through to another.
    let dir = env::split_paths(path)
        .filter(|dir| local_directory(dir))
        .find(|dir| dir.join(name).is_file())
        .ok_or_else(|| format!("Preverification needs {name} on the trusted PATH."))?;
    let project = directory_id(workspace)?;
    let copy = root.map(directory_id).transpose()?;
    let current = directory_id(&env::current_dir().map_err(|_| "Missing working directory.")?)?;
    let mut handles = Vec::new();
    // Compare directory identities, including 8.3 aliases and alternate drive names.
    for ancestor in dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        handles.push(pin_directory(ancestor).map_err(|err| {
            let reason = match err.raw_os_error() {
                Some(code) => format!("{:?} (Windows error {code})", err.kind()),
                None => "expected a directory without reparse points".into(),
            };
            format!(
                "Cannot pin trusted tool directory '{}' for {name}: {reason}. Put a trusted installation with accessible parent directories first on PATH before starting MCP.",
                ancestor.display()
            )
        })?);
        let id = directory_id(ancestor)?;
        if id == project || Some(id) == copy || (ancestor == dir && id == current) {
            return Err(
                "Executable must be outside the project, copy and current directory.".into(),
            );
        }
    }
    let dir =
        strip_windows_verbatim_if_short(fs::canonicalize(&dir).map_err(|_| "Missing tool path.")?);
    if !local_directory(&dir) {
        return Err("Expected a local tool directory.".into());
    }
    let program = dir.join(name);
    let mut file = open_image(&program)?;
    let metadata = file
        .metadata()
        .map_err(|_| "Missing executable metadata.")?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        // rustup dispatches on argv[0]. Only its pinned sibling alias is supported.
        if name != "rustfmt.exe"
            || fs::read_link(&program).ok().as_deref() != Some(Path::new("rustup.exe"))
            || !file_identity_and_links(&program, false).is_ok_and(|link| link.n_links == 1)
        {
            return Err("Unsupported executable reparse point.".into());
        }
        handles.push(file);
        file = open_image(&dir.join("rustup.exe"))?;
    }
    let snapshot = file_snapshot(&file).ok_or("Missing executable fingerprint.")?;
    let [volume, id, changed] = snapshot
        .change_stamp
        .ok_or("Missing executable identity.")?;
    if !snapshot.is_file
        || snapshot.len == 0
        || file
            .metadata()
            .map_err(|_| "Missing tool metadata.")?
            .file_attributes()
            & FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    {
        return Err("Expected a regular executable.".into());
    }
    let actual = file_identity_and_links(&program, true)
        .map_err(|_| "Cannot confirm executable identity.")?;
    if u64::from(actual.volume_serial) != volume || actual.file_index != id || actual.n_links != 1 {
        return Err("Ambiguous executable identity.".into());
    }
    handles.push(file);
    let path = program.to_str().ok_or("Invalid executable path.")?;
    if serde_json::to_string(path)
        .map_err(|_| "Invalid executable path.")?
        .len()
        > 400
    {
        return Err("Executable path is too long.".into());
    }
    let tool = format!(
        "{path}|{volume}:{id}:{}:{}:{changed}",
        snapshot.len, snapshot.modified_100ns
    );
    Ok(PinnedTool {
        program,
        tool,
        _handles: handles,
    })
}

fn pin_tool(workspace: &Path, root: Option<&Path>, name: &str) -> Result<PinnedTool, String> {
    let path = env::var_os("PATH").ok_or("Missing trusted PATH.")?;
    pin_from_path(workspace, root, name, &path)
}

pub(super) fn pin_node(workspace: &Path) -> Result<NodePin, String> {
    pin_tool(workspace, None, "node.exe")
}

async fn prepare(
    workspace: &Path,
    root: &Path,
    name: &'static str,
    cancel: Option<&CancellationToken>,
) -> Result<PinnedTool, String> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err("cancelled".into());
    }
    let workspace = workspace.to_owned();
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        if !local_directory(&root) || directory_id(&workspace)? == directory_id(&root)? {
            return Err("Preverification requires a private working copy.".into());
        }
        pin_tool(&workspace, Some(&root), name)
    })
    .await
    .map_err(|_| "Failed to resolve preverification tool.")?
}

// The shared IOCP reader drains both pipes without occupying a blocking
// worker per stream. Only a real EOF proves a complete, untruncated result.
type Completion = oneshot::Sender<Result<Vec<u8>, String>>;

struct Capture {
    limit: usize,
    bytes: Mutex<Vec<u8>>,
    done: Mutex<Option<Completion>>,
}

impl Capture {
    fn new(limit: usize, done: Completion) -> Self {
        Self {
            limit,
            bytes: Mutex::new(Vec::new()),
            done: Mutex::new(Some(done)),
        }
    }

    fn finish(&self, result: Result<Vec<u8>, String>) {
        if let Some(tx) = self.done.lock().take() {
            let _ = tx.send(result);
        }
    }

    fn append(&self, chunk: &[u8]) -> bool {
        let mut bytes = self.bytes.lock();
        if chunk.len() > self.limit - bytes.len() {
            self.finish(Err("output_limit".into()));
            return false;
        }
        bytes.extend_from_slice(chunk);
        true
    }
}

impl PipeEventSink for Capture {
    fn on_armed(&self) {}

    fn on_data(&self, chunk: &[u8], _: PipeRearmHandle) -> bool {
        self.append(chunk)
    }

    fn on_eof(&self) {
        self.finish(Ok(std::mem::take(&mut *self.bytes.lock())));
    }

    fn on_interrupted(&self) {
        self.finish(Err("Incomplete preverification output.".into()));
    }
}

async fn capture(pipe: OverlappedPipe, limit: usize) -> Result<Vec<u8>, String> {
    let (tx, rx) = oneshot::channel();
    let _reader = register_overlapped_pipe(pipe, Box::new(Capture::new(limit, tx)))
        .map_err(|_| "Failed to register preverification output.")?;
    rx.await.map_err(|_| "Lost preverification output.")?
}

async fn collect(
    child: SpawnedProcess,
    input: Option<&[u8]>,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    let job = child.job.ok_or("Missing preverification job.")?;
    let stderr = child.stderr.ok_or("Missing stderr pipe.")?;
    // Queue the optional writer before the waiter. Even a single blocking
    // worker can write an entire formatter input while IOCP drains its output.
    let (writer, stdout_limit) = if let Some(input) = input {
        let mut stdin = child.stdin.ok_or("Missing stdin pipe.")?;
        let input = input.to_vec();
        let task = tokio::task::spawn_blocking(move || stdin.write_all(&input));
        (Some(task), MAX_FORMAT_BYTES)
    } else {
        (None, VERIFY_MAX_CAPTURE_BYTES)
    };
    let send = async move {
        if let Some(task) = writer {
            task.await
                .map_err(|_| "Formatter input worker failed.")?
                .map_err(|_| "Formatter input incomplete.")?;
        }
        Ok(())
    };
    // Only the process handle goes to the waiter. The async future owns the
    // kill-on-close job so abort, timeout and pipe errors all close the tree.
    let handle = child.process_handle;
    let mut waiter = tokio::task::spawn_blocking(move || wait_process_handle(&handle));
    let wait = async {
        let exit = (&mut waiter).await;
        // A descendant may still hold a pipe writer after the primary exits.
        drop(job);
        exit.map_err(|_| "Preverification wait worker failed.")?
            .map(|code| code as i32)
            .map_err(|_| "Preverification wait failed.".to_string())
    };
    let collect = async {
        let (code, (), stdout, stderr) = tokio::try_join!(
            wait,
            send,
            capture(child.stdout, stdout_limit),
            capture(stderr, MAX_TAP_BYTES)
        )?;
        Ok((code, stdout, stderr))
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled".into()),
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => Err("timed_out".into()),
        output = collect => output,
    };
    if result.is_err() && !waiter.is_finished() {
        // Job termination is asynchronous. Reap before releasing the copy.
        let _ = tokio::time::timeout(Duration::from_secs(1), waiter).await;
    }
    result
}

async fn execute(
    pin: PinnedTool,
    command: SpawnSpec,
    input: Option<&[u8]>,
    timeout_ms: u64,
    cancel: Option<&CancellationToken>,
) -> Result<Output, String> {
    let cancel = cancel.cloned().unwrap_or_default();
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let child = super::disk(|| command.spawn_managed())
        .map_err(|e| format!("Preverification launch failed: {e}"))?;
    let (exit_code, stdout, stderr) = collect(child, input, timeout_ms, &cancel).await?;
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    Ok(Output {
        stdout,
        stderr,
        exit_code,
        tool: pin.tool,
    })
}

pub(super) async fn run(
    workspace: &Path,
    root: &Path,
    test: &str,
    timeout_ms: u64,
    cancel: Option<&CancellationToken>,
) -> Result<Output, String> {
    validate_test(test)?;
    super::validate_timeout(timeout_ms)?;
    let pin = prepare(workspace, root, "node.exe", cancel).await?;
    let command = pin.command(root, argv(test).map(str::to_owned).into(), false)?;
    execute(pin, command, None, timeout_ms, cancel).await
}

pub(super) async fn run_formatter(
    workspace: &Path,
    root: &Path,
    label: &str,
    args: &[OsString],
    input: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, String> {
    let name = match (label, args) {
        ("rustfmt", [flag, config, emit, stdout])
            if flag == "--config-path"
                && Path::new(config).is_absolute()
                && emit == "--emit"
                && stdout == "stdout" =>
        {
            "rustfmt.exe"
        }
        ("gofmt", []) => "gofmt.exe",
        _ => return Err("Unsupported preverification formatter.".into()),
    };
    let pin = prepare(workspace, root, name, cancel).await?;
    // Rustup must never resolve a toolchain override from the project or copy.
    let cwd = pin.program.parent().ok_or("Missing formatter directory.")?;
    let args = args
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or("Invalid formatter argument.")
        })
        .collect::<Result<_, _>>()?;
    let mut command = pin.command(cwd, args, true)?;
    if label == "rustfmt" {
        command.env.push(("RUSTUP_AUTO_INSTALL".into(), "0".into()));
        for key in ["USERPROFILE", "RUSTUP_HOME", "CARGO_HOME"] {
            if let Some(value) = env::var_os(key) {
                command.env.push((
                    key.into(),
                    value
                        .into_string()
                        .map_err(|_| "Invalid rustup environment.")?,
                ));
            }
        }
    }
    let output = execute(pin, command, Some(input.as_bytes()), 10_000, cancel).await?;
    if output.exit_code != 0 {
        return Err(format!("{label} exited with code {}.", output.exit_code));
    }
    Ok(output.stdout)
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
