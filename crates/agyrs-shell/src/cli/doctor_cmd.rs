//! `agyrs-shell doctor`, `wsl-doctor`, `port-listeners`, and `file-locks` local CLI diagnostics.

use crate::diag::{
    DoctorQuery, DoctorReport, PortListenersDiagnosis, WhichShell, check_file_lock_path,
    check_program_name, compact_doctor_value, diagnose_file_locks, diagnose_host,
    diagnose_port_listeners, diagnose_wsl,
};
use crate::shared::limits::MAX_PORT;
use crate::shared::settings::is_compact_default_enabled;
use clap::Args;
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// CLI flags for `agyrs-shell doctor`.
#[derive(Debug, Clone, Default, Args)]
pub struct DoctorArgs {
    /// Working directory for local Bash/WSL diagnostics
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// Resolve a single program name in Bash or PowerShell
    #[arg(long, value_name = "PROG")]
    pub which: Option<String>,
    /// Shell used by `--which` (`bash` or `pwsh`)
    #[arg(long, value_name = "SHELL")]
    pub which_shell: Option<String>,
    /// Inspect WSL 2 distribution, Linux tools, mounts and systemd job control
    #[arg(long)]
    pub check_wsl: bool,
    /// Inspect local TCP listeners on a port (1-65535)
    #[arg(long, value_name = "PORT")]
    pub port: Option<String>,
    /// Check Windows excluded TCP port ranges (requires `--port`)
    #[arg(long)]
    pub check_excluded: bool,
    /// List Windows processes holding open handles on an absolute file path
    #[arg(long, value_name = "PATH")]
    pub file_locks: Option<String>,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

/// CLI flags for `agyrs-shell wsl-doctor`.
#[derive(Debug, Clone, Default, Args)]
pub struct WslDoctorArgs {
    /// Working directory for WSL diagnostics (Windows or Linux path)
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

/// CLI flags for `agyrs-shell port-listeners`.
#[derive(Debug, Clone, Default, Args)]
pub struct PortListenersArgs {
    /// Local TCP port number (1-65535)
    #[arg(value_name = "PORT")]
    pub port: String,
    /// Also check Windows excluded TCP port ranges via netsh
    #[arg(long)]
    pub check_excluded: bool,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

/// CLI flags for `agyrs-shell file-locks`.
#[derive(Debug, Clone, Default, Args)]
pub struct FileLocksArgs {
    /// Absolute Windows file path (drive letter or UNC)
    #[arg(value_name = "PATH")]
    pub path: String,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

fn parse_port_str(raw: &str, field: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && !trimmed.starts_with('0')
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && let Ok(parsed) = trimmed.parse::<u32>()
        && (1..=u32::from(MAX_PORT)).contains(&parsed)
    {
        return Ok(parsed as u16);
    }
    Err(format!(
        "{field} expects a TCP port number between 1 and {MAX_PORT}."
    ))
}

fn format_diag_output<T: Serialize>(diag: &T, ok: bool, report: &str, json: bool) -> (String, i32) {
    let out = if json {
        serde_json::to_string(diag).unwrap_or_else(|_| r#"{"ok":false}"#.to_string())
    } else {
        report.to_string()
    };
    (out, if ok { 0 } else { 1 })
}

fn emit_diag_output((out, code): (String, i32)) -> i32 {
    println!("{out}");
    code
}

pub(crate) async fn run_wsl_doctor_core(
    cwd: Option<&str>,
    json: bool,
    cancel: CancellationToken,
) -> (String, i32) {
    let diag = diagnose_wsl(cwd, None, cancel).await;
    format_diag_output(&diag, diag.ok, &diag.report, json)
}

async fn run_port_listeners_for_port(
    port: u16,
    check_excluded: bool,
    json: bool,
    cancel: CancellationToken,
) -> (String, i32) {
    let diag = diagnose_port_listeners(port, check_excluded, cancel).await;
    format_diag_output(&diag, diag.ok, &diag.report, json)
}

pub(crate) async fn run_port_listeners_core(
    raw_port: &str,
    field: &str,
    check_excluded: bool,
    json: bool,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let port = parse_port_str(raw_port, field)?;
    Ok(run_port_listeners_for_port(port, check_excluded, json, cancel).await)
}

pub(crate) async fn run_file_locks_core(
    raw_path: &str,
    field: &str,
    json: bool,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let checked = check_file_lock_path(raw_path, field)?;
    let diag = diagnose_file_locks(&checked, cancel).await;
    Ok(format_diag_output(&diag, diag.ok, &diag.report, json))
}

/// CLI entrypoint for `agyrs-shell wsl-doctor` (alias: `wsl_doctor`).
pub async fn run_wsl_doctor(args: WslDoctorArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_wsl_doctor_core(args.cwd.as_deref(), args.json, CancellationToken::new()).await,
    ))
}

/// CLI entrypoint for `agyrs-shell port-listeners` (alias: `port_listeners`).
pub async fn run_port_listeners(args: PortListenersArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_port_listeners_core(
            &args.port,
            "port-listeners <PORT>",
            args.check_excluded,
            args.json,
            CancellationToken::new(),
        )
        .await?,
    ))
}

/// CLI entrypoint for `agyrs-shell file-locks` (alias: `file_locks`).
pub async fn run_file_locks(args: FileLocksArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_file_locks_core(
            &args.path,
            "file-locks <PATH>",
            args.json,
            CancellationToken::new(),
        )
        .await?,
    ))
}

/// CLI entrypoint for `agyrs-shell doctor`.
pub async fn run_doctor(args: DoctorArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_doctor_core(args, CancellationToken::new()).await?,
    ))
}

pub(crate) async fn run_doctor_core(
    args: DoctorArgs,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let which_shell = match args.which_shell.as_deref() {
        None => None,
        Some(raw) => match WhichShell::parse(raw) {
            Some(s) => Some(s),
            None => {
                return Err(
                    "Use --which-shell bash|pwsh with --which PROGRAM. Use a pwsh lookup by itself."
                        .to_string(),
                );
            }
        },
    };
    if which_shell.is_some()
        && (args.which.is_none() || (which_shell == Some(WhichShell::Pwsh) && args.port.is_some()))
    {
        return Err(
            "Use --which-shell bash|pwsh with --which PROGRAM. Use a pwsh lookup by itself."
                .to_string(),
        );
    }
    if args.check_excluded && args.port.is_none() {
        return Err("--check-excluded requires --port.".to_string());
    }
    if args.file_locks.is_some()
        && (args.which.is_some() || args.cwd.is_some() || args.port.is_some() || args.check_wsl)
    {
        return Err("Use --file-locks by itself with an absolute Windows file path.".to_string());
    }

    if let Some(ref lock_path_raw) = args.file_locks {
        return run_file_locks_core(lock_path_raw, "doctor --file-locks", args.json, cancel).await;
    }

    if args.check_wsl {
        if args.which.is_some() || args.port.is_some() {
            return Err(
                "Use doctor --check-wsl by itself with optional --cwd and --json.".to_string(),
            );
        }
        return Ok(run_wsl_doctor_core(args.cwd.as_deref(), args.json, cancel).await);
    }

    if let Some(ref prog) = args.which {
        let _ = check_program_name(prog, "doctor --which")?;
    }
    let port = args
        .port
        .as_deref()
        .map(|p| parse_port_str(p, "doctor --port"))
        .transpose()?;

    if let Some(p) = port
        && args.which.is_none()
        && args.cwd.is_none()
    {
        return Ok(run_port_listeners_for_port(p, args.check_excluded, args.json, cancel).await);
    }

    let host = diagnose_host(
        DoctorQuery {
            cwd: args.cwd,
            which: args.which,
            which_shell,
            one_shot: true,
        },
        None,
        cancel.clone(),
    )
    .await;

    let port_diag = match port {
        Some(p) => Some(diagnose_port_listeners(p, args.check_excluded, cancel).await),
        None => None,
    };

    let overall_ok = host.ok && port_diag.as_ref().is_none_or(|d| d.ok);
    let out = if args.json {
        let val = build_doctor_json(&host, port_diag, overall_ok, is_compact_default_enabled());
        serde_json::to_string(&val).unwrap_or_else(|_| r#"{"ok":false}"#.to_string())
    } else if let Some(pd) = port_diag {
        format!("{}\n{}", host.report, pd.report)
    } else {
        host.report
    };
    Ok((out, if overall_ok { 0 } else { 1 }))
}

fn build_doctor_json(
    host: &DoctorReport,
    port_diag: Option<PortListenersDiagnosis>,
    overall_ok: bool,
    compact: bool,
) -> Value {
    let mut val = serde_json::to_value(host).unwrap_or_else(|_| json!({ "ok": false }));
    if let Some(pd) = port_diag
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("ok".to_string(), Value::Bool(overall_ok));
        if !obj.contains_key("error_code")
            && let Some(code) = pd.error_code
            && let Ok(code_val) = serde_json::to_value(code)
        {
            obj.insert("error_code".to_string(), code_val);
        }
        if let Some(pd_hint) = pd.hint {
            let merged = match obj.get("hint").and_then(Value::as_str) {
                Some(existing) if !existing.is_empty() => format!("{existing}; {pd_hint}"),
                _ => pd_hint,
            };
            obj.insert("hint".to_string(), Value::String(merged));
        }
        obj.insert(
            "port_listeners".to_string(),
            serde_json::to_value(&pd.port_listeners).unwrap_or(Value::Null),
        );
        if let Some(ex) = pd.excluded {
            obj.insert(
                "excluded".to_string(),
                serde_json::to_value(ex).unwrap_or(Value::Null),
            );
        }
        if let Some(ranges) = pd.excluded_ranges {
            obj.insert(
                "excluded_ranges".to_string(),
                serde_json::to_value(ranges).unwrap_or(Value::Null),
            );
        }
    }
    if overall_ok && compact {
        val = compact_doctor_value(val);
    }
    val
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use uuid::Uuid;

    #[test]
    fn validates_port_numbers_and_rejects_invalid_combinations() {
        assert_eq!(parse_port_str("80", "doctor --port").unwrap(), 80);
        assert_eq!(
            parse_port_str("65535", "port-listeners <PORT>").unwrap(),
            65535
        );
        assert!(
            parse_port_str("0", "port-listeners <PORT>")
                .unwrap_err()
                .contains("port-listeners <PORT>")
        );
        assert!(parse_port_str("080", "doctor --port").is_err());
        assert!(parse_port_str("65536", "doctor --port").is_err());
        assert!(parse_port_str("abc", "doctor --port").is_err());
    }

    #[tokio::test]
    async fn standalone_diagnostic_subcommand_cores_validate_and_query_live_host() {
        // Invalid port and relative file lock path fail fast with field-scoped errors.
        let bad_port = run_port_listeners_core(
            "0",
            "port-listeners <PORT>",
            false,
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(bad_port.contains("port-listeners <PORT>"), "err={bad_port}");

        let bad_path = run_file_locks_core(
            "relative/path.txt",
            "file-locks <PATH>",
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(bad_path.contains("file-locks <PATH>"), "err={bad_path}");

        // Cancelled wsl-doctor returns structured CANCELLED report + exit code 1.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let (wsl_out, wsl_code) = run_wsl_doctor_core(None, true, cancelled).await;
        assert_eq!(wsl_code, 1);
        let wsl_json: Value = serde_json::from_str(&wsl_out).unwrap();
        assert_eq!(wsl_json["ok"], false);
        assert_eq!(wsl_json["error_code"], "CANCELLED");

        {
            // Live TCP listener check through `port-listeners` core (JSON + text + excluded ranges).
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let port_str = port.to_string();
            let my_pid = std::process::id();

            let (json_out, json_code) = run_port_listeners_core(
                &port_str,
                "port-listeners <PORT>",
                true,
                true,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(json_code, 0, "json_out={json_out}");
            let parsed: Value = serde_json::from_str(&json_out).unwrap();
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["port"], port);
            assert!(parsed["excluded_ranges"].is_array());
            assert!(
                parsed["port_listeners"]["listeners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["pid"].as_u64() == Some(u64::from(my_pid))),
                "expected current pid {my_pid} in {json_out}"
            );

            let (text_out, text_code) = run_port_listeners_core(
                &port_str,
                "port-listeners <PORT>",
                false,
                false,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(text_code, 0, "text_out={text_out}");
            assert!(
                text_out.contains(&format!("pid={my_pid}")),
                "text_out={text_out}"
            );
            drop(listener);

            // Live file-lock check through `file-locks` core (JSON + text).
            let dir = std::env::temp_dir().join(format!("gitbash-cli-locks-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            let lock_file = dir.join("held.txt");
            let handle = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&lock_file)
                .unwrap();
            let lock_path_str = lock_file.to_string_lossy().into_owned();

            let (lock_json_out, lock_json_code) = run_file_locks_core(
                &lock_path_str,
                "file-locks <PATH>",
                true,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(lock_json_code, 0, "lock_json_out={lock_json_out}");
            let lock_val: Value = serde_json::from_str(&lock_json_out).unwrap();
            assert_eq!(lock_val["ok"], true);
            assert!(
                lock_val["owners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["pid"].as_u64() == Some(u64::from(my_pid))),
                "expected current pid {my_pid} in {lock_json_out}"
            );

            let (lock_text_out, lock_text_code) = run_file_locks_core(
                &lock_path_str,
                "file-locks <PATH>",
                false,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(lock_text_code, 0, "lock_text_out={lock_text_out}");
            assert!(
                lock_text_out.contains(&my_pid.to_string()),
                "lock_text_out={lock_text_out}"
            );

            drop(handle);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn doctor_port_with_cwd_runs_host_and_port_while_port_alone_short_circuits() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let my_pid = std::process::id();
        let dir = std::env::temp_dir();

        // 1. `--port` alone (no `--which`, no `--cwd`) short-circuits to pure port report.
        let (port_only_out, port_only_code) = run_doctor_core(
            DoctorArgs {
                port: Some(port.to_string()),
                json: true,
                ..DoctorArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(port_only_code, 0, "port_only_out={port_only_out}");
        let port_only_val: Value = serde_json::from_str(&port_only_out).unwrap();
        assert_eq!(port_only_val["port"], json!(port));
        assert!(port_only_val.get("bash_path").is_none());
        assert!(port_only_val.get("cwd").is_none());

        // 2. `--port` + `--cwd` runs host diagnostics with `cwd` AND attaches `port_listeners`.
        let (combined_out, _combined_code) = run_doctor_core(
            DoctorArgs {
                port: Some(port.to_string()),
                cwd: Some(dir.to_string_lossy().into_owned()),
                json: true,
                ..DoctorArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let combined_val: Value = serde_json::from_str(&combined_out).unwrap();
        assert!(
            combined_val.get("cwd").is_some() || combined_val.get("bash_path").is_some(),
            "expected host doctor fields alongside --port --cwd, got {combined_out}"
        );
        assert!(
            combined_val["port_listeners"]["listeners"]
                .as_array()
                .is_some_and(|rows| rows
                    .iter()
                    .any(|row| row["pid"].as_u64() == Some(u64::from(my_pid)))),
            "expected port_listeners with current pid {my_pid} in {combined_out}"
        );

        drop(listener);
    }

    #[test]
    fn failing_port_doctor_json_preserves_error_code_hint_and_uncompacted_fields() {
        use crate::diag::{PortListenersTable, ServerIdentity};
        use crate::shared::error_code::ErrorCode;
        use std::collections::BTreeMap;

        let mut native_tools = BTreeMap::new();
        native_tools.insert("git".to_string(), "git.exe".to_string());
        let healthy_host = DoctorReport {
            ok: true,
            available_tools: Some(vec!["git".to_string()]),
            native_tools: Some(native_tools),
            ..DoctorReport::default()
        };
        let failing_port = PortListenersDiagnosis {
            ok: false,
            error_code: Some(ErrorCode::Cancelled),
            hint: Some("ipv4 exclusion check failed: access denied".to_string()),
            port: 8080,
            excluded: Some(None),
            excluded_ranges: None,
            port_listeners: PortListenersTable {
                port: 8080,
                available: false,
                listeners: Vec::new(),
            },
            server: ServerIdentity::default(),
            report: "port failed".to_string(),
        };

        let failed_val = build_doctor_json(&healthy_host, Some(failing_port), false, true);
        assert_eq!(failed_val["ok"], json!(false));
        assert_eq!(failed_val["error_code"], json!("CANCELLED"));
        assert_eq!(
            failed_val["hint"],
            json!("ipv4 exclusion check failed: access denied")
        );
        assert!(
            failed_val.get("native_tools").is_some(),
            "failing doctor --port JSON must not be compacted: {failed_val}"
        );

        let host_also_failed = DoctorReport {
            ok: false,
            error_code: Some(ErrorCode::InvalidCwd),
            hint: Some("bad cwd".to_string()),
            ..healthy_host.clone()
        };
        let port_hint_only = PortListenersDiagnosis {
            ok: false,
            error_code: Some(ErrorCode::Cancelled),
            hint: Some("port failed".to_string()),
            port: 8080,
            excluded: None,
            excluded_ranges: None,
            port_listeners: PortListenersTable {
                port: 8080,
                available: false,
                listeners: Vec::new(),
            },
            server: ServerIdentity::default(),
            report: "port failed".to_string(),
        };
        let both_val = build_doctor_json(&host_also_failed, Some(port_hint_only), false, true);
        assert_eq!(both_val["error_code"], json!("INVALID_CWD"));
        assert_eq!(both_val["hint"], json!("bad cwd; port failed"));

        let healthy_port = PortListenersDiagnosis {
            ok: true,
            error_code: None,
            hint: None,
            port: 8080,
            excluded: Some(Some(false)),
            excluded_ranges: None,
            port_listeners: PortListenersTable {
                port: 8080,
                available: true,
                listeners: Vec::new(),
            },
            server: ServerIdentity::default(),
            report: "ok".to_string(),
        };
        let ok_val = build_doctor_json(&healthy_host, Some(healthy_port), true, true);
        assert_eq!(ok_val["ok"], json!(true));
        assert!(ok_val.get("native_tools").is_none());
        assert_eq!(ok_val["port_listeners"]["port"], json!(8080));
    }
}
