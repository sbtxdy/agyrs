//! WSL 2 distribution discovery, environment probing and `WSLENV` forwarding.

use super::child_env::{
    BuiltEnv, WSL_FORWARDED_ENV, build_child_env_from, hash_env_pairs, set_env_case_insensitive,
};
use super::windows_tools::{windows_root, wsl_executable};
use super::{FlightOps, FlightTable, coalesce_in_flight};
use crate::shared::WSL_PROBE_PY;
use crate::shared::error_code::ErrorCode;
use crate::shared::settings::configured_wsl_distro;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::win32::CREATE_NO_WINDOW;

const WSL_PYTHON_MISSING_EXIT: i32 = 84;
const MAX_DETAIL_CHARS: usize = 2048;
const WSL_PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const WSL_ENV_CACHE_SLOTS: usize = 4;

struct CachedWslLauncherEnv {
    hash: u64,
    host_vars: Vec<(String, String)>,
    built: BuiltEnv,
}

/// Cached verified WSL 2 distribution metadata used with a live per-session guard to verify
/// `cwd` directly inside Linux without respawning `wsl.exe -l -v` and `wsl-probe.py`.
#[derive(Debug, Clone)]
pub struct CachedWslDistroInfo {
    pub executable: PathBuf,
    pub distro: String,
    pub home: Option<String>,
    pub mount_root: Option<String>,
    pub drives: BTreeMap<String, String>,
}

#[derive(Clone)]
struct CachedWslDistroProbe {
    cached_at: Instant,
    info: CachedWslDistroInfo,
}

static WSL_LAUNCHER_ENV_CACHE: LazyLock<Mutex<Vec<CachedWslLauncherEnv>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

static WSL_PROBE_CACHE: LazyLock<Mutex<HashMap<Option<String>, CachedWslDistroProbe>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Invalidate cached WSL distribution probe entries (e.g. after a launch error so stopped or
/// reconfigured distributions are re-probed immediately).
pub fn invalidate_wsl_probe_cache() {
    WSL_PROBE_CACHE.lock().clear();
}

fn normalized_distro_cache_key(configured_distro: Option<&str>) -> Option<String> {
    configured_distro
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Look up recently verified WSL distribution metadata for the configured (or default) distro.
pub fn cached_wsl_distro_info() -> Option<CachedWslDistroInfo> {
    let configured = configured_wsl_distro();
    let key = normalized_distro_cache_key((!configured.is_empty()).then_some(configured.as_str()));
    let cache = WSL_PROBE_CACHE.lock();
    let entry = cache.get(&key)?;
    (entry.cached_at.elapsed() < WSL_PROBE_CACHE_TTL).then(|| entry.info.clone())
}

/// Convert a Windows drive path (`C:\...`) to its mounted WSL guest path using `drives`, or pass
/// Linux paths straight through. Returns `Err` only when a Windows drive letter is not mounted.
pub fn translate_wsl_cwd_candidate(
    requested_cwd: &str,
    drives: &BTreeMap<String, String>,
) -> Result<String, WslError> {
    let bytes = requested_cwd.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        let drive_key = (bytes[0] as char).to_ascii_lowercase().to_string();
        let Some(mount) = drives.get(&drive_key) else {
            return Err(WslError::new(
                ErrorCode::InvalidCwd,
                "This Windows drive is not mounted in the selected WSL distribution.",
            ));
        };
        let rest = requested_cwd[3..].replace('\\', "/");
        if rest.is_empty() {
            Ok(mount.clone())
        } else {
            Ok(format!(
                "{}/{}",
                mount.trim_end_matches('/'),
                rest.trim_start_matches('/')
            ))
        }
    } else {
        Ok(requested_cwd.to_string())
    }
}

static DISTRO_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\*?)\s*(\S(?:.*\S)?)\s{2,}(\S(?:.*?\S)?)\s+([12])\s*$")
        .expect("valid WSL distro list regex")
});

static WSL_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d+(?:\.\d+){2,3}\b").expect("valid WSL version regex"));

/// One row parsed from `wsl.exe --list --verbose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDistroRow {
    pub name: String,
    pub state: String,
    pub version: u8,
    pub is_default: bool,
}

/// Verified WSL 2 execution context pinned for a command or session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslContext {
    pub distro: String,
    pub linux_cwd: String,
    pub home: Option<String>,
    pub mount_root: Option<String>,
}

/// Detailed WSL 2 diagnostics returned when `detail_doctor` is requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslDoctorInfo {
    pub kernel: String,
    pub drives: BTreeMap<String, String>,
    pub interop: bool,
    pub systemd_user: String,
    pub cgroup_version: u8,
    pub tools: BTreeMap<String, Option<String>>,
    pub wsl_version: Option<String>,
}

/// Successful output from [`probe_wsl`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WslProbeResult {
    pub context: WslContext,
    pub executable: PathBuf,
    pub doctor: Option<WslDoctorInfo>,
}

/// Structured error returned by WSL listing and probing helpers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error_code}: {hint}")]
pub struct WslError {
    pub error_code: ErrorCode,
    pub hint: String,
    pub detail: Option<String>,
}

impl WslError {
    pub fn new(error_code: ErrorCode, hint: impl Into<String>) -> Self {
        Self {
            error_code,
            hint: hint.into(),
            detail: None,
        }
    }

    pub fn with_detail(
        error_code: ErrorCode,
        hint: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let raw = detail.into();
        let trimmed = raw.trim();
        let bounded =
            (!trimmed.is_empty()).then(|| trimmed.chars().take(MAX_DETAIL_CHARS).collect());
        Self {
            error_code,
            hint: hint.into(),
            detail: bounded,
        }
    }
}

fn wsl_unavailable(detail: impl Into<String>) -> WslError {
    WslError::with_detail(
        ErrorCode::WslUnavailable,
        "Verify WSL with wsl.exe --list --verbose and inspect the selected distribution.",
        detail,
    )
}

fn build_wsl_env_forwarding() -> String {
    WSL_FORWARDED_ENV
        .iter()
        .map(|name| format!("{name}/u"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Build the launcher environment for `wsl.exe`.
pub fn build_wsl_launcher_env() -> BuiltEnv {
    let host_vars: Vec<(String, String)> = std::env::vars().collect();
    let hash = hash_env_pairs(&host_vars);
    {
        let mut cache = WSL_LAUNCHER_ENV_CACHE.lock();
        if let Some(pos) = cache
            .iter()
            .position(|e| e.hash == hash && e.host_vars == host_vars)
        {
            if pos > 0 {
                let hit = cache.remove(pos);
                cache.insert(0, hit);
            }
            return cache[0].built.clone();
        }
    }
    let built = build_wsl_launcher_env_from(&host_vars);
    let mut cache = WSL_LAUNCHER_ENV_CACHE.lock();
    if cache.len() >= WSL_ENV_CACHE_SLOTS {
        cache.pop();
    }
    cache.insert(
        0,
        CachedWslLauncherEnv {
            hash,
            host_vars,
            built: built.clone(),
        },
    );
    built
}

/// Pure, deterministic variant of [`build_wsl_launcher_env`] for tests.
fn build_wsl_launcher_env_from(host_vars: &[(String, String)]) -> BuiltEnv {
    let mut built = build_child_env_from(host_vars, None, None, false);
    set_env_case_insensitive(&mut built.vars, "WSL_UTF8", "1");
    set_env_case_insensitive(&mut built.vars, "WSLENV", &build_wsl_env_forwarding());
    built
}

/// Decode `wsl.exe` stdout/stderr bytes, tolerating UTF-16LE (with or without BOM), NUL bytes and CRLF.
pub fn decode_wsl_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let has_utf16le_bom = bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE;
    let looks_utf16le = has_utf16le_bom || (bytes.len().is_multiple_of(2) && bytes.contains(&0));
    let decoded = if looks_utf16le {
        let start = if has_utf16le_bom { 2 } else { 0 };
        let units: Vec<u16> = bytes[start..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    decoded
        .strip_prefix('\u{FEFF}')
        .unwrap_or(&decoded)
        .replace('\0', "")
}

/// Parse localized `wsl.exe -l -v` output into structured [`WslDistroRow`] entries.
pub fn parse_wsl_distro_list(output: &str) -> Vec<WslDistroRow> {
    output
        .lines()
        .filter_map(|raw_line| {
            let caps = DISTRO_ROW_RE.captures(raw_line.trim_end_matches('\r'))?;
            Some(WslDistroRow {
                name: caps[2].to_string(),
                state: caps[3].to_string(),
                version: caps[4].parse::<u8>().ok()?,
                is_default: &caps[1] == "*",
            })
        })
        .collect()
}

/// Select the configured or default WSL 2 distribution, rejecting WSL 1 or missing distros.
pub fn select_wsl_distro<'a>(
    rows: &'a [WslDistroRow],
    configured: Option<&str>,
) -> Result<&'a WslDistroRow, WslError> {
    let requested = configured.map(str::trim).filter(|s| !s.is_empty());
    let found = match requested {
        Some(target) => rows.iter().find(|r| r.name.eq_ignore_ascii_case(target)),
        None => rows.iter().find(|r| r.is_default),
    };
    let Some(row) = found else {
        let hint = match requested {
            Some(target) => {
                format!("Select a registered WSL distribution in AGYRS_SHELL_WSL_DISTRO: {target}")
            }
            None => "Install a WSL 2 distribution and select it as the default.".to_string(),
        };
        return Err(WslError::new(ErrorCode::WslDistroNotFound, hint));
    };
    if row.version != 2 {
        return Err(WslError::new(
            ErrorCode::WslVersionUnsupported,
            format!(
                "Select a WSL 2 distribution. {} uses WSL {}.",
                row.name, row.version
            ),
        ));
    }
    Ok(row)
}

struct WslCommandOutput {
    status_code: Option<i32>,
    stdout: String,
    stderr: String,
}

const WSL_FLIGHT_OPS: FlightOps<WslError> = FlightOps {
    cancelled: || WslError::new(ErrorCode::Cancelled, "WSL probe was cancelled."),
    timeout: || {
        WslError::new(
            ErrorCode::WslDetectionTimeout,
            "The WSL environment probe timed out. Check the selected distribution.",
        )
    },
    retryable: |e| {
        matches!(
            e.error_code,
            ErrorCode::Cancelled | ErrorCode::WslDetectionTimeout
        )
    },
};

type WslProbeKey = (Option<String>, String, bool);
static WSL_LIST_FLIGHTS: LazyLock<FlightTable<(), Vec<WslDistroRow>, WslError>> =
    LazyLock::new(Default::default);
static WSL_PROBE_FLIGHTS: LazyLock<FlightTable<WslProbeKey, WslProbeResult, WslError>> =
    LazyLock::new(Default::default);

async fn run_wsl_command(
    executable: &Path,
    args: &[&str],
    stdin_payload: Option<&[u8]>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<WslCommandOutput, WslError> {
    if cancel.is_cancelled() {
        return Err((WSL_FLIGHT_OPS.cancelled)());
    }
    if timeout.is_zero() {
        return Err((WSL_FLIGHT_OPS.timeout)());
    }

    let launcher_env = build_wsl_launcher_env();
    let mut cmd = Command::new(executable);
    cmd.args(args)
        .current_dir(windows_root())
        .env_clear()
        .envs(launcher_env.vars)
        .stdin(if stdin_payload.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            WslError::new(
                ErrorCode::WslNotFound,
                "Install Windows Subsystem for Linux and a WSL 2 distribution.",
            )
        } else {
            wsl_unavailable(err.to_string())
        }
    })?;

    if let Some(payload) = stdin_payload
        && let Some(mut stdin) = child.stdin.take()
    {
        let owned = payload.to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&owned).await;
            let _ = stdin.shutdown().await;
        });
    }

    let output = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err((WSL_FLIGHT_OPS.cancelled)()),
        res = child.wait_with_output() => res.map_err(|err| wsl_unavailable(err.to_string()))?,
        () = tokio::time::sleep(timeout) => return Err((WSL_FLIGHT_OPS.timeout)()),
    };

    Ok(WslCommandOutput {
        status_code: output.status.code(),
        stdout: decode_wsl_output(&output.stdout),
        stderr: decode_wsl_output(&output.stderr),
    })
}

fn ensure_wsl_success(out: &WslCommandOutput) -> Result<(), WslError> {
    if out.status_code == Some(0) {
        return Ok(());
    }
    let detail = if !out.stderr.trim().is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    Err(wsl_unavailable(detail))
}

/// List registered WSL distributions via `wsl.exe -l -v`, coalescing concurrent calls.
pub async fn list_wsl_distros(
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<Vec<WslDistroRow>, WslError> {
    coalesce_in_flight(
        &WSL_LIST_FLIGHTS,
        (),
        timeout,
        &cancel,
        WSL_FLIGHT_OPS,
        |rem, tok| async move {
            let exe = wsl_executable();
            let out = run_wsl_command(&exe, &["-l", "-v"], None, rem, &tok).await?;
            ensure_wsl_success(&out)?;
            Ok(parse_wsl_distro_list(&out.stdout))
        },
    )
    .await
}

#[derive(Deserialize)]
struct GuestProbeFailure {
    error_code: String,
    hint: String,
}

#[derive(Deserialize)]
struct GuestProbePayload {
    failure: Option<GuestProbeFailure>,
    distro: Option<String>,
    cwd: Option<String>,
    home: Option<String>,
    #[serde(rename = "mountRoot")]
    mount_root: Option<String>,
    kernel: Option<String>,
    drives: Option<BTreeMap<String, String>>,
    interop: Option<bool>,
    systemd_user: Option<String>,
    cgroup_version: Option<u8>,
    tools: Option<BTreeMap<String, Option<String>>>,
}

fn map_guest_error_code(raw: &str) -> ErrorCode {
    serde_json::from_value(serde_json::Value::String(raw.to_string()))
        .unwrap_or(ErrorCode::WslUnavailable)
}

/// Parse the JSON output emitted by `assets/wsl-probe.py` into a [`WslProbeResult`].
pub fn parse_guest_probe_json(
    raw_json: &str,
    expected_distro: &str,
    executable: PathBuf,
    detail_doctor: bool,
) -> Result<WslProbeResult, WslError> {
    parse_guest_probe_json_with_drives(raw_json, expected_distro, executable, detail_doctor)
        .map(|(result, _)| result)
}

fn parse_guest_probe_json_with_drives(
    raw_json: &str,
    expected_distro: &str,
    executable: PathBuf,
    detail_doctor: bool,
) -> Result<(WslProbeResult, BTreeMap<String, String>), WslError> {
    let payload: GuestProbePayload = serde_json::from_str(raw_json.trim()).map_err(|err| {
        WslError::with_detail(
            ErrorCode::WslUnavailable,
            "Could not parse the WSL environment probe output.",
            err.to_string(),
        )
    })?;

    if let Some(fail) = payload.failure {
        return Err(WslError::new(
            map_guest_error_code(&fail.error_code),
            fail.hint,
        ));
    }

    let identity_err = || {
        WslError::new(
            ErrorCode::WslUnavailable,
            "Could not confirm the identity and working directory of the selected WSL distribution.",
        )
    };
    let distro = payload
        .distro
        .filter(|d| d.eq_ignore_ascii_case(expected_distro))
        .ok_or_else(identity_err)?;
    let linux_cwd = payload
        .cwd
        .filter(|c| c.starts_with('/'))
        .ok_or_else(identity_err)?;
    let home = payload
        .home
        .filter(|h| h.starts_with('/'))
        .ok_or_else(identity_err)?;

    let cache_drives = payload.drives.clone().unwrap_or_default();
    let doctor = if detail_doctor {
        Some(WslDoctorInfo {
            kernel: payload.kernel.unwrap_or_default(),
            drives: payload.drives.unwrap_or_default(),
            interop: payload.interop.unwrap_or(false),
            systemd_user: payload.systemd_user.unwrap_or_default(),
            cgroup_version: payload.cgroup_version.unwrap_or(2),
            tools: payload.tools.unwrap_or_default(),
            wsl_version: None,
        })
    } else {
        None
    };

    Ok((
        WslProbeResult {
            context: WslContext {
                distro,
                linux_cwd,
                home: Some(home),
                mount_root: payload.mount_root,
            },
            executable,
            doctor,
        },
        cache_drives,
    ))
}

/// Probe the configured (or default) WSL 2 distribution for execution or `wsl-doctor`.
pub async fn probe_wsl(
    requested_cwd: &str,
    detail_doctor: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<WslProbeResult, WslError> {
    let configured = configured_wsl_distro();
    let distro_opt = (!configured.is_empty()).then_some(configured.as_str());
    probe_wsl_for_distro(requested_cwd, distro_opt, detail_doctor, timeout, cancel).await
}

/// Probe an explicitly specified (or default) WSL 2 distribution, coalescing identical
/// concurrent probes across callers.
pub async fn probe_wsl_for_distro(
    requested_cwd: &str,
    configured_distro: Option<&str>,
    detail_doctor: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<WslProbeResult, WslError> {
    let key: WslProbeKey = (
        normalized_distro_cache_key(configured_distro),
        requested_cwd.to_string(),
        detail_doctor,
    );
    coalesce_in_flight(
        &WSL_PROBE_FLIGHTS,
        key,
        timeout,
        &cancel,
        WSL_FLIGHT_OPS,
        |rem, tok| {
            let cwd = requested_cwd.to_string();
            let distro = configured_distro.map(str::to_string);
            async move {
                let deadline = Instant::now() + rem;
                let rows = list_wsl_distros(rem, tok.clone()).await?;
                let selected = select_wsl_distro(&rows, distro.as_deref())?;
                let executable = wsl_executable();
                let mode = if detail_doctor { "doctor" } else { "exec" };
                let check_py =
                    "test -x /usr/bin/python3 || exit 84; exec /usr/bin/python3 -I - \"$@\"";
                let probe_args = [
                    "-d",
                    &selected.name,
                    "--cd",
                    "/",
                    "--exec",
                    "/bin/sh",
                    "-c",
                    check_py,
                    "gitbash-wsl-probe",
                    &cwd,
                    mode,
                ];
                let remaining = deadline.saturating_duration_since(Instant::now());
                let out = run_wsl_command(
                    &executable,
                    &probe_args,
                    Some(WSL_PROBE_PY.as_bytes()),
                    remaining,
                    &tok,
                )
                .await?;
                if out.status_code == Some(WSL_PYTHON_MISSING_EXIT) {
                    return Err(WslError::new(
                        ErrorCode::WslPythonNotFound,
                        "Install /usr/bin/python3 in the selected WSL distribution.",
                    ));
                }
                ensure_wsl_success(&out)?;
                let (mut result, drives) = parse_guest_probe_json_with_drives(
                    &out.stdout,
                    &selected.name,
                    executable.clone(),
                    detail_doctor,
                )?;
                if result.context.home.is_some() {
                    let cache_key = normalized_distro_cache_key(distro.as_deref());
                    let info = CachedWslDistroInfo {
                        executable: executable.clone(),
                        distro: result.context.distro.clone(),
                        home: result.context.home.clone(),
                        mount_root: result.context.mount_root.clone(),
                        drives,
                    };
                    let cached = CachedWslDistroProbe {
                        cached_at: Instant::now(),
                        info,
                    };
                    WSL_PROBE_CACHE.lock().insert(cache_key, cached);
                }
                if detail_doctor && let Some(ref mut doctor) = result.doctor {
                    let ver_rem = deadline.saturating_duration_since(Instant::now());
                    if !ver_rem.is_zero() {
                        match run_wsl_command(&executable, &["--version"], None, ver_rem, &tok)
                            .await
                        {
                            Ok(ver_out) if ver_out.status_code == Some(0) => {
                                doctor.wsl_version = WSL_VERSION_RE
                                    .find(&ver_out.stdout)
                                    .map(|m| m.as_str().to_string());
                            }
                            Err(err) if err.error_code == ErrorCode::Cancelled => return Err(err),
                            _ => doctor.wsl_version = None,
                        }
                    }
                }
                Ok(result)
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le_bytes(text: &str, with_bom: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len() * 2 + 2);
        if with_bom {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_utf16le_and_parses_localized_distro_rows() {
        let raw = "  NAME            STATE           VERSION\r\n\
                   * Linux  Build    Arrêt en cours      2\r\n\
                     Older           Stopped             1\r\n\
                     Ubuntu-24.04    正在运行            2\r\n";
        let bytes = utf16le_bytes(raw, true);
        let decoded = decode_wsl_output(&bytes);
        let rows = parse_wsl_distro_list(&decoded);

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "Linux  Build");
        assert_eq!(rows[0].state, "Arrêt en cours");
        assert_eq!(rows[0].version, 2);
        assert!(rows[0].is_default);

        assert_eq!(rows[1].name, "Older");
        assert_eq!(rows[1].version, 1);
        assert!(!rows[1].is_default);

        assert_eq!(rows[2].name, "Ubuntu-24.04");
        assert_eq!(rows[2].state, "正在运行");
        assert_eq!(rows[2].version, 2);

        // Selection rules
        let default_sel = select_wsl_distro(&rows, None).unwrap();
        assert_eq!(default_sel.name, "Linux  Build");

        let explicit_sel = select_wsl_distro(&rows, Some("ubuntu-24.04")).unwrap();
        assert_eq!(explicit_sel.name, "Ubuntu-24.04");

        let wsl1_err = select_wsl_distro(&rows, Some("Older")).unwrap_err();
        assert_eq!(wsl1_err.error_code, ErrorCode::WslVersionUnsupported);

        let missing_err = select_wsl_distro(&rows, Some("NoSuchDistro")).unwrap_err();
        assert_eq!(missing_err.error_code, ErrorCode::WslDistroNotFound);
    }

    #[test]
    fn parses_guest_json_payloads() {
        let ok_json = r#"{"distro":"Ubuntu","cwd":"/home/u/repo","home":"/home/u","mountRoot":"/mnt","kernel":"6.6.0","drives":{"c":"/mnt/c"},"interop":true,"systemd_user":"255","cgroup_version":2,"tools":{"bash":"/usr/bin/bash","gcc":null}}"#;
        let parsed =
            parse_guest_probe_json(ok_json, "ubuntu", PathBuf::from("wsl.exe"), true).unwrap();
        assert_eq!(parsed.context.distro, "Ubuntu");
        assert_eq!(parsed.context.linux_cwd, "/home/u/repo");
        assert_eq!(parsed.context.mount_root.as_deref(), Some("/mnt"));
        let doc = parsed.doctor.unwrap();
        assert_eq!(doc.kernel, "6.6.0");
        assert!(doc.interop);
        assert_eq!(doc.cgroup_version, 2);
        assert_eq!(
            doc.tools.get("bash"),
            Some(&Some("/usr/bin/bash".to_string()))
        );
        assert_eq!(doc.tools.get("gcc"), Some(&None));

        let fail_json =
            r#"{"failure":{"error_code":"WSL_JOB_CONTROL_UNAVAILABLE","hint":"Enable systemd."}}"#;
        let err = parse_guest_probe_json(fail_json, "Ubuntu", PathBuf::from("wsl.exe"), false)
            .unwrap_err();
        assert_eq!(err.error_code, ErrorCode::WslJobControlUnavailable);
        assert_eq!(err.hint, "Enable systemd.");
    }

    #[test]
    fn builds_sanitized_wsl_env_forwarding() {
        let host = vec![
            ("WSLENV".to_string(), "HOST_SECRET/u:PATH/p".to_string()),
            ("AGYRS_SHELL_WSL_DISTRO".to_string(), "Ubuntu".to_string()),
        ];
        let env = build_wsl_launcher_env_from(&host);
        assert_eq!(env.get("WSL_UTF8"), Some("1"));
        assert_eq!(env.get("AGYRS_SHELL_WSL_DISTRO"), None);
        let wslenv = env.get("WSLENV").unwrap();
        assert!(wslenv.split(':').any(|e| e == "GIT_TERMINAL_PROMPT/u"));
        assert!(wslenv.split(':').any(|e| e == "NO_COLOR/u"));
        assert!(!wslenv.split(':').any(|e| e == "CI/u"));
        assert_eq!(env.get("CI"), None);
        assert!(!wslenv.contains("HOST_SECRET"));
        assert!(!wslenv.contains("PATH/"));

        let mut merged = env.vars;
        super::super::child_env::merge_wsl_extra_env(
            &mut merged,
            &[
                ("OUT_step1".to_string(), "hello".to_string()),
                ("FILE_step2".to_string(), r"C:\Temp\step2.out".to_string()),
            ],
        );
        let merged_wslenv = merged
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("WSLENV"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(merged_wslenv.split(':').any(|e| e == "OUT_step1/u"));
        assert!(merged_wslenv.split(':').any(|e| e == "FILE_step2/p"));
        assert!(merged.iter().any(|(k, v)| k == "OUT_step1" && v == "hello"));
        assert!(
            merged
                .iter()
                .any(|(k, v)| k == "FILE_step2" && v == r"C:\Temp\step2.out")
        );
    }

    #[tokio::test]
    async fn run_wsl_command_returns_detection_timeout_and_not_found() {
        let missing = run_wsl_command(
            Path::new(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
            &["-l", "-v"],
            None,
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await
        .err()
        .expect("missing wsl executable must error");
        assert_eq!(missing.error_code, ErrorCode::WslNotFound);

        let ping_exe = crate::env::system_tool(&["ping.exe"]);
        let timed = run_wsl_command(
            &ping_exe,
            &["-n", "30", "127.0.0.1"],
            None,
            Duration::from_millis(80),
            &CancellationToken::new(),
        )
        .await
        .err()
        .expect("timed-out probe must error");
        assert_eq!(timed.error_code, ErrorCode::WslDetectionTimeout);
    }
}
