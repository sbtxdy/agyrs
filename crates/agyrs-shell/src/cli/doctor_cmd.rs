//! `agyrs doctor`, `port-listeners`, and `file-locks` local CLI diagnostics.

use super::doctor_performance;
use crate::diag::{
    DoctorQuery, DoctorReport, ListenerFilter, WhichShell, check_file_lock_path,
    check_program_name, compact_doctor_value, diagnose_filtered_port_listeners, diagnose_host,
    diagnose_path_locks,
};
use crate::shared::limits::MAX_PORT;
use crate::shared::settings::is_compact_default_enabled;
use clap::Args;
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// CLI flags for `agyrs doctor`.
#[derive(Debug, Clone, Default, Args)]
pub struct DoctorArgs {
    /// Select the plugin profile and its default IPC directory for --performance
    #[arg(long, value_parser = ["antigravity"], requires = "performance")]
    pub host: Option<String>,
    /// Sample plugin output limits, CPU parallelism and default IPC discovery metadata (250 ms)
    #[arg(long, requires = "host", conflicts_with_all = ["cwd", "which", "which_shell"])]
    pub performance: bool,
    /// Working directory for local Bash/PowerShell diagnostics
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// Resolve a single program name in Bash or PowerShell
    #[arg(long, value_name = "PROG")]
    pub which: Option<String>,
    /// Shell used by `--which` (`bash` or `pwsh`)
    #[arg(long, value_name = "SHELL")]
    pub which_shell: Option<String>,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

/// CLI flags for `agyrs port-listeners`.
#[derive(Debug, Clone, Default, Args)]
pub struct PortListenersArgs {
    /// Local TCP port number (1-65535)
    #[arg(
        value_name = "PORT",
        required_unless_present = "all",
        conflicts_with = "all"
    )]
    pub port: Option<String>,
    /// Include all local TCP listening ports
    #[arg(long, conflicts_with = "check_excluded")]
    pub all: bool,
    /// Only listeners owned by this process ID
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub pid: Option<u32>,
    /// Match part of the process name, ignoring case
    #[arg(long, visible_alias = "filter", value_name = "NAME")]
    pub process: Option<String>,
    /// Match the exact local IPv4 or IPv6 address
    #[arg(long, value_name = "IP")]
    pub address: Option<std::net::IpAddr>,
    /// Also check Windows excluded TCP port ranges via netsh
    #[arg(long)]
    pub check_excluded: bool,
    /// Output JSON report
    #[arg(long)]
    pub json: bool,
}

/// CLI flags for `agyrs file-locks`.
#[derive(Debug, Clone, Default, Args)]
pub struct FileLocksArgs {
    /// Absolute Windows file or directory path (drive letter or UNC)
    #[arg(value_name = "PATH")]
    pub path: String,
    /// Subdirectory levels to include (0..=8). Scans up to 256 files and 1024 entries.
    #[arg(long, visible_alias = "depth", default_value_t = 1, value_parser = clap::value_parser!(u8).range(..=8))]
    pub max_depth: u8,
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

pub(crate) async fn run_port_listeners_core(
    args: PortListenersArgs,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let port = match (args.port.as_deref(), args.all) {
        (Some(raw), false) => Some(parse_port_str(raw, "port-listeners <PORT>")?),
        (None, true) if !args.check_excluded => None,
        _ => return Err("Use port-listeners <PORT> [--check-excluded] or --all.".into()),
    };
    let process = args
        .process
        .as_deref()
        .map(|raw| check_program_name(raw.trim(), "port-listeners --process"))
        .transpose()?;
    let filter = ListenerFilter {
        pid: args.pid,
        address: args.address,
        process,
    };
    let diag = diagnose_filtered_port_listeners(port, filter, args.check_excluded, cancel).await;
    Ok(format_diag_output(&diag, diag.ok, &diag.report, args.json))
}

pub(crate) async fn run_file_locks_core(
    args: FileLocksArgs,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    let checked = check_file_lock_path(&args.path, "file-locks <PATH>")?;
    let diag = diagnose_path_locks(&checked, Some(args.max_depth), cancel).await;
    Ok(format_diag_output(&diag, diag.ok, &diag.report, args.json))
}

/// CLI entrypoint for `agyrs port-listeners` (alias: `port_listeners`).
pub async fn run_port_listeners(args: PortListenersArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_port_listeners_core(args, CancellationToken::new()).await?,
    ))
}

/// CLI entrypoint for `agyrs file-locks` (alias: `file_locks`).
pub async fn run_file_locks(args: FileLocksArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_file_locks_core(args, CancellationToken::new()).await?,
    ))
}

/// CLI entrypoint for `agyrs doctor`.
pub async fn run_doctor(args: DoctorArgs) -> Result<i32, String> {
    Ok(emit_diag_output(
        run_doctor_core(args, CancellationToken::new()).await?,
    ))
}

pub(crate) async fn run_doctor_core(
    args: DoctorArgs,
    cancel: CancellationToken,
) -> Result<(String, i32), String> {
    if args.performance {
        if args.host.as_deref() != Some("antigravity") {
            return Err(doctor_performance::USAGE.into());
        }
        return doctor_performance::run(args.json, cancel).await;
    }

    let which_shell = match args.which_shell.as_deref() {
        None => None,
        Some(raw) => match WhichShell::parse(raw) {
            Some(s) => Some(s),
            None => {
                return Err("Use --which-shell bash|pwsh with --which PROGRAM.".to_string());
            }
        },
    };
    if which_shell.is_some() && args.which.is_none() {
        return Err("Use --which-shell bash|pwsh with --which PROGRAM.".to_string());
    }

    if let Some(ref prog) = args.which {
        let _ = check_program_name(prog, "doctor --which")?;
    }

    let host = diagnose_host(
        DoctorQuery {
            cwd: args.cwd,
            which: args.which,
            which_shell,
        },
        None,
        cancel,
    )
    .await;

    let out = if args.json {
        let val = build_doctor_json(&host, is_compact_default_enabled());
        serde_json::to_string(&val).unwrap_or_else(|_| r#"{"ok":false}"#.to_string())
    } else {
        host.report
    };
    Ok((out, if host.ok { 0 } else { 1 }))
}

fn build_doctor_json(host: &DoctorReport, compact: bool) -> Value {
    let mut val = serde_json::to_value(host).unwrap_or_else(|_| json!({ "ok": false }));
    if host.ok && compact {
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
        assert_eq!(parse_port_str("80", "port-listeners <PORT>").unwrap(), 80);
        assert_eq!(
            parse_port_str("65535", "port-listeners <PORT>").unwrap(),
            65535
        );
        assert!(
            parse_port_str("0", "port-listeners <PORT>")
                .unwrap_err()
                .contains("port-listeners <PORT>")
        );
        assert!(parse_port_str("080", "port-listeners <PORT>").is_err());
        assert!(parse_port_str("65536", "port-listeners <PORT>").is_err());
        assert!(parse_port_str("abc", "port-listeners <PORT>").is_err());
    }

    #[tokio::test]
    async fn standalone_diagnostic_subcommand_cores_validate_and_query_live_host() {
        // Invalid port and relative file lock path fail fast with field-scoped errors.
        let bad_port = run_port_listeners_core(
            PortListenersArgs {
                port: Some("0".into()),
                json: true,
                ..PortListenersArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(bad_port.contains("port-listeners <PORT>"), "err={bad_port}");

        let bad_path = run_file_locks_core(
            FileLocksArgs {
                path: "relative/path.txt".into(),
                max_depth: 1,
                json: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(bad_path.contains("file-locks <PATH>"), "err={bad_path}");

        {
            // Live TCP listener check through `port-listeners` core (JSON + text + excluded ranges).
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let port_str = port.to_string();
            let my_pid = std::process::id();

            let (json_out, json_code) = run_port_listeners_core(
                PortListenersArgs {
                    port: Some(port_str.clone()),
                    check_excluded: true,
                    json: true,
                    ..PortListenersArgs::default()
                },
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
                PortListenersArgs {
                    port: Some(port_str),
                    json: false,
                    ..PortListenersArgs::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(text_code, 0, "text_out={text_out}");
            assert!(
                text_out.contains(&format!("pid={my_pid}")),
                "text_out={text_out}"
            );
            let (all_out, all_code) = run_port_listeners_core(
                PortListenersArgs {
                    all: true,
                    pid: Some(my_pid),
                    address: Some("127.0.0.1".parse().unwrap()),
                    json: true,
                    ..PortListenersArgs::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(all_code, 0, "all_out={all_out}");
            let all_json: Value = serde_json::from_str(&all_out).unwrap();
            assert!(all_json["port"].is_null());
            assert!(
                all_json["port_listeners"]["listeners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["port"] == port && row["pid"] == my_pid)
            );
            drop(listener);

            // Live file-lock check through `file-locks` core (JSON + text).
            let dir = std::env::temp_dir().join(format!("agyrs-cli-locks-{}", Uuid::new_v4()));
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
                FileLocksArgs {
                    path: lock_path_str.clone(),
                    max_depth: 1,
                    json: true,
                },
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

            let (directory_out, directory_code) = run_file_locks_core(
                FileLocksArgs {
                    path: dir.to_string_lossy().into_owned(),
                    max_depth: 1,
                    json: true,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(directory_code, 0, "directory_out={directory_out}");
            let directory_json: Value = serde_json::from_str(&directory_out).unwrap();
            assert_eq!(directory_json["scan"]["files"], 1);
            assert_eq!(directory_json["scan"]["max_depth"], 1);
            assert_eq!(directory_json["owners"][0]["pid"], my_pid);

            let (lock_text_out, lock_text_code) = run_file_locks_core(
                FileLocksArgs {
                    path: lock_path_str,
                    max_depth: 1,
                    json: false,
                },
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
    async fn doctor_core_validates_which_shell_and_runs_host_diagnosis() {
        let missing_which = run_doctor_core(
            DoctorArgs {
                which_shell: Some("pwsh".to_string()),
                ..DoctorArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(missing_which.contains("--which-shell"));

        let bad_shell = run_doctor_core(
            DoctorArgs {
                which: Some("git".to_string()),
                which_shell: Some("cmd".to_string()),
                ..DoctorArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(bad_shell.contains("--which-shell"));

        let dir = std::env::temp_dir();
        let (out, _code) = run_doctor_core(
            DoctorArgs {
                cwd: Some(dir.to_string_lossy().into_owned()),
                json: true,
                ..DoctorArgs::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let val: Value = serde_json::from_str(&out).unwrap();
        assert!(
            val.get("cwd").is_some() || val.get("bash_path").is_some(),
            "expected host doctor fields, got {out}"
        );
        assert!(val.get("port_listeners").is_none());
    }

    #[test]
    fn doctor_json_compacts_healthy_host_and_preserves_failed_host_fields() {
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

        let ok_val = build_doctor_json(&healthy_host, true);
        assert_eq!(ok_val["ok"], json!(true));
        assert!(ok_val.get("native_tools").is_none());

        let failed_host = DoctorReport {
            ok: false,
            error_code: Some(ErrorCode::InvalidCwd),
            hint: Some("bad cwd".to_string()),
            ..healthy_host
        };
        let failed_val = build_doctor_json(&failed_host, true);
        assert_eq!(failed_val["ok"], json!(false));
        assert_eq!(failed_val["error_code"], json!("INVALID_CWD"));
        assert_eq!(failed_val["hint"], json!("bad cwd"));
        assert!(
            failed_val.get("native_tools").is_some(),
            "failing doctor JSON must not be compacted: {failed_val}"
        );
    }
}
