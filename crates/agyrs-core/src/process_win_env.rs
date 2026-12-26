//! Windows Git Bash / MSYS2 discovery and registry `PATH` refresh helpers.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns `true` when `path` points at a Windows WSL `bash.exe` shim rather than Git Bash/MSYS2.
pub fn is_wsl_bash_shim_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let mut segs = raw.rsplit(['\\', '/']).filter(|s| !s.is_empty());
    let Some(file) = segs.next() else {
        return false;
    };
    if !file.eq_ignore_ascii_case("bash.exe") {
        return false;
    }
    let Some(parent) = segs.next() else {
        return false;
    };
    let Some(grand) = segs.next() else {
        return false;
    };
    if grand.eq_ignore_ascii_case("windows")
        && (parent.eq_ignore_ascii_case("system32")
            || parent.eq_ignore_ascii_case("sysnative")
            || parent.eq_ignore_ascii_case("syswow64"))
    {
        return true;
    }
    if parent.eq_ignore_ascii_case("windowsapps") && grand.eq_ignore_ascii_case("microsoft") {
        return true;
    }
    if grand.eq_ignore_ascii_case("windowsapps")
        && segs
            .next()
            .is_some_and(|great| great.eq_ignore_ascii_case("microsoft"))
    {
        return true;
    }
    false
}

/// Normalize a Windows `PATH` directory entry into a canonical comparison key (unquoted, lowercase,
/// backslash-separated, without trailing slashes except for drive roots like `c:\`).
pub fn normalize_windows_path_dir_key(dir: &str) -> String {
    let trimmed = dir.trim();
    let cleaned = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    let slashed = cleaned.replace('/', "\\").to_ascii_lowercase();
    let trimmed = slashed.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!(r"{trimmed}\")
    } else {
        trimmed.to_string()
    }
}

/// Returns registry `Path` directory entries (system first, then user) whose normalized keys are
/// absent from `process_path_values`, preserving original spelling and order without reordering.
pub fn missing_windows_path_entries(
    process_path_values: &[String],
    system_path: Option<&str>,
    user_path: Option<&str>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    for value in process_path_values {
        for raw_dir in value.split(';') {
            let key = normalize_windows_path_dir_key(raw_dir);
            if !key.is_empty() {
                seen.insert(key);
            }
        }
    }
    let mut missing = Vec::new();
    for reg_value in [system_path, user_path].into_iter().flatten() {
        for raw_dir in reg_value.split(';') {
            let trimmed = raw_dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = normalize_windows_path_dir_key(trimmed);
            if !key.is_empty() && seen.insert(key) {
                missing.push(trimmed.to_string());
            }
        }
    }
    missing
}

fn dir_name_eq_ci(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(expected))
}

fn clean_env_override_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn upgrade_git_bin_wrapper_with<F>(path: &Path, is_file: &F) -> PathBuf
where
    F: Fn(&Path) -> bool,
{
    let Some(bin_dir) = path.parent().filter(|p| dir_name_eq_ci(p, "bin")) else {
        return path.to_path_buf();
    };
    let Some(root) = bin_dir.parent() else {
        return path.to_path_buf();
    };
    let direct = root.join("usr").join("bin").join("bash.exe");
    if is_file(&root.join("git-bash.exe")) && is_file(&direct) {
        direct
    } else {
        path.to_path_buf()
    }
}

const MSYS_COMPANIONS: [&str; 5] = if cfg!(target_arch = "aarch64") {
    ["clangarm64", "ucrt64", "mingw64", "mingw32", "clang64"]
} else {
    ["ucrt64", "mingw64", "mingw32", "clang64", "clangarm64"]
};

fn infer_git_root_from_git_exe(git_exe: &Path) -> Option<PathBuf> {
    if let Some(parent) = git_exe.parent()
        && dir_name_eq_ci(parent, "shims")
        && let Some(scoop_root) = parent.parent()
    {
        return Some(scoop_root.join("apps").join("git").join("current"));
    }
    let two_up = git_exe.parent()?.parent()?;
    if two_up
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            ["usr", "clang32"]
                .into_iter()
                .chain(MSYS_COMPANIONS)
                .any(|s| name.eq_ignore_ascii_case(s))
        })
    {
        return two_up.parent().map(Path::to_path_buf);
    }
    Some(two_up.to_path_buf())
}

fn push_install_root_candidates(root: &Path, out: &mut Vec<PathBuf>) {
    out.push(root.join("usr").join("bin").join("bash.exe"));
    out.push(root.join("bin").join("bash.exe"));
}

/// Shared precedence for process discovery, shell diagnostics and the detection cache.
pub const BASH_SETTINGS: [&str; 2] = ["AGYRS_BASH", "AGYRS_SHELL_BASH"];

/// Ignore blank overrides, but preserve the selected variable name and original path.
pub fn bash_override<T: AsRef<str>>(get: impl Fn(&str) -> Option<T>) -> Option<(&'static str, T)> {
    BASH_SETTINGS.into_iter().find_map(|name| {
        get(name)
            .filter(|value| !value.as_ref().trim().is_empty())
            .map(|value| (name, value))
    })
}

fn find_windows_git_bash_in<G, F>(get_env: G, path_dirs: &[PathBuf], is_file: F) -> Option<PathBuf>
where
    G: Fn(&str) -> Option<String>,
    F: Fn(&Path) -> bool,
{
    // 1. Explicit Git Bash override.
    if let Some((_, raw_env)) = bash_override(&get_env) {
        let cleaned = clean_env_override_path(&raw_env);
        if !cleaned.is_empty() {
            let candidate = PathBuf::from(&cleaned);
            if !is_wsl_bash_shim_path(&candidate) && is_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 2. Standard Git for Windows install roots (prefer direct `usr\bin\bash.exe` over `bin\bash.exe`)
    let mut std_candidates = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = get_env(key).filter(|v| !v.trim().is_empty()) {
            push_install_root_candidates(&PathBuf::from(base).join("Git"), &mut std_candidates);
        }
    }
    if let Some(local_app_data) = get_env("LOCALAPPDATA").filter(|v| !v.trim().is_empty()) {
        push_install_root_candidates(
            &PathBuf::from(local_app_data).join("Programs").join("Git"),
            &mut std_candidates,
        );
    }
    for fallback in [r"C:\Program Files\Git", r"C:\Program Files (x86)\Git"] {
        push_install_root_candidates(Path::new(fallback), &mut std_candidates);
    }
    for cand in std_candidates {
        if is_file(&cand) {
            return Some(cand);
        }
    }

    // 3. Infer Git install roots from `git.exe` on PATH
    let mut inferred = Vec::new();
    for dir in path_dirs {
        let git_exe = dir.join("git.exe");
        if is_file(&git_exe)
            && let Some(root) = infer_git_root_from_git_exe(&git_exe)
        {
            push_install_root_candidates(&root, &mut inferred);
        }
    }
    for cand in inferred {
        if !is_wsl_bash_shim_path(&cand) && is_file(&cand) {
            return Some(cand);
        }
    }

    // 4. `bash.exe` directly on PATH (skip WSL shims; upgrade Scoop/Git wrappers to direct bash)
    for dir in path_dirs {
        let cand = dir.join("bash.exe");
        if is_wsl_bash_shim_path(&cand) || !is_file(&cand) {
            continue;
        }
        if dir_name_eq_ci(dir, "shims")
            && let Some(scoop_root) = dir.parent()
        {
            let mut scoop_cands = Vec::new();
            push_install_root_candidates(
                &scoop_root.join("apps").join("git").join("current"),
                &mut scoop_cands,
            );
            for sc in scoop_cands {
                if is_file(&sc) {
                    return Some(sc);
                }
            }
        }
        return Some(upgrade_git_bin_wrapper_with(&cand, &is_file));
    }

    // 5. Scoop, MSYS2, and Cygwin fallbacks
    let mut extra = Vec::new();
    for key in ["SCOOP_GLOBAL", "SCOOP"] {
        if let Some(root) = get_env(key).filter(|v| !v.trim().is_empty()) {
            let base = PathBuf::from(root);
            push_install_root_candidates(
                &base.join("apps").join("git").join("current"),
                &mut extra,
            );
            extra.push(base.join("shims").join("bash.exe"));
        }
    }
    if let Some(profile) = get_env("USERPROFILE").filter(|v| !v.trim().is_empty()) {
        let base = PathBuf::from(profile).join("scoop");
        push_install_root_candidates(&base.join("apps").join("git").join("current"), &mut extra);
        extra.push(base.join("shims").join("bash.exe"));
    }
    let raw_drive = get_env("SystemDrive")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "C:".to_string());
    let drive = if raw_drive.ends_with(['\\', '/']) {
        raw_drive
    } else {
        format!(r"{raw_drive}\")
    };
    extra.push(PathBuf::from(&drive).join(r"msys64\usr\bin\bash.exe"));
    extra.push(PathBuf::from(&drive).join(r"cygwin64\bin\bash.exe"));
    for cand in extra {
        if !is_wsl_bash_shim_path(&cand) && is_file(&cand) {
            return Some(upgrade_git_bin_wrapper_with(&cand, &is_file));
        }
    }

    None
}

const WINDOWS_REGISTRY_PATH_TTL: Duration = Duration::from_secs(5);
const WINDOWS_SYSTEM_ENV_REG_KEY: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const WINDOWS_USER_ENV_REG_KEY: &str = r"HKCU\Environment";

type RegistryPathCacheEntry = (Instant, Vec<PathBuf>);

static WINDOWS_REGISTRY_PATH_CACHE: LazyLock<Mutex<Option<RegistryPathCacheEntry>>> =
    LazyLock::new(|| Mutex::new(None));

fn normalize_windows_path_key(path: &Path) -> String {
    path.to_string_lossy()
        .trim()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn decode_reg_output(bytes: &[u8]) -> String {
    if crate::encoding::detect_utf16_bom(bytes).is_some()
        && let Ok(decoded) = crate::encoding::decode_text_buffer(
            bytes,
            "reg.exe",
            crate::encoding::RequestedEncoding::Auto,
            false,
        )
    {
        return decoded.raw_content;
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    if let Some(cow) =
        encoding_rs::GB18030.decode_without_bom_handling_and_without_replacement(bytes)
    {
        return cow.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn parse_reg_query_path_output(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("HKEY_") {
            continue;
        }
        let Some((name, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if !name.eq_ignore_ascii_case("Path") {
            continue;
        }
        let rest = rest.trim_start();
        let Some((reg_type, value_part)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        if !reg_type.eq_ignore_ascii_case("REG_SZ")
            && !reg_type.eq_ignore_ascii_case("REG_EXPAND_SZ")
        {
            continue;
        }
        let val = value_part.trim();
        if !val.is_empty() {
            return Some(val.to_string());
        }
    }
    None
}

fn expand_windows_env_vars<G>(raw: &str, get_env: &G) -> String
where
    G: Fn(&str) -> Option<String>,
{
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(rel_end) = raw[i + 1..].find('%') {
                if rel_end == 0 {
                    out.push_str("%%");
                    i += 2;
                    continue;
                }
                let var_name = &raw[i + 1..i + 1 + rel_end];
                if !var_name.contains([';', '\\', '/', '\r', '\n']) {
                    if let Some(val) = get_env(var_name) {
                        out.push_str(&val);
                    } else {
                        out.push_str(&raw[i..i + rel_end + 2]);
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
            out.push('%');
            i += 1;
            continue;
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn split_windows_path_entries(raw: &str) -> Vec<PathBuf> {
    raw.split(';')
        .filter_map(|seg| {
            let cleaned = seg.trim().trim_matches('"').trim();
            if cleaned.is_empty() {
                None
            } else {
                Some(PathBuf::from(cleaned))
            }
        })
        .collect()
}

fn merge_windows_path_dirs(base: &[PathBuf], extras: &[PathBuf]) -> (Vec<PathBuf>, bool) {
    let mut dirs: Vec<PathBuf> = Vec::with_capacity(base.len() + extras.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(base.len() + extras.len());
    for dir in base {
        let key = normalize_windows_path_key(dir);
        if key.is_empty() {
            continue;
        }
        seen.insert(key);
        dirs.push(dir.clone());
    }
    let mut added = false;
    for dir in extras {
        let key = normalize_windows_path_key(dir);
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            dirs.push(dir.clone());
            added = true;
        }
    }
    (dirs, added)
}

fn parse_windows_registry_path_bytes<G>(raw_bytes: &[u8], get_env: &G) -> Vec<PathBuf>
where
    G: Fn(&str) -> Option<String>,
{
    let decoded = decode_reg_output(raw_bytes);
    let Some(raw_val) = parse_reg_query_path_output(&decoded) else {
        return Vec::new();
    };
    let expanded = expand_windows_env_vars(&raw_val, get_env);
    split_windows_path_entries(&expanded)
}

fn run_windows_reg_query(key: &str) -> Option<Vec<u8>> {
    use std::os::windows::process::CommandExt;

    let reg_exe = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(|root| PathBuf::from(root).join("System32").join("reg.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("reg.exe"));
    let output = std::process::Command::new(reg_exe)
        .args(["query", key, "/v", "Path"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

fn current_env_case_insensitive_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in std::env::vars_os() {
        let key = k.to_string_lossy().to_ascii_lowercase();
        let val = v.to_string_lossy().into_owned();
        map.entry(key).or_insert(val);
    }
    map
}

fn query_windows_registry_path_dirs_uncached() -> Vec<PathBuf> {
    let env_map = current_env_case_insensitive_map();
    let lookup = |name: &str| env_map.get(&name.to_ascii_lowercase()).cloned();
    let system_dirs = run_windows_reg_query(WINDOWS_SYSTEM_ENV_REG_KEY)
        .map(|bytes| parse_windows_registry_path_bytes(&bytes, &lookup))
        .unwrap_or_default();
    let user_dirs = run_windows_reg_query(WINDOWS_USER_ENV_REG_KEY)
        .map(|bytes| parse_windows_registry_path_bytes(&bytes, &lookup))
        .unwrap_or_default();
    let (merged, _) = merge_windows_path_dirs(&system_dirs, &user_dirs);
    merged
}

fn cached_windows_registry_path_dirs() -> Vec<PathBuf> {
    let now = Instant::now();
    {
        let guard = WINDOWS_REGISTRY_PATH_CACHE.lock();
        if let Some((cached_at, ref dirs)) = *guard
            && now.saturating_duration_since(cached_at) < WINDOWS_REGISTRY_PATH_TTL
        {
            return dirs.clone();
        }
    }
    let fresh = query_windows_registry_path_dirs_uncached();
    let mut guard = WINDOWS_REGISTRY_PATH_CACHE.lock();
    *guard = Some((Instant::now(), fresh.clone()));
    fresh
}

fn windows_process_path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default()
}

/// Builds a refreshed Windows `PATH` value merging missing system (`HKLM`) and user (`HKCU`)
/// registry `Path` entries after the current process `PATH` (preserving process precedence).
pub fn windows_refreshed_path_env() -> Option<String> {
    let proc_dirs = windows_process_path_dirs();
    let reg_dirs = cached_windows_registry_path_dirs();
    let (dirs, added) = merge_windows_path_dirs(&proc_dirs, &reg_dirs);
    if !added {
        return None;
    }
    std::env::join_paths(dirs)
        .ok()
        .map(|os| os.to_string_lossy().into_owned())
}

/// Builds an augmented Windows `PATH` value merging refreshed registry `Path` directories together
/// with `bash_path`'s directory (e.g. `Git\usr\bin`) and sibling MSYS companion bin directories
/// when invoking direct `usr\bin\bash.exe` without the `Git\bin\bash.exe` wrapper hop. Appends
/// missing directories so user Windows tools keep precedence.
pub fn windows_git_bash_path_env(bash_path: &Path) -> Option<String> {
    let mut bash_extras: Vec<PathBuf> = Vec::new();
    if let Some(parent) = bash_path.parent()
        && parent.is_dir()
    {
        bash_extras.push(parent.to_path_buf());
        if dir_name_eq_ci(parent, "bin")
            && let Some(usr_or_root) = parent.parent()
        {
            if dir_name_eq_ci(usr_or_root, "usr") {
                if let Some(root) = usr_or_root.parent() {
                    for sub in MSYS_COMPANIONS {
                        let bin = root.join(sub).join("bin");
                        if bin.is_dir() {
                            bash_extras.push(bin);
                        }
                    }
                }
            } else {
                let usr_bin = usr_or_root.join("usr").join("bin");
                if usr_bin.is_dir() {
                    bash_extras.push(usr_bin);
                }
            }
        }
    }

    let proc_dirs = windows_process_path_dirs();
    let mut extras = cached_windows_registry_path_dirs();
    extras.extend(bash_extras);
    let (dirs, added) = merge_windows_path_dirs(&proc_dirs, &extras);
    if !added {
        return None;
    }
    std::env::join_paths(dirs)
        .ok()
        .map(|os| os.to_string_lossy().into_owned())
}

/// Locates Git Bash (`bash.exe`) on Windows for `agyrs-verify` (`apply_edits` inline verify and `agyrs verify`).
pub fn find_windows_git_bash() -> Option<PathBuf> {
    let proc_dirs = windows_process_path_dirs();
    let reg_dirs = cached_windows_registry_path_dirs();
    let (path_dirs, _) = merge_windows_path_dirs(&proc_dirs, &reg_dirs);
    find_windows_git_bash_in(|k| std::env::var(k).ok(), &path_dirs, Path::is_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_windows_git_bash_honors_override_usr_bin_priority_scoop_and_skips_wsl_shims() {
        let make_set = |paths: &[&str]| -> HashSet<String> {
            paths
                .iter()
                .map(|p| p.replace('/', "\\").to_ascii_lowercase())
                .collect()
        };
        let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();

        let env1: HashMap<&str, &str> = HashMap::from([
            ("AGYRS_SHELL_BASH", r#""D:\CustomGit\usr\bin\bash.exe""#),
            ("ProgramFiles", r"C:\Program Files"),
        ]);
        let files1 = make_set(&[
            r"D:\CustomGit\usr\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ]);
        let found1 = find_windows_git_bash_in(
            |k| env1.get(k).map(|v| (*v).to_string()),
            &[],
            |p| files1.contains(&norm(p)),
        );
        assert_eq!(
            found1,
            Some(PathBuf::from(r"D:\CustomGit\usr\bin\bash.exe"))
        );

        for (canonical, expected) in [
            (r#""D:\NewGit\bin\bash.exe""#, r"D:\NewGit\bin\bash.exe"),
            ("  ", r"D:\CustomGit\usr\bin\bash.exe"),
            (
                r"D:\missing\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
            ),
        ] {
            let mut env = env1.clone();
            env.insert("AGYRS_BASH", canonical);
            let actual = find_windows_git_bash_in(
                |name| env.get(name).map(|v| (*v).to_owned()),
                &[],
                |p| files1.contains(&norm(p)) || p == Path::new(r"D:\NewGit\bin\bash.exe"),
            );
            assert_eq!(actual.as_deref(), Some(Path::new(expected)));
        }

        let env2: HashMap<&str, &str> = HashMap::from([("ProgramFiles", r"C:\Program Files")]);
        let files2 = make_set(&[
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ]);
        let found2 = find_windows_git_bash_in(
            |k| env2.get(k).map(|v| (*v).to_string()),
            &[],
            |p| files2.contains(&norm(p)),
        );
        assert_eq!(
            found2,
            Some(PathBuf::from(r"C:\Program Files\Git\usr\bin\bash.exe"))
        );

        let files3 = make_set(&[
            r"C:\Windows\System32\bash.exe",
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Users\me\scoop\shims\git.exe",
            r"C:\Users\me\scoop\apps\git\current\usr\bin\bash.exe",
        ]);
        let path_dirs3 = vec![
            PathBuf::from(r"C:\Windows\System32"),
            PathBuf::from(r"C:\Users\me\AppData\Local\Microsoft\WindowsApps"),
            PathBuf::from(r"C:\Users\me\scoop\shims"),
        ];
        let found3 = find_windows_git_bash_in(|_| None, &path_dirs3, |p| files3.contains(&norm(p)));
        assert_eq!(
            found3,
            Some(PathBuf::from(
                r"C:\Users\me\scoop\apps\git\current\usr\bin\bash.exe"
            ))
        );

        let files4 = make_set(&[
            r"D:\Tools\Git\git-bash.exe",
            r"D:\Tools\Git\bin\bash.exe",
            r"D:\Tools\Git\usr\bin\bash.exe",
        ]);
        let path_dirs4 = vec![PathBuf::from(r"D:\Tools\Git\bin")];
        let found4 = find_windows_git_bash_in(|_| None, &path_dirs4, |p| files4.contains(&norm(p)));
        assert_eq!(
            found4,
            Some(PathBuf::from(r"D:\Tools\Git\usr\bin\bash.exe"))
        );
    }

    #[test]
    fn git_bash_path_includes_arm64_tools_and_prefers_the_native_subsystem() {
        let root = std::env::temp_dir().join(format!("agyrs-git-msys-{}", std::process::id()));
        let usr = root.join("usr/bin");
        let arm = root.join("clangarm64/bin");
        let x64 = root.join("ucrt64/bin");
        for dir in [&usr, &arm, &x64] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let path = windows_git_bash_path_env(&usr.join("bash.exe")).unwrap();
        let tools: Vec<_> = std::env::split_paths(&path)
            .filter(|dir| dir.starts_with(&root))
            .collect();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            infer_git_root_from_git_exe(&arm.join("git.exe")),
            Some(root)
        );
        if cfg!(target_arch = "aarch64") {
            assert_eq!(tools, [usr, arm, x64]);
        } else {
            assert_eq!(tools, [usr, x64, arm]);
        }
    }

    #[test]
    fn windows_registry_path_parses_expands_dedupes_and_decodes_gb18030() {
        let env_map: HashMap<String, String> = HashMap::from([
            ("systemroot".to_string(), r"C:\Windows".to_string()),
            ("userprofile".to_string(), r"C:\Users\识宝".to_string()),
        ]);
        let lookup = |k: &str| env_map.get(&k.to_ascii_lowercase()).cloned();

        let reg_expand = concat!(
            "\r\n",
            "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment\r\n",
            "    Path    REG_EXPAND_SZ    %systemroot%\\System32;\"C:\\Program Files\\Git\\cmd\";%KEEP%\\bin;C:\\50%off;%USERPROFILE%\\.cargo\\bin\r\n",
        );
        let parsed_sys = parse_windows_registry_path_bytes(reg_expand.as_bytes(), &lookup);
        assert_eq!(
            parsed_sys,
            vec![
                PathBuf::from(r"C:\Windows\System32"),
                PathBuf::from(r"C:\Program Files\Git\cmd"),
                PathBuf::from(r"%KEEP%\bin"),
                PathBuf::from(r"C:\50%off"),
                PathBuf::from(r"C:\Users\识宝\.cargo\bin"),
            ]
        );

        let reg_user_text = "\r\nHKEY_CURRENT_USER\\Environment\r\n    PATH    REG_SZ    C:\\Users\\识宝\\.local\\bin;C:\\Windows\\system32\\;D:\\Tools\\bin\r\n";
        let (gb_bytes, _, had_unmapped) = encoding_rs::GB18030.encode(reg_user_text);
        assert!(!had_unmapped);
        let parsed_user = parse_windows_registry_path_bytes(&gb_bytes, &lookup);
        assert_eq!(
            parsed_user,
            vec![
                PathBuf::from(r"C:\Users\识宝\.local\bin"),
                PathBuf::from(r"C:\Windows\system32\"),
                PathBuf::from(r"D:\Tools\bin"),
            ]
        );

        let (reg_merged, _) = merge_windows_path_dirs(&parsed_sys, &parsed_user);
        assert_eq!(
            reg_merged,
            vec![
                PathBuf::from(r"C:\Windows\System32"),
                PathBuf::from(r"C:\Program Files\Git\cmd"),
                PathBuf::from(r"%KEEP%\bin"),
                PathBuf::from(r"C:\50%off"),
                PathBuf::from(r"C:\Users\识宝\.cargo\bin"),
                PathBuf::from(r"C:\Users\识宝\.local\bin"),
                PathBuf::from(r"D:\Tools\bin"),
            ]
        );

        let proc_dirs = vec![
            PathBuf::from(r"D:/Tools/BIN/"),
            PathBuf::from(r"c:\windows\system32"),
        ];
        let (final_dirs, added) = merge_windows_path_dirs(&proc_dirs, &reg_merged);
        assert!(added);
        assert_eq!(final_dirs[0], PathBuf::from(r"D:/Tools/BIN/"));
        assert_eq!(final_dirs[1], PathBuf::from(r"c:\windows\system32"));
        assert_eq!(final_dirs[2], PathBuf::from(r"C:\Program Files\Git\cmd"));
        assert!(
            final_dirs
                .iter()
                .any(|p| p == Path::new(r"C:\Users\识宝\.local\bin"))
        );
        let (_, added_again) = merge_windows_path_dirs(&final_dirs, &reg_merged);
        assert!(!added_again);

        assert_eq!(
            expand_windows_env_vars(r"%UNKNOWN%%SystemRoot%\System32", &lookup),
            r"%UNKNOWN%C:\Windows\System32"
        );

        assert_eq!(
            parse_reg_query_path_output("    PathExt    REG_SZ    .COM;.EXE\r\n"),
            None
        );
        assert_eq!(
            parse_reg_query_path_output("    Path    REG_DWORD    0x1\r\n"),
            None
        );
    }

    #[test]
    fn windows_registry_path_cache_reads_real_entries_on_windows() {
        let first = cached_windows_registry_path_dirs();
        assert!(
            !first.is_empty(),
            "expected non-empty Windows registry Path entries from HKLM/HKCU"
        );
        assert!(
            !first.iter().any(|p| p
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("%systemroot%")),
            "expected %SystemRoot% to be expanded in cached registry dirs: {first:?}"
        );
        let second = cached_windows_registry_path_dirs();
        assert_eq!(first, second, "5s TTL cache must return consistent dirs");
    }
}
