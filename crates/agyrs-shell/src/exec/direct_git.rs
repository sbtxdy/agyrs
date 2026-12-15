//! Git for Windows' cmd/bin launchers prepend three PATH entries and initialize
//! MSYSTEM and PLINK_PROTOCOL. Only bypass a matching UCRT64 launcher after normal
//! PATH lookup. Keep these per-launch checks outside the shared PATH cache.

use crate::env::{is_windowsapps_dir, merge_extra_env_case_insensitive};
use crate::exec::direct_spawn::{env_value, open_local_exe};
use crate::shared::win_path::{has_drive_root_prefix, is_symlink_or_reparse_point};
use crate::win32::SpawnSpec;
use memchr::memmem;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

// Release builds put the version resource near the end, ahead of the signature.
// Unknown layouts (including a larger wrapper) simply keep the original executable.
const PROBE_BYTES: u64 = 64 * 1024;

fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn git_version_resource(image: &[u8]) -> Option<&[u8]> {
    // VS_VERSIONINFO has three WORDs before the UTF-16 key. Compare the complete
    // resource, including the fixed version fields and Git for Windows branding.
    let key = memmem::find(image, &wide("VS_VERSION_INFO\0"))?;
    let resource = image.get(key.checked_sub(6)?..)?;
    let len = u16::from_le_bytes([resource[0], resource[1]]);
    let resource = resource.get(..usize::from(len))?;
    memmem::find(resource, &wide("Git for Windows\0"))?;
    memmem::find(resource, &wide("ProductVersion\0"))?;
    Some(resource)
}

fn git_image(path: &Path, wrapper: bool) -> Option<(PathBuf, Vec<u8>)> {
    let (mut file, target) = open_local_exe(path)?;
    let len = file.metadata().ok()?.len();
    if (len <= PROBE_BYTES) != wrapper {
        return None;
    }
    let offset = len.saturating_sub(PROBE_BYTES);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = vec![0; (len - offset) as usize];
    file.read_exact(&mut bytes).ok()?;
    Some((target, bytes))
}

fn plain_metadata(path: &Path) -> Option<fs::Metadata> {
    let metadata = fs::symlink_metadata(path).ok()?;
    (!is_symlink_or_reparse_point(&metadata)).then_some(metadata)
}

pub(crate) struct DirectGit {
    pub(crate) executable: PathBuf,
    pub(crate) target: PathBuf,
}

impl DirectGit {
    pub(crate) fn eligible_args<'a>(name: &str, args: &'a [String]) -> Option<&'a [String]> {
        // The wrapper returns without waiting for 'git gui'. Explicit paths and
        // aliases (including links named something else) must retain argv[0].
        let git = name.eq_ignore_ascii_case("git") || name.eq_ignore_ascii_case("git.exe");
        (git && !args
            .first()
            .is_some_and(|arg| arg.eq_ignore_ascii_case("gui")))
        .then_some(args)
    }

    /// Mirrors git-for-windows/MINGW-packages mingw-w64-git/git-wrapper.c
    /// setup_environment for an existing HOME. On any miss, leave env untouched.
    pub(crate) fn resolve(
        wrapper: &Path,
        env: &mut Vec<(String, String)>,
        args: &[String],
    ) -> Option<Self> {
        let dir = wrapper.parent()?;
        let name = dir.file_name()?;
        if !wrapper.file_name()?.eq_ignore_ascii_case("git.exe")
            || !(name.eq_ignore_ascii_case("cmd") || name.eq_ignore_ascii_case("bin"))
            || !has_drive_root_prefix(wrapper.to_str()?)
            || is_windowsapps_dir(dir)
        {
            return None;
        }
        let root = dir.parent()?;
        let home = env_value(env, "HOME")?;
        let path = env_value(env, "PATH")?;
        if !has_drive_root_prefix(home)
            || root.to_str()?.encode_utf16().count() + 20 >= 4096
            || home.contains([';', '/'])
            || home.encode_utf16().count() + 7 >= 4096
            || path.is_empty()
            || env_value(env, "MSYSTEM").is_some_and(|s| s != "UCRT64")
            || env_value(env, "GIT_EXEC_PATH").is_some()
            || env_value(env, "MSYS").is_some()
        {
            return None;
        }
        let ucrt = root.join("ucrt64");
        let bin = ucrt.join("bin");
        let usr = root.join("usr");
        let usr_bin = usr.join("bin");
        let etc = root.join("etc");
        let executable = bin.join("git.exe");
        // The UCRT64 path is longer than cmd\git.exe. Fall back before changing
        // either the target or the launcher's environment if argv no longer fits.
        if !SpawnSpec::win32_command_line_fits(executable.to_str()?, args) {
            return None;
        }
        for directory in [root, dir, &ucrt, &bin, &etc, &usr, &usr_bin] {
            if !plain_metadata(directory)?.is_dir() {
                return None;
            }
        }
        if !plain_metadata(&usr_bin.join("sh.exe"))?.is_file()
            || etc.join("git-bash.config").try_exists().ok()?
        {
            return None;
        }
        let (_, launcher) = git_image(wrapper, true)?;
        memmem::find(&launcher, &wide("UCRT64\0MSYSTEM\0PLINK_PROTOCOL\0"))?;
        let (target, image) = git_image(&executable, false)?;
        if git_version_resource(&launcher)? != git_version_resource(&image)? {
            return None;
        }
        let bin = bin.to_str()?.replace('/', "\\");
        let usr_bin = usr_bin.to_str()?.replace('/', "\\");
        let home_bin = Path::new(home).join("bin");
        let path = format!("{bin};{usr_bin};{};{path}", home_bin.to_str()?);
        if path.encode_utf16().count() >= 32_767 {
            return None;
        }
        let mut overrides = vec![("PATH".into(), path), ("MSYSTEM".into(), "UCRT64".into())];
        if env_value(env, "PLINK_PROTOCOL").is_none() {
            overrides.push(("PLINK_PROTOCOL".into(), "ssh".into()));
        }
        merge_extra_env_case_insensitive(env, &overrides);
        Some(Self { executable, target })
    }
}

#[cfg(test)]
#[path = "direct_git_tests.rs"]
mod tests;
