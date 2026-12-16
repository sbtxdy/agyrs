//! Codex package identity and short-lived launch guards for managed cache versions.

use agyrs_core::limits::{HostKind, HostProfile};
use agyrs_core::paths::{get_home_dir, is_windows_unc_path, strip_windows_verbatim};
use agyrs_win32::win32;
use std::fs::{self, File};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const CACHE: &str = "plugins/cache/agyrs-local/agyrs";
const BINARY: &str = "bin/agyrs.exe";

// The release script emits X.Y.Z-local.REVISION.h<12 hex digits>. Accept a version
// component only, never a client-selected path to an executable.
fn valid_version(version: &str) -> bool {
    let Some((series, build)) = version.split_once("-local.") else {
        return false;
    };
    let Some((revision, hash)) = build.split_once(".h") else {
        return false;
    };
    let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    series.split('.').count() == 3
        && series.split('.').all(decimal)
        && decimal(revision)
        && hash.len() == 12
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && version.len() <= 255
}

pub(super) fn validate(version: &str, sha: Option<&str>) -> Result<(), &'static str> {
    if !valid_version(version) {
        return Err("--codex-version requires an agyrs-local package version");
    }
    if !sha.is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err("--codex-version requires --expected-sha256 with 64 hex digits");
    }
    Ok(())
}

pub(super) fn cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| get_home_dir().map(|home| home.join(".codex")))?;
    let home = strip_windows_verbatim(home);
    (home.is_absolute() && !is_windows_unc_path(&home.to_string_lossy())).then(|| home.join(CACHE))
}

pub(super) fn in_managed_cache(path: &Path) -> bool {
    agyrs_core::paths::canonicalize_best_effort(path)
        .ancestors()
        .any(|ancestor| ancestor.ends_with(CACHE))
}

pub(super) fn cli_package_root() -> Option<PathBuf> {
    let exe = fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let root = exe.ancestors().nth(2)?;
    (valid_version(root.file_name()?.to_str()?) && in_managed_cache(root))
        .then(|| strip_windows_verbatim(root.to_owned()))
}

pub(super) fn managed_cache(exe: &Path) -> Option<PathBuf> {
    if HostProfile::environment_override()?.kind != HostKind::Codex {
        return None;
    }
    let cache = cache_dir()?;
    // Validate the original package while it is still installed. Codex can remove
    // its previous version before requesting the next handoff.
    pin_package(&cache, exe).ok()?;
    Some(cache)
}

fn pin_file(path: &Path) -> io::Result<File> {
    const FILE_SHARE_READ: u32 = 1;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("invalid Codex package file"));
    }
    Ok(file)
}

fn pin_directory(path: &Path) -> io::Result<File> {
    win32::pin_directory(path).map_err(|err| {
        if err.kind() == io::ErrorKind::PermissionDenied {
            io::Error::new(
                err.kind(),
                "Codex package directory is inaccessible or redirected",
            )
        } else {
            err
        }
    })
}

fn pin_package(cache: &Path, exe: &Path) -> io::Result<Vec<File>> {
    let invalid = || io::Error::other("expected a managed agyrs Codex package");
    let exe = strip_windows_verbatim(exe.to_path_buf());
    let root = exe.ancestors().nth(2).ok_or_else(invalid)?;
    // Pin the original path before canonicalizing it. Resolving a junction first
    // would skip the reparse-point checks on the managed directory chain.
    let mut guards = Vec::new();
    for dir in cache
        .ancestors()
        .take(Path::new(CACHE).components().count() + 1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        guards.push(pin_directory(dir)?);
    }
    guards.push(pin_directory(root)?);
    let canonical_root = fs::canonicalize(root)?;
    let version = canonical_root
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(invalid)?;
    if !valid_version(version)
        || canonical_root.parent() != Some(fs::canonicalize(cache)?.as_path())
    {
        return Err(invalid());
    }
    guards.push(pin_directory(&root.join(".codex-plugin"))?);
    let manifest = pin_file(&root.join(".codex-plugin/plugin.json"))?;
    if manifest.metadata()?.len() > 64 * 1024 {
        return Err(invalid());
    }
    let metadata: serde_json::Value = serde_json::from_reader(io::BufReader::new(&manifest))?;
    if metadata["name"] != "agyrs" || metadata["version"] != version {
        return Err(invalid());
    }
    guards.push(manifest);
    guards.push(pin_directory(&root.join("bin"))?);
    guards.push(pin_file(&exe)?);
    if fs::canonicalize(&exe)? != fs::canonicalize(root.join(BINARY))? {
        return Err(invalid());
    }
    Ok(guards)
}

pub(super) fn pin_image(
    cache: &Path,
    exe: &Path,
    expected: Option<String>,
) -> io::Result<(Vec<File>, Option<String>)> {
    let guards = pin_package(cache, exe)?;
    let digest = expected
        .as_ref()
        .map(|_| agyrs_core::rev::sha256_file(exe))
        .transpose()?;
    if let (Some(digest), Some(expected)) = (&digest, &expected)
        && !digest.eq_ignore_ascii_case(expected)
    {
        return Err(io::Error::other(
            "Codex package SHA-256 mismatch before launch",
        ));
    }
    Ok((guards, digest))
}
