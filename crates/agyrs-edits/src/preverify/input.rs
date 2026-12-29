//! Safe workspace reads for the private test copies. The caller pins the workspace root.
use agyrs_core::ignore_rules::{RootIgnore, STANDARD_IGNORE_FILENAMES};
use agyrs_core::paths::{default_ignored_dir, is_windows_reserved_device_path, to_windows_io_path};
use agyrs_core::workspace::repo::MAX_INDEXED_FILE_BYTES;
use agyrs_win32::win32;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

fn restricted_name(name: &str) -> bool {
    // Match device stems before extension handling, including spaces before
    // the dot and the superscript aliases recognized by Windows.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    if is_windows_reserved_device_path(stem)
        || stem == "clock$"
        || stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|port| matches!(port, "0" | "¹" | "²" | "³"))
    {
        return true;
    }
    // Keep credentials and another writer's staging entries out of the copy.
    [
        ".agy-",
        ".env",
        "credential",
        "secret",
        "passw",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        "private_key",
        "private-key",
        "privatekey",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "accesstoken",
        "auth_token",
        "auth-token",
        "authtoken",
        "密钥",
        "私钥",
        "凭据",
        "密码",
    ]
    .into_iter()
    .any(|token| name.contains(token))
        || name.split('.').any(|part| {
            matches!(
                part,
                "env"
                    | "token"
                    | "tokens"
                    | "key"
                    | "keys"
                    | "pem"
                    | "pfx"
                    | "p12"
                    | "jks"
                    | "keystore"
                    | "netrc"
                    | "pypirc"
                    | "npmrc"
            )
        })
}

pub(super) fn validate_path(path: &str) -> Result<(), String> {
    if path.len() > 32760
        || path.split('/').count() > 128
        || path.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with(['.', ' '])
                || part.encode_utf16().count() > 255
                || part
                    .chars()
                    .any(|c| c.is_control() || r#"\:*?"<>|"#.contains(c))
                || restricted_name(&part.to_ascii_lowercase())
        })
    {
        return Err(
            "Expected a safe, non-hidden, workspace-relative input with forward slashes".into(),
        );
    }
    Ok(())
}

fn existing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    }
}

fn git_directory(dir: &Path) -> io::Result<bool> {
    let Some(marker) = existing(to_windows_io_path(&dir.join(".git")).symlink_metadata())? else {
        return Ok(false);
    };
    if marker.is_file() {
        return Err(io::Error::other(
            "Preverification does not support a .git file (linked worktree or submodule)",
        ));
    }
    if !marker.is_dir() {
        return Err(io::Error::other(
            "Expected a local .git directory without links",
        ));
    }
    Ok(true)
}

/// A subdirectory cwd can omit inherited ignore rules when the client supplies
/// no roots. Inspect only marker metadata, never a pointer or files above cwd.
pub(super) fn check_workspace(root: &Path) -> Result<(), String> {
    for dir in root.ancestors() {
        if git_directory(dir).map_err(|err| format!("Cannot validate Git workspace: {err}"))? {
            if dir != root {
                return Err("Use the Git workspace root as cwd so preverification can apply all ignore rules.".into());
            }
            break;
        }
    }
    Ok(())
}

fn git_exclude(dir: &Path) -> io::Result<Option<File>> {
    if !git_directory(dir)? {
        return Ok(None);
    }
    let git = dir.join(".git");
    let _git = win32::pin_directory(&to_windows_io_path(&git))
        .map_err(|err| io::Error::other(format!("Cannot pin local .git directory: {err}")))?;
    let info = git.join("info");
    let Some(_info) = existing(win32::pin_directory(&to_windows_io_path(&info)))? else {
        return Ok(None);
    };
    existing(win32::pin_plain_file(&to_windows_io_path(
        &info.join("exclude"),
    )))
}

fn load_rules(dir: &Path, overrides_only: bool) -> io::Result<RootIgnore> {
    let mut files = Vec::new();
    if !overrides_only && let Some(file) = git_exclude(dir)? {
        files.push(file);
    }
    for &name in STANDARD_IGNORE_FILENAMES {
        if overrides_only && name == ".gitignore" {
            continue;
        }
        if let Some(file) = existing(win32::pin_plain_file(&to_windows_io_path(&dir.join(name))))? {
            files.push(file);
        }
    }
    RootIgnore::from_pinned_files(dir, files)
}

/// Keep every existing ancestor and the file stable until commitment ends.
pub(super) struct Pin {
    file: File,
    _parents: Vec<File>,
}

fn open(root: &Path, path: &str, target: bool) -> io::Result<Option<Pin>> {
    let mut parents = Vec::new();
    let mut rules = Vec::new();
    let mut current = root.to_owned();
    let mut missing = false;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let dir = parts.peek().is_some();
        if !missing {
            rules.push(load_rules(&current, false)?);
        }
        current.push(part);
        let (local, prior) = rules.split_last().expect("root rules loaded");
        let ancestors: Vec<_> = prior.iter().collect();
        if (dir
            && default_ignored_dir(part)
            && !load_rules(root, true)?.allows_default_dir(&current))
            || local.is_ignored_entry(&current, dir, &ancestors)
        {
            return Err(io::Error::other("Ignored preverification input"));
        }
        if missing {
            continue;
        }
        let io_path = to_windows_io_path(&current);
        let handle = existing(if dir {
            win32::pin_directory(&io_path)
        } else {
            win32::pin_plain_file(&io_path)
        })?;
        let Some(handle) = handle else {
            missing = true;
            continue;
        };
        // With each component pinned, the canonical leaf must agree exactly
        // with the request, including on-disk case and expanded 8.3 names.
        if io_path.canonicalize()?.file_name() != current.file_name() {
            return Err(io::Error::other(
                "Input spelling does not match its disk name",
            ));
        }
        if dir {
            parents.push(handle);
        } else {
            let meta = handle.metadata()?;
            if meta.len() > MAX_INDEXED_FILE_BYTES {
                return Err(io::Error::other("Preverification input exceeds 8 MiB"));
            }
            if target && meta.permissions().readonly() {
                return Err(io::Error::other("Read-only preverification target"));
            }
            return Ok(Some(Pin {
                file: handle,
                _parents: parents,
            }));
        }
    }
    Ok(None)
}

fn checked_open(root: &Path, path: &str, target: bool) -> Result<Option<Pin>, String> {
    validate_path(path)?;
    open(root, path, target).map_err(|err| format!("{path}: {err}"))
}

pub(super) fn pin_dependency(root: &Path, path: &str) -> Result<Pin, String> {
    checked_open(root, path, false)?.ok_or_else(|| format!("Missing preverification input: {path}"))
}

pub(super) fn read(root: &Path, path: &str, target: bool) -> Result<Option<Vec<u8>>, String> {
    let Some(pin) = checked_open(root, path, target)? else {
        return Ok(None);
    };
    let before = win32::file_snapshot(&pin.file)
        .ok_or_else(|| format!("Cannot inspect preverification input: {path}"))?;
    let mut bytes = Vec::with_capacity(before.len.min(MAX_INDEXED_FILE_BYTES) as usize);
    (&pin.file)
        .take(MAX_INDEXED_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{path}: {err}"))?;
    // Sharing is stream-specific on Windows. An ADS can appear during a
    // read even while writes to the default stream are excluded.
    win32::check_plain_file(&pin.file).map_err(|err| format!("{path}: {err}"))?;
    if before.len > MAX_INDEXED_FILE_BYTES
        || before.len != bytes.len() as u64
        || win32::file_snapshot(&pin.file) != Some(before)
    {
        return Err(format!("Input changed during capture: {path}"));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
