//! Child process environment construction: case-insensitive Windows merge, optional credential
//! scrubbing, non-interactive guards, MSYS2 companion PATH injection, WindowsApps demotion and
//! UTF-8 HOME initialization.

use super::detect::{BashDetection, is_windowsapps_dir};
use super::registry_path::{missing_registry_path_entries_for_process, normalize_path_dir_key};
use super::windows_tools::{cmd_executable_from, system32_dir_from};
use crate::shared::credentials::{has_url_credentials, is_credential_name};
use crate::shared::settings::{
    DEFAULT_PATHEXT, SETTING_DESCRIPTIONS, is_pathconv_enabled_from, parse_bool_str,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const CHILD_ENV_CACHE_SLOTS: usize = 8;

struct CachedChildEnv {
    hash: u64,
    host_vars: Vec<(String, String)>,
    bash_path: Option<PathBuf>,
    bash_is_git: bool,
    bash_companions: Vec<PathBuf>,
    real_python_dir: Option<PathBuf>,
    for_bash: bool,
    built: BuiltEnv,
}

static CHILD_ENV_CACHE: LazyLock<Mutex<Vec<CachedChildEnv>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

pub(super) fn hash_env_pairs(vars: &[(String, String)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (k, v) in vars {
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

/// Internal variables stripped from all child process environments.
pub const COMMAND_SCRIPT_ENV: &str = "AGYRS_SHELL_COMMAND_SCRIPT";
pub const COMMAND_SOURCE_ENV: &str = "AGYRS_SHELL_COMMAND_SOURCE";

/// Retired legacy environment keys stripped from child environments.
const RETIRED_ENV_KEYS: [&str; 1] = ["AGYRS_SHELL_RISKY"];

/// Forced non-interactive variables (host values never override these).
pub const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("EDITOR", "true"),
    ("VISUAL", "true"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS", ""),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
];

/// Host-first defaults for pipe-backed shells forwarded into WSL via `WSLENV`.
pub const PIPE_DEFAULTS: &[(&str, &str)] = &[
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
    ("NO_COLOR", "1"),
    ("PYTHONUTF8", "1"),
    ("PYTHONIOENCODING", "utf-8"),
    ("PYTHONUNBUFFERED", "1"),
    ("NO_UPDATE_NOTIFIER", "1"),
];

/// Additional host-first defaults kept local to Windows host runtimes.
const HOST_ONLY_DEFAULTS: &[(&str, &str)] = &[
    ("POWERSHELL_UPDATECHECK", "Off"),
    ("MSYS2_PATH_TYPE", "inherit"),
];

const WSL_FORWARDED_ENV_ARRAY: [&str; NON_INTERACTIVE_ENV.len() + PIPE_DEFAULTS.len()] = {
    let mut out = [""; NON_INTERACTIVE_ENV.len() + PIPE_DEFAULTS.len()];
    let mut i = 0;
    while i < NON_INTERACTIVE_ENV.len() {
        out[i] = NON_INTERACTIVE_ENV[i].0;
        i += 1;
    }
    let mut j = 0;
    while j < PIPE_DEFAULTS.len() {
        out[i + j] = PIPE_DEFAULTS[j].0;
        j += 1;
    }
    out
};

/// Variables forwarded from the Windows host into WSL guests via `WSLENV`.
pub const WSL_FORWARDED_ENV: &[&str] = &WSL_FORWARDED_ENV_ARRAY;

/// Result of constructing a child runtime environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltEnv {
    pub vars: Vec<(String, String)>,
    pub scrubbed_credentials: Vec<String>,
    pub path_conversion: bool,
}

impl BuiltEnv {
    /// Look up a variable by Windows case-insensitive name.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn is_server_control_key(upper: &str) -> bool {
    if upper == COMMAND_SCRIPT_ENV
        || upper == COMMAND_SOURCE_ENV
        || RETIRED_ENV_KEYS.contains(&upper)
    {
        return true;
    }
    // Keep both Bash overrides for child tools; all other server settings stay local to the host service.
    !crate::shared::settings::BASH_SETTINGS.contains(&upper)
        && SETTING_DESCRIPTIONS.iter().any(|(name, _)| *name == upper)
}

fn same_windows_path(a: &str, b: &str) -> bool {
    normalize_path_dir_key(a) == normalize_path_dir_key(b)
}

struct EnvTable {
    vars: Vec<(String, String)>,
    index: HashMap<String, usize>,
}

impl EnvTable {
    fn with_capacity(cap: usize) -> Self {
        Self {
            vars: Vec::with_capacity(cap),
            index: HashMap::with_capacity(cap),
        }
    }

    fn get(&self, upper: &str) -> Option<&str> {
        self.index.get(upper).map(|&i| self.vars[i].1.as_str())
    }

    fn insert_raw(&mut self, upper: String, key: String, value: String) {
        if let Some(&idx) = self.index.get(&upper) {
            self.vars[idx] = (key, value);
        } else {
            let idx = self.vars.len();
            self.index.insert(upper, idx);
            self.vars.push((key, value));
        }
    }

    fn set(&mut self, canonical: &str, value: String) {
        self.insert_raw(canonical.to_ascii_uppercase(), canonical.to_string(), value);
    }

    fn canonicalize_key(&mut self, canonical: &str) {
        let upper = canonical.to_ascii_uppercase();
        if let Some(&idx) = self.index.get(&upper) {
            self.vars[idx].0 = canonical.to_string();
        }
    }

    fn ensure_default(&mut self, canonical: &str, default_val: &str, replace_empty: bool) {
        let upper = canonical.to_ascii_uppercase();
        if let Some(&idx) = self.index.get(&upper) {
            if replace_empty && self.vars[idx].1.is_empty() {
                self.vars[idx] = (canonical.to_string(), default_val.to_string());
            } else {
                self.vars[idx].0 = canonical.to_string();
            }
        } else {
            self.insert_raw(upper, canonical.to_string(), default_val.to_string());
        }
    }
}

/// Build the child process environment from the current process's environment variables,
/// appending any Windows registry `Path` entries missing from the host process `PATH`.
pub fn build_child_env(
    bash_detection: Option<&BashDetection>,
    real_python_dir: Option<&Path>,
    for_bash: bool,
) -> BuiltEnv {
    let mut host_vars: Vec<(String, String)> = std::env::vars().collect();
    let missing = missing_registry_path_entries_for_process(false);
    if !missing.is_empty() {
        host_vars.push(("PATH".to_string(), missing.join(";")));
    }

    let hash = hash_env_pairs(&host_vars);
    let bash_path = bash_detection.map(|d| d.path.as_path());
    let bash_is_git = bash_detection.is_some_and(|d| d.is_git_install);
    let bash_companions: &[PathBuf] = bash_detection.map_or(&[], |d| d.companion_dirs.as_slice());

    {
        let mut cache = CHILD_ENV_CACHE.lock();
        if let Some(pos) = cache.iter().position(|e| {
            e.hash == hash
                && e.for_bash == for_bash
                && e.bash_is_git == bash_is_git
                && e.bash_path.as_deref() == bash_path
                && e.real_python_dir.as_deref() == real_python_dir
                && e.bash_companions.as_slice() == bash_companions
                && e.host_vars == host_vars
        }) {
            if pos > 0 {
                let hit = cache.remove(pos);
                cache.insert(0, hit);
            }
            return cache[0].built.clone();
        }
    }

    let built = build_child_env_from(&host_vars, bash_detection, real_python_dir, for_bash);
    let mut cache = CHILD_ENV_CACHE.lock();
    if cache.len() >= CHILD_ENV_CACHE_SLOTS {
        cache.pop();
    }
    cache.insert(
        0,
        CachedChildEnv {
            hash,
            host_vars,
            bash_path: bash_path.map(Path::to_path_buf),
            bash_is_git,
            bash_companions: bash_companions.to_vec(),
            real_python_dir: real_python_dir.map(Path::to_path_buf),
            for_bash,
            built: built.clone(),
        },
    );
    built
}

/// Pure, deterministic builder used by both [`build_child_env`] and unit tests.
pub fn build_child_env_from(
    host_vars: &[(String, String)],
    bash_detection: Option<&BashDetection>,
    real_python_dir: Option<&Path>,
    for_bash: bool,
) -> BuiltEnv {
    let get_raw = |key: &str| {
        host_vars
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    };

    let scrub_enabled = get_raw("AGYRS_SHELL_SCRUB_ENV")
        .and_then(parse_bool_str)
        .unwrap_or(false);
    let preserve_set: HashSet<String> = if scrub_enabled {
        get_raw("AGYRS_SHELL_PRESERVE_ENV")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        HashSet::new()
    };
    let path_conversion = is_pathconv_enabled_from(get_raw);
    let keep_windowsapps_order = get_raw("AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER")
        .and_then(parse_bool_str)
        .unwrap_or(false);

    // Case-insensitively merge host variables, collecting all PATH variants and stripping control/color/scrubbed keys.
    let mut table = EnvTable::with_capacity(host_vars.len() + 16);
    let mut raw_path_values: Vec<&str> = Vec::new();
    let mut scrubbed_credentials: Vec<String> = Vec::new();
    let mut scrubbed_seen: HashSet<String> = HashSet::new();

    for (k, v) in host_vars {
        let upper = k.to_ascii_uppercase();
        if upper == "PATH" {
            raw_path_values.push(v.as_str());
        }
        if is_server_control_key(&upper)
            || matches!(
                upper.as_str(),
                "FORCE_COLOR" | "CLICOLOR_FORCE" | "MSYS_NO_PATHCONV"
            )
        {
            continue;
        }
        if scrub_enabled
            && !preserve_set.contains(&upper)
            && (is_credential_name(k) || has_url_credentials(v))
        {
            if scrubbed_seen.insert(upper) {
                scrubbed_credentials.push(k.clone());
            }
            continue;
        }
        table.insert_raw(upper, k.clone(), v.clone());
    }

    // Direct Git for Windows `usr\bin\bash.exe` skips `Git\bin\bash.exe`'s MSYSTEM init.
    table.canonicalize_key("MSYSTEM");
    if for_bash
        && table.get("MSYSTEM").is_none()
        && let Some(det) = bash_detection
        && det.is_git_install
        && let Some(msystem) = det.companion_dirs.iter().find_map(|dir| {
            let sub = dir.parent()?.file_name()?.to_str()?;
            (!sub.eq_ignore_ascii_case("usr")).then(|| sub.to_ascii_uppercase())
        })
    {
        table.set("MSYSTEM", msystem);
    }

    // UTF-8 HOME initialization: prevent MSYS2 from falling back to ANSI code page on non-ASCII profiles.
    let fallback_home = table
        .get("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let drive = table.get("HOMEDRIVE").filter(|v| !v.is_empty())?;
            let path = table.get("HOMEPATH").filter(|v| !v.is_empty())?;
            Some(format!("{drive}{path}"))
        });
    match (table.get("HOME").map(str::to_string), fallback_home) {
        (None, Some(fb)) => table.set("HOME", fb),
        (Some(cur), Some(fb))
            if cur.is_empty() || (!fb.is_ascii() && same_windows_path(&cur, &fb)) =>
        {
            table.set("HOME", fb);
        }
        (Some(cur), _) => table.set("HOME", cur),
        (None, None) => {}
    }

    // PATH merge, MSYS2 companion directory insertion before System32, and WindowsApps demotion.
    let companion_dirs: &[PathBuf] = if for_bash {
        bash_detection.map_or(&[], |d| d.companion_dirs.as_slice())
    } else {
        &[]
    };
    let sys32_key = normalize_path_dir_key(&system32_dir_from(get_raw).to_string_lossy());
    if let Some(new_path) = rebuild_path(
        &raw_path_values,
        companion_dirs,
        &sys32_key,
        real_python_dir,
        keep_windowsapps_order,
    ) {
        table.set("PATH", new_path);
    } else {
        table.canonicalize_key("PATH");
    }

    // Host-first defaults; canonicalize locale/CI keys for case-sensitive POSIX shells and inject
    // LANG=C.UTF-8 only when both LANG and LC_ALL are unset or blank.
    for &(k, v) in PIPE_DEFAULTS.iter().chain(HOST_ONLY_DEFAULTS) {
        table.ensure_default(k, v, false);
    }
    table.canonicalize_key("CI");
    table.canonicalize_key("LANG");
    table.canonicalize_key("LC_ALL");
    let has_locale = |k| table.get(k).is_some_and(|v| !v.trim().is_empty());
    if !has_locale("LANG") && !has_locale("LC_ALL") {
        table.set("LANG", "C.UTF-8".to_string());
    }

    // Ensure PATHEXT and COMSPEC are present for Windows console tools.
    table.ensure_default("PATHEXT", DEFAULT_PATHEXT, true);
    let comspec_default = cmd_executable_from(get_raw).to_string_lossy().into_owned();
    table.ensure_default("COMSPEC", &comspec_default, true);

    // Forced non-interactive overrides (always win over host spelling).
    for &(k, v) in NON_INTERACTIVE_ENV {
        table.set(k, v.to_string());
    }

    // MSYS2 path conversion control: set `MSYS_NO_PATHCONV=1` when off; omit completely when on.
    if !path_conversion {
        table.set("MSYS_NO_PATHCONV", "1".to_string());
    }

    BuiltEnv {
        vars: table.vars,
        scrubbed_credentials,
        path_conversion,
    }
}

fn rebuild_path(
    raw_path_values: &[&str],
    companion_dirs: &[PathBuf],
    system32_key: &str,
    real_python_dir: Option<&Path>,
    keep_windowsapps_order: bool,
) -> Option<String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for value in raw_path_values {
        for raw_dir in value.split(';') {
            if raw_dir.is_empty() {
                continue;
            }
            let key = normalize_path_dir_key(raw_dir);
            if !key.is_empty() && seen.insert(key.clone()) {
                entries.push((key, raw_dir.to_string()));
            }
        }
    }

    let mut final_dirs: Vec<String> = Vec::with_capacity(entries.len() + companion_dirs.len());
    if companion_dirs.is_empty() {
        if entries.is_empty() {
            return None;
        }
        final_dirs.extend(entries.into_iter().map(|(_, d)| d));
    } else {
        let insert_pos = entries
            .iter()
            .position(|(k, _)| k == system32_key)
            .unwrap_or(entries.len());
        let tail = entries.split_off(insert_pos);
        let mut placed: HashSet<String> =
            HashSet::with_capacity(entries.len() + companion_dirs.len());
        for (k, d) in entries {
            placed.insert(k);
            final_dirs.push(d);
        }
        for dir in companion_dirs {
            let dir_str = dir.to_string_lossy();
            let key = normalize_path_dir_key(&dir_str);
            if !key.is_empty() && placed.insert(key) {
                final_dirs.push(dir_str.into_owned());
            }
        }
        for (k, d) in tail {
            if placed.insert(k) {
                final_dirs.push(d);
            }
        }
    }

    // Demote Microsoft\WindowsApps entries that appear ahead of a confirmed real Python directory.
    if !keep_windowsapps_order && let Some(py_dir) = real_python_dir {
        let py_key = normalize_path_dir_key(&py_dir.to_string_lossy());
        if let Some(py_idx) = final_dirs
            .iter()
            .position(|d| normalize_path_dir_key(d) == py_key)
        {
            let after_py = final_dirs.split_off(py_idx + 1);
            if let Some(py_entry) = final_dirs.pop() {
                let (demoted, mut kept): (Vec<_>, Vec<_>) = final_dirs
                    .into_iter()
                    .partition(|d| is_windowsapps_dir(Path::new(d)));
                kept.push(py_entry);
                kept.extend(demoted);
                kept.extend(after_py);
                final_dirs = kept;
            }
        }
    }

    Some(final_dirs.join(";"))
}

pub(super) fn set_env_case_insensitive(vars: &mut Vec<(String, String)>, key: &str, value: &str) {
    vars.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
    vars.push((key.to_string(), value.to_string()));
}

/// Merge per-command extra environment variables case-insensitively, preserving the
/// incoming key casing (`OUT_<id>`, `FILE_<id>`).
pub fn merge_extra_env_case_insensitive(
    vars: &mut Vec<(String, String)>,
    extra_env: &[(String, String)],
) {
    for (key, value) in extra_env {
        set_env_case_insensitive(vars, key, value);
    }
}

/// Merge per-command extra environment variables into a WSL launcher environment and append them
/// to `WSLENV` (`FILE_*` gets `/p` for path translation; all other keys get `/u` UTF-8 forwarding).
pub fn merge_wsl_extra_env(vars: &mut Vec<(String, String)>, extra_env: &[(String, String)]) {
    if extra_env.is_empty() {
        return;
    }
    merge_extra_env_case_insensitive(vars, extra_env);
    let mut entries: Vec<String> = vars
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("WSLENV"))
        .map(|(_, v)| {
            v.split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for (key, _) in extra_env {
        let flag = if key.starts_with("FILE_") { "p" } else { "u" };
        entries.retain(|entry| {
            !entry
                .split('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(key))
        });
        entries.push(format!("{key}/{flag}"));
    }
    set_env_case_insensitive(vars, "WSLENV", &entries.join(":"));
}

#[cfg(test)]
#[path = "child_env_tests.rs"]
mod tests;
