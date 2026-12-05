//! Tier 6 CLI adapter (`exec`/`run`, `schema`, `doctor`, `wsl-doctor`, `port-listeners`,
//! `file-locks`, `audit`) plus top-level MCP server startup flags (`--tools`, `--eager-tools`).

mod audit_cmd;
mod doctor_cmd;
mod exec_args;
mod exec_cmd;
mod schema_cmd;

use crate::session::BuildOutputCompactor;
use crate::shared::tools::ToolFilter;
use crate::shared::{PACKAGE_NAME, PACKAGE_VERSION, build_info_json};
use audit_cmd::{AuditQueryArgs, run_audit_clean, run_audit_query};
use clap::{ArgAction, Args, Parser, Subcommand, error::ErrorKind};
use doctor_cmd::{
    DoctorArgs, FileLocksArgs, PortListenersArgs, WslDoctorArgs, run_doctor, run_file_locks,
    run_port_listeners, run_wsl_doctor,
};
use exec_args::ExecArgs;
use exec_cmd::run_exec;
use schema_cmd::{SchemaArgs, run_schema};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const VERSION_STR: &str = PACKAGE_VERSION;

/// Outcome of CLI argument parsing/execution returned to `main.rs` so Tier 6 `cli` and `mcp`
/// stay strictly decoupled.
#[derive(Debug)]
pub enum CliAction {
    /// Start the MCP stdio server with the parsed tool filter and optional static `--workspace`.
    ServeMcp {
        filter: ToolFilter,
        workspace: Option<PathBuf>,
    },
    /// Exit the process with the given exit code.
    Exit(i32),
}

#[derive(Debug, Parser)]
#[command(
    name = PACKAGE_NAME,
    version = VERSION_STR,
    about = "Native Rust Git Bash (MSYS2), PowerShell, Python & WSL 2 MCP server and CLI for Windows",
    disable_version_flag = true,
    propagate_version = false,
)]
struct Cli {
    /// Print version information (`agyrs-shell <version>`)
    #[arg(short = 'v', short_alias = 'V', long = "version", action = ArgAction::Version)]
    version: Option<bool>,

    /// Print compile-time build provenance JSON
    #[arg(long = "build-info")]
    build_info: bool,

    /// Comma-separated subset of MCP tools to expose when running as an MCP stdio server
    #[arg(long = "tools", value_name = "LIST")]
    tools: Option<String>,

    /// Comma-separated subset of MCP tools to mark `anthropic/alwaysLoad: true`, or `none`
    #[arg(long = "eager-tools", value_name = "LIST|none")]
    eager_tools: Option<String>,

    /// Expose only read-only MCP tools (`annotations.readOnlyHint == true`) when running as an MCP stdio server
    #[arg(long = "read-only")]
    read_only: bool,

    /// Default workspace directory when running as an MCP stdio server (avoids `roots/list`)
    #[arg(long = "workspace", value_name = "DIR")]
    workspace: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Execute one foreground command via --stdin-json/'-', positional JSON, or named flags (alias: run)
    #[command(alias = "run")]
    Exec(ExecArgs),

    /// Print MCP JSON Schema for all tools or one tool
    Schema(SchemaArgs),

    /// Diagnose local host Bash/PowerShell environment
    Doctor(DoctorArgs),

    /// Diagnose WSL 2 distribution, Linux tools, mounts and systemd job control (alias: wsl_doctor)
    #[command(name = "wsl-doctor", alias = "wsl_doctor")]
    WslDoctor(WslDoctorArgs),

    /// Inspect local Windows TCP listeners on a port (alias: port_listeners)
    #[command(name = "port-listeners", alias = "port_listeners")]
    PortListeners(PortListenersArgs),

    /// List Windows processes holding open handles on an absolute file path (alias: file_locks)
    #[command(name = "file-locks", alias = "file_locks")]
    FileLocks(FileLocksArgs),

    /// Query audit logs or clean expired spill files
    Audit(AuditCliArgs),
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
struct AuditCliArgs {
    #[command(subcommand)]
    subcommand: Option<AuditSubcommand>,

    #[command(flatten)]
    query: AuditQueryArgs,
}

#[derive(Debug, Subcommand)]
enum AuditSubcommand {
    /// Remove expired temporary spill and script files
    Clean {
        /// Also remove spill files owned by dead processes regardless of age
        #[arg(long)]
        force: bool,
        /// Output JSON cleanup report
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn resolve_path_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

pub(super) fn error_json(message: &str) -> String {
    serde_json::to_string(&json!({ "ok": false, "error": message }))
        .unwrap_or_else(|_| r#"{"ok":false,"error":"cli error"}"#.to_string())
}

fn raw_wants_json(args: &[String]) -> bool {
    let cmd = args.first().map(String::as_str);
    if matches!(cmd, Some("exec" | "run")) {
        return true;
    }
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--json")
}

fn format_cli_error(args: &[String], message: &str) -> (String, String, i32) {
    if raw_wants_json(args) {
        (error_json(message), String::new(), 1)
    } else {
        (String::new(), message.to_string(), 1)
    }
}

fn emit_cli_error(args: &[String], message: &str) -> i32 {
    let (stdout, stderr, code) = format_cli_error(args, message);
    if !stdout.is_empty() {
        println!("{stdout}");
    }
    if !stderr.is_empty() {
        eprintln!("{stderr}");
    }
    code
}

fn canonicalize_workspace_dir(ws: &Path) -> Result<PathBuf, String> {
    if !ws.is_dir() {
        return Err(format!(
            "--workspace path is not an existing directory: {}",
            ws.display()
        ));
    }
    let abs = std::fs::canonicalize(ws).or_else(|_| {
        if ws.is_absolute() {
            Ok(ws.to_path_buf())
        } else {
            std::env::current_dir().map(|cwd| cwd.join(ws))
        }
    });
    let Ok(resolved) = abs else {
        return Err(format!(
            "--workspace path could not be resolved to an absolute directory: {}",
            ws.display()
        ));
    };
    let s = resolved.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        Ok(PathBuf::from(format!(r"\\{unc}")))
    } else if let Some(local) = s.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(local))
    } else {
        Ok(resolved)
    }
}

/// Primary CLI entrypoint invoked by `main.rs` whenever command-line arguments are non-empty.
pub async fn run_cli(args: Vec<String>) -> CliAction {
    run_cli_as(PACKAGE_NAME, args).await
}

/// Run shell subcommands with the invoking executable's public name in generated help.
pub async fn run_cli_as(program: &'static str, args: Vec<String>) -> CliAction {
    run_cli_as_with_compactor(program, args, None).await
}

/// Run shell subcommands with the invoking executable's public name and an optional
/// host-injected [`BuildOutputCompactor`] for `exec --verify-compact`.
pub async fn run_cli_as_with_compactor(
    bin_name: &str,
    args: Vec<String>,
    output_compactor: Option<Arc<dyn BuildOutputCompactor>>,
) -> CliAction {
    let argv = std::iter::once(bin_name.to_string()).chain(args.iter().cloned());
    let parsed = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                print!("{err}");
                return CliAction::Exit(0);
            }
            let message = err.to_string();
            return CliAction::Exit(emit_cli_error(&args, message.trim_end()));
        }
    };

    let has_mcp_flags = parsed.tools.is_some()
        || parsed.eager_tools.is_some()
        || parsed.read_only
        || parsed.workspace.is_some();

    if parsed.build_info {
        if has_mcp_flags || parsed.command.is_some() {
            return CliAction::Exit(emit_cli_error(
                &args,
                "--build-info cannot be combined with subcommands or MCP server flags.",
            ));
        }
        println!("{}", build_info_json());
        return CliAction::Exit(0);
    }

    let Some(command) = parsed.command else {
        if has_mcp_flags {
            let workspace = match parsed.workspace.as_deref() {
                Some(ws) => match canonicalize_workspace_dir(ws) {
                    Ok(canon) => Some(canon),
                    Err(msg) => return CliAction::Exit(emit_cli_error(&args, &msg)),
                },
                None => None,
            };
            return match ToolFilter::parse_with_read_only(
                parsed.tools.as_deref(),
                parsed.eager_tools.as_deref(),
                parsed.read_only,
            ) {
                Ok(filter) => CliAction::ServeMcp { filter, workspace },
                Err(msg) => CliAction::Exit(emit_cli_error(&args, &msg)),
            };
        }
        let mut help_cmd = <Cli as clap::CommandFactory>::command();
        let _ = help_cmd.print_help();
        println!();
        return CliAction::Exit(0);
    };

    if has_mcp_flags {
        return CliAction::Exit(emit_cli_error(
            &args,
            "--tools, --eager-tools, --read-only and --workspace apply only when starting the MCP stdio server (without a subcommand).",
        ));
    }

    let outcome: Result<i32, String> = match command {
        CliCommand::Exec(exec_args) => run_exec(exec_args, output_compactor).await,
        CliCommand::Schema(schema_args) => run_schema(schema_args),
        CliCommand::Doctor(doctor_args) => run_doctor(doctor_args).await,
        CliCommand::WslDoctor(wsl_args) => run_wsl_doctor(wsl_args).await,
        CliCommand::PortListeners(port_args) => run_port_listeners(port_args).await,
        CliCommand::FileLocks(lock_args) => run_file_locks(lock_args).await,
        CliCommand::Audit(audit) => match audit.subcommand {
            Some(AuditSubcommand::Clean { force, json }) => Ok(run_audit_clean(force, json)),
            None => run_audit_query(audit.query),
        },
    };

    match outcome {
        Ok(code) => CliAction::Exit(code),
        Err(msg) => CliAction::Exit(emit_cli_error(&args, &msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let full = std::iter::once(PACKAGE_NAME).chain(args.iter().copied());
        Cli::try_parse_from(full)
    }

    #[test]
    fn parses_all_subcommands_aliases_version_and_mcp_filter_flags() {
        // Version flags (-v, -V, --version)
        for flag in ["-v", "-V", "--version"] {
            let err = parse(&[flag]).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::DisplayVersion);
            assert_eq!(
                err.to_string().trim(),
                format!("{PACKAGE_NAME} {PACKAGE_VERSION}")
            );
        }

        let bi = parse(&["--build-info"]).unwrap();
        assert!(bi.build_info);
        assert!(bi.command.is_none());
        let bi_json = build_info_json();
        assert_eq!(bi_json["name"], PACKAGE_NAME);
        assert_eq!(bi_json["version"], PACKAGE_VERSION);
        assert!(bi_json["git_sha"].is_string());
        assert!(bi_json["profile"].is_string());
        assert!(bi_json["target"].is_string());

        // Top-level MCP --tools / --eager-tools flags
        let mcp_flags = parse(&["--tools", "exec,log_read", "--eager-tools", "none"]).unwrap();
        assert!(mcp_flags.command.is_none());
        assert_eq!(mcp_flags.tools.as_deref(), Some("exec,log_read"));
        assert_eq!(mcp_flags.eager_tools.as_deref(), Some("none"));

        // Removed subcommands init / uninstall / remove / update are rejected.
        for removed in ["init", "uninstall", "remove", "update"] {
            assert!(parse(&[removed]).is_err(), "{removed} should be rejected");
        }

        // exec & alias run (stdin-json, positional '-', positional JSON, named flags, --pretty)
        let c1 = parse(&["run", "--stdin-json", "--log-dir", "out", "--pretty"]).unwrap();
        match c1.command {
            Some(CliCommand::Exec(a)) => {
                assert!(a.stdin_json);
                assert_eq!(a.log_dir.as_deref(), Some("out"));
                assert!(a.pretty);
            }
            other => panic!("unexpected for run --stdin-json: {other:?}"),
        }

        let c_dash = parse(&["exec", "-", "--pretty"]).unwrap();
        match c_dash.command {
            Some(CliCommand::Exec(a)) => {
                assert_eq!(a.input.as_deref(), Some("-"));
                assert!(a.pretty);
            }
            other => panic!("unexpected for exec -: {other:?}"),
        }

        let c_pos = parse(&["exec", r#"{"command":"echo ok"}"#]).unwrap();
        match c_pos.command {
            Some(CliCommand::Exec(a)) => {
                assert_eq!(a.input.as_deref(), Some(r#"{"command":"echo ok"}"#));
            }
            other => panic!("unexpected for positional json: {other:?}"),
        }

        let c_named = parse(&[
            "exec",
            "--command",
            "echo hi",
            "--shell",
            "pwsh",
            "--cwd",
            r"D:\agyrs",
            "--timeout-ms",
            "5000",
            "--login",
            "--stdin",
            "in",
            "--merge-stderr",
            "--no-strip-ansi",
            "--output-encoding",
            "gb18030",
            "--tail-bytes",
            "2048",
            "--tail-lines",
            "10",
            "--filter-regex",
            "hi",
            "--context-lines",
            "2",
            "--case-insensitive",
            "--max-output-bytes",
            "1024",
            "--pretty",
            "--log-dir",
            "logs",
        ])
        .unwrap();
        match c_named.command {
            Some(CliCommand::Exec(a)) => {
                assert_eq!(a.command.as_deref(), Some("echo hi"));
                assert_eq!(a.shell.as_deref(), Some("pwsh"));
                assert_eq!(a.cwd.as_deref(), Some(r"D:\agyrs"));
                assert_eq!(a.timeout_ms, Some(5000));
                assert!(a.login);
                assert_eq!(a.stdin.as_deref(), Some("in"));
                assert!(a.merge_stderr);
                assert!(a.no_strip_ansi);
                assert_eq!(a.output_encoding.as_deref(), Some("gb18030"));
                assert_eq!(a.tail_bytes, Some(2048));
                assert_eq!(a.tail_lines, Some(10));
                assert_eq!(a.filter_regex.as_deref(), Some("hi"));
                assert_eq!(a.context_lines, Some(2));
                assert!(a.case_insensitive);
                assert_eq!(a.max_output_bytes, Some(1024));
                assert!(a.pretty);
                assert_eq!(a.log_dir.as_deref(), Some("logs"));
            }
            other => panic!("unexpected for named exec: {other:?}"),
        }

        let c_compact = parse(&["exec", "--command", "cargo test", "--verify-compact"]).unwrap();
        match c_compact.command {
            Some(CliCommand::Exec(a)) => {
                assert_eq!(a.command.as_deref(), Some("cargo test"));
                assert!(a.verify_compact);
            }
            other => panic!("unexpected for exec --verify-compact: {other:?}"),
        }

        // schema subcommand
        let c_schema_all = parse(&["schema", "--pretty"]).unwrap();
        match c_schema_all.command {
            Some(CliCommand::Schema(s)) => {
                assert!(s.tool.is_none());
                assert!(s.pretty);
            }
            other => panic!("unexpected for schema: {other:?}"),
        }
        let c_schema_one = parse(&["schema", "wsl-doctor"]).unwrap();
        match c_schema_one.command {
            Some(CliCommand::Schema(s)) => {
                assert_eq!(s.tool.as_deref(), Some("wsl-doctor"));
                assert!(!s.pretty);
            }
            other => panic!("unexpected for schema wsl-doctor: {other:?}"),
        }

        // doctor local flags (removed --target / --probe and legacy composite flags rejected)
        let c5 = parse(&["doctor", "--which", "git", "--json"]).unwrap();
        assert!(matches!(
            c5.command,
            Some(CliCommand::Doctor(DoctorArgs { json: true, .. }))
        ));
        assert!(parse(&["doctor", "--target", "all"]).is_err());
        assert!(parse(&["doctor", "--probe"]).is_err());
        assert!(parse(&["doctor", "--check-wsl"]).is_err());
        assert!(parse(&["doctor", "--port", "8080"]).is_err());
        assert!(parse(&["doctor", "--check-excluded"]).is_err());
        assert!(parse(&["doctor", "--file-locks", r"C:\demo.txt"]).is_err());

        // wsl-doctor & alias wsl_doctor
        for cmd in ["wsl-doctor", "wsl_doctor"] {
            let parsed = parse(&[cmd, "--cwd", "/tmp", "--json"]).unwrap();
            match parsed.command {
                Some(CliCommand::WslDoctor(WslDoctorArgs { cwd, json })) => {
                    assert_eq!(cwd.as_deref(), Some("/tmp"));
                    assert!(json);
                }
                other => panic!("unexpected for {cmd}: {other:?}"),
            }
        }

        // port-listeners & alias port_listeners
        for cmd in ["port-listeners", "port_listeners"] {
            let parsed = parse(&[cmd, "8080", "--check-excluded", "--json"]).unwrap();
            match parsed.command {
                Some(CliCommand::PortListeners(PortListenersArgs {
                    port,
                    check_excluded,
                    json,
                })) => {
                    assert_eq!(port, "8080");
                    assert!(check_excluded);
                    assert!(json);
                }
                other => panic!("unexpected for {cmd}: {other:?}"),
            }
        }

        // file-locks & alias file_locks
        for cmd in ["file-locks", "file_locks"] {
            let parsed = parse(&[cmd, r"D:\temp\demo.lock", "--json"]).unwrap();
            match parsed.command {
                Some(CliCommand::FileLocks(FileLocksArgs { path, json })) => {
                    assert_eq!(path, r"D:\temp\demo.lock");
                    assert!(json);
                }
                other => panic!("unexpected for {cmd}: {other:?}"),
            }
        }

        // audit clean & audit query
        let c6 = parse(&["audit", "clean", "--force", "--json"]).unwrap();
        assert!(matches!(
            c6.command,
            Some(CliCommand::Audit(AuditCliArgs {
                subcommand: Some(AuditSubcommand::Clean {
                    force: true,
                    json: true
                }),
                ..
            }))
        ));

        let c7 = parse(&["audit", "-n", "10", "--errors", "--json"]).unwrap();
        match c7.command {
            Some(CliCommand::Audit(a)) => {
                assert!(a.subcommand.is_none());
                assert_eq!(a.query.limit.as_deref(), Some("10"));
                assert!(a.query.errors);
                assert!(a.query.json);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(parse(&["audit", "--errors", "clean"]).is_err());
    }

    #[tokio::test]
    async fn run_cli_routes_mcp_tool_filter_and_rejects_invalid_combinations() {
        let action = run_cli(vec![
            "--tools".to_string(),
            "exec,log_read".to_string(),
            "--eager-tools".to_string(),
            "none".to_string(),
        ])
        .await;
        match action {
            CliAction::ServeMcp { filter, workspace } => {
                assert!(filter.is_enabled("exec"));
                assert!(filter.is_enabled("log_read"));
                assert!(!filter.is_enabled("doctor"));
                assert!(!filter.is_eager("exec"));
                assert!(workspace.is_none());
            }
            CliAction::Exit(code) => panic!("expected ServeMcp, got Exit({code})"),
        }

        // --read-only and --workspace route to ServeMcp cleanly.
        let temp_ws = std::env::temp_dir();
        let expected_ws = canonicalize_workspace_dir(&temp_ws)
            .expect("temp_dir must canonicalize as an existing directory");
        let ro_ws_action = run_cli(vec![
            "--read-only".to_string(),
            "--workspace".to_string(),
            temp_ws.to_string_lossy().into_owned(),
        ])
        .await;
        match ro_ws_action {
            CliAction::ServeMcp { filter, workspace } => {
                assert!(!filter.is_enabled("exec"));
                assert!(filter.is_enabled("job_wait"));
                assert_eq!(workspace.as_deref(), Some(expected_ws.as_path()));
            }
            CliAction::Exit(code) => panic!("expected ServeMcp, got Exit({code})"),
        }

        // Invalid tool name exits 1.
        let bad_tool = run_cli(vec!["--tools".to_string(), "request_status".to_string()]).await;
        assert!(matches!(bad_tool, CliAction::Exit(1)));

        // Combining --tools with a CLI subcommand exits 1.
        let combined = run_cli(vec![
            "--tools".to_string(),
            "exec".to_string(),
            "doctor".to_string(),
        ])
        .await;
        assert!(matches!(combined, CliAction::Exit(1)));

        // schema subcommand exits 0 for valid tool / alias and 1 for unknown tool.
        assert!(matches!(
            run_cli(vec!["schema".to_string()]).await,
            CliAction::Exit(0)
        ));
        assert!(matches!(
            run_cli(vec![
                "schema".to_string(),
                "job-wait".to_string(),
                "--pretty".to_string(),
            ])
            .await,
            CliAction::Exit(0)
        ));
        assert!(matches!(
            run_cli(vec!["schema".to_string(), "does_not_exist".to_string()]).await,
            CliAction::Exit(1)
        ));

        // Relative --workspace . canonicalizes to a non-empty absolute directory.
        let dot_ws = run_cli(vec!["--workspace".to_string(), ".".to_string()]).await;
        match dot_ws {
            CliAction::ServeMcp {
                workspace: Some(ws),
                ..
            } => {
                assert!(ws.is_absolute(), "--workspace . must canonicalize: {ws:?}");
                assert!(ws.is_dir(), "--workspace . must exist as dir: {ws:?}");
            }
            other => panic!("expected ServeMcp with canonicalized workspace, got {other:?}"),
        }

        // exec with no args or conflicting modes exits 1 without blocking on stdin.
        assert!(matches!(
            run_cli(vec!["exec".to_string()]).await,
            CliAction::Exit(1)
        ));
        assert!(matches!(
            run_cli(vec![
                "exec".to_string(),
                "--stdin-json".to_string(),
                "--command".to_string(),
                "echo hi".to_string(),
            ])
            .await,
            CliAction::Exit(1)
        ));
    }

    #[test]
    fn audit_json_errors_route_to_stdout_like_other_json_subcommands() {
        for raw_args in [
            vec!["audit", "--json"],
            vec!["audit", "--id", "aud-1", "--errors", "--json"],
            vec!["doctor", "--json"],
        ] {
            let args: Vec<String> = raw_args.into_iter().map(str::to_string).collect();
            let (stdout, stderr, code) = format_cli_error(&args, "bad audit flag");
            assert_eq!(code, 1);
            assert!(
                stderr.is_empty(),
                "expected JSON error on stdout for {args:?}, got stderr={stderr:?}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(parsed["ok"], json!(false));
            assert_eq!(parsed["error"], json!("bad audit flag"));
        }

        let plain_args = vec!["audit".to_string(), "--errors".to_string()];
        let (stdout, stderr, code) = format_cli_error(&plain_args, "plain error");
        assert_eq!(code, 1);
        assert!(stdout.is_empty());
        assert_eq!(stderr, "plain error");
    }
}
