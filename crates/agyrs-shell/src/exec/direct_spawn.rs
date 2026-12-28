//! Safety checks for explicit native `.cmd`/`.bat` argv requests.
//!
//! Batch shims run through `cmd.exe` only after their argv, working directory, environment and
//! command-line representation pass the bounded checks below. Free-form shell commands are
//! prepared by their selected runtime module.

use crate::env::is_windowsapps_dir;
use crate::exec::runner::LaunchRequest;
use crate::shared::win_path::{has_drive_root_prefix, is_symlink_or_reparse_point};
use crate::win32::{SpawnSpec, build_cmd_batch_command_line};
use agyrs_core::paths::{
    has_windows_ntfs_ads, is_windows_reserved_device_path, strip_windows_verbatim,
};
use std::fs::File;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Safety-checked execution plan for an explicit `.cmd`/`.bat` argv request.
#[derive(Debug, Clone)]
pub(crate) enum DirectSpawnPlan {
    Batch {
        spec: SpawnSpec,
        batch_path: PathBuf,
    },
}

pub(super) fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

// Reject aliases and reparse points when bypassing a launcher or resolving an
// explicit path. Check read and execute access on the same handle as the image.
pub(super) fn open_local_exe(path: &Path) -> Option<(File, PathBuf)> {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_EXECUTE: u32 = 0x0020;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let raw = path.to_str()?;
    if !has_drive_root_prefix(raw)
        || !path.extension()?.eq_ignore_ascii_case("exe")
        || has_windows_ntfs_ads(raw)
        || is_windows_reserved_device_path(raw)
        || is_windowsapps_dir(path.parent()?)
    {
        return None;
    }
    let target = std::fs::canonicalize(path).ok()?;
    let plain = strip_windows_verbatim(target.clone());
    if !plain
        .to_str()?
        .eq_ignore_ascii_case(&raw.replace('/', "\\"))
    {
        return None;
    }
    let mut file = File::options()
        .access_mode(GENERIC_READ | FILE_EXECUTE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || is_symlink_or_reparse_point(&metadata) {
        return None;
    }
    let mut magic = [0; 2];
    file.read_exact(&mut magic).ok()?;
    (magic == *b"MZ").then_some((file, target))
}

fn resolve_cmd_executable_for_batch(env: &[(String, String)]) -> Option<PathBuf> {
    // Only the explicit native argv path calls this. Never fall back to the host environment.
    let cmd_exe = PathBuf::from(env_value(env, "COMSPEC")?.trim());
    (has_drive_root_prefix(cmd_exe.to_str()?)
        && cmd_exe.file_name()?.eq_ignore_ascii_case("cmd.exe")
        && cmd_exe.is_file())
    .then_some(cmd_exe)
}

pub(super) fn prepare_batch_shim_plan(
    req: &LaunchRequest,
    batch_path: PathBuf,
    args: Vec<String>,
) -> Result<DirectSpawnPlan, String> {
    let cwd_raw = req.cwd.to_string_lossy();
    if cwd_raw.starts_with(r"\\") || cwd_raw.starts_with("//") {
        return Err("cwd must be a local drive path".into());
    }
    if cwd_raw.encode_utf16().count() >= 248 {
        return Err("cwd must be shorter than 248 UTF-16 code units".into());
    }
    if args.iter().any(|a| a.contains('%')) && env_value(&req.env, "CD").is_some() {
        return Err("arguments containing '%' require an unset CD environment variable".into());
    }
    let cmd_exe = resolve_cmd_executable_for_batch(&req.env)
        .ok_or("COMSPEC must point to a local cmd.exe")?;
    // The builder reports only the violated constraint, never the supplied paths or argv.
    build_cmd_batch_command_line(&cmd_exe, &batch_path, &args).map_err(|err| err.to_string())?;

    Ok(DirectSpawnPlan::Batch {
        spec: SpawnSpec {
            executable: cmd_exe,
            args,
            cwd: req.cwd.clone(),
            env: req.env.clone(),
            has_stdin: req.stdin.is_some(),
            merge_stderr: req.options.effective_merge_stderr(),
            use_job: true,
        },
        batch_path,
    })
}
