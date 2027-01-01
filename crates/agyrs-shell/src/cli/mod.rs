//! Tier 6 CLI adapter (`exec`/`run`, `schema`, `doctor`, `port-listeners`,
//! `file-locks`, `audit`).

mod audit_cmd;
mod doctor_cmd;
mod doctor_performance;
mod exec_args;
mod exec_cmd;
#[cfg(test)]
#[path = "readme_tests.rs"]
mod readme_tests;
mod schema_cmd;

use crate::session::BuildOutputCompactor;
use crate::shared::{PACKAGE_NAME, PACKAGE_VERSION, build_info_json};
use audit_cmd::{AuditQueryArgs, run_audit_clean, run_audit_query};
use clap::{ArgAction, Args, Parser, Subcommand, error::ErrorKind};
use doctor_cmd::{
    DoctorArgs, FileLocksArgs, PortListenersArgs, run_doctor, run_file_locks, run_port_listeners,
};
use exec_args::ExecArgs;
use exec_cmd::run_exec;
use schema_cmd::{SchemaArgs, run_schema};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const VERSION_STR: &str = PACKAGE_VERSION;

#[derive(Debug, Parser)]
#[command(
    name = PACKAGE_NAME,
    version = VERSION_STR,
    about = "Native Rust Git Bash (MSYS2), PowerShell & Python CLI for Windows",
    disable_version_flag = true,
    propagate_version = false,
)]
struct Cli {
    /// Print version information (`agyrs <version>`)
    #[arg(short = 'v', short_alias = 'V', long = "version", action = ArgAction::Version)]
    version: Option<bool>,

    /// Print compile-time build provenance JSON
    #[arg(long = "build-info")]
    build_info: bool,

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

    /// Diagnose Bash/PowerShell or sample plugin host performance
    Doctor(DoctorArgs),

    /// Inspect local Windows TCP listeners on a port (alias: port_listeners)
    #[command(name = "port-listeners", alias = "port_listeners")]
    PortListeners(PortListenersArgs),

    /// Find processes using a file or files in a directory by absolute path (alias: file_locks)
    #[command(name = "file-locks", alias = "file_locks")]
    FileLocks(FileLocksArgs),

    /// Query audit logs or clean expired and over-budget spill files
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
    /// Remove expired spill and script files. Above 512 MiB, also remove the oldest
    /// eligible files even if unexpired. Files owned by live sessions are protected.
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

/// Format an error for the shell subcommand, including errors detected before dispatch.
pub fn format_cli_error(args: &[String], message: &str) -> (String, String, i32) {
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

/// Run shell subcommands with the invoking executable's public name and an optional
/// host-injected [`BuildOutputCompactor`] for `exec --verify-compact`.
pub async fn run_cli_as_with_compactor(
    bin_name: &str,
    args: Vec<String>,
    output_compactor: Option<Arc<dyn BuildOutputCompactor>>,
) -> i32 {
    let argv = std::iter::once(bin_name.to_string()).chain(args.iter().cloned());
    let parsed = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                print!("{err}");
                return 0;
            }
            // Clap can quote arbitrary input in errors, including a path passed as a host.
            if args.first().is_some_and(|cmd| cmd == "doctor")
                && args
                    .iter()
                    .any(|arg| matches!(arg.split('=').next(), Some("--host" | "--performance")))
            {
                if args.iter().enumerate().any(|(i, arg)| {
                    let host = if arg == "--host" {
                        args.get(i + 1).map(String::as_str)
                    } else {
                        arg.strip_prefix("--host=")
                    };
                    host.is_some_and(|value| value.trim().eq_ignore_ascii_case("codex"))
                }) {
                    return emit_cli_error(
                        &args,
                        &format!("The Codex host is retired. {}", doctor_performance::USAGE),
                    );
                }
                return emit_cli_error(&args, doctor_performance::USAGE);
            }
            let message = err.to_string();
            return emit_cli_error(&args, message.trim_end());
        }
    };

    if parsed.build_info {
        if parsed.command.is_some() {
            return emit_cli_error(&args, "--build-info cannot be combined with subcommands.");
        }
        println!("{}", build_info_json());
        return 0;
    }

    let Some(command) = parsed.command else {
        let mut help_cmd = <Cli as clap::CommandFactory>::command();
        let _ = help_cmd.print_help();
        println!();
        return 0;
    };

    let outcome: Result<i32, String> = match command {
        CliCommand::Exec(exec_args) => run_exec(exec_args, output_compactor).await,
        CliCommand::Schema(schema_args) => run_schema(schema_args),
        CliCommand::Doctor(doctor_args) => run_doctor(doctor_args).await,
        CliCommand::PortListeners(port_args) => run_port_listeners(port_args).await,
        CliCommand::FileLocks(lock_args) => run_file_locks(lock_args).await,
        CliCommand::Audit(audit) => match audit.subcommand {
            Some(AuditSubcommand::Clean { force, json }) => Ok(run_audit_clean(force, json)),
            None => run_audit_query(audit.query),
        },
    };

    match outcome {
        Ok(code) => code,
        Err(msg) => emit_cli_error(&args, &msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let full = std::iter::once(PACKAGE_NAME).chain(args.iter().copied());
        Cli::try_parse_from(full)
    }

    async fn run_cli(args: Vec<String>) -> i32 {
        run_cli_as_with_compactor(PACKAGE_NAME, args, None).await
    }

    #[test]
    fn help_includes_batch_programs_and_directory_lock_checks() {
        for (command, expected) in [
            ("exec", ".exe, .cmd or .bat"),
            ("file-locks", "files in a directory"),
        ] {
            let help = parse(&[command, "--help"]).unwrap_err();
            assert_eq!(help.kind(), ErrorKind::DisplayHelp);
            assert!(help.to_string().contains(expected), "{help}");
        }
    }

    #[test]
    fn doctor_performance_requires_a_known_host_and_excludes_shell_probes() {
        for json in [false, true] {
            let mut args = vec!["doctor", "--host", "antigravity", "--performance"];
            if json {
                args.push("--json");
            }
            let Some(CliCommand::Doctor(parsed)) = parse(&args).unwrap().command else {
                panic!("expected doctor");
            };
            assert!(parsed.performance);
            assert!(parsed.host.is_some());
            assert_eq!(parsed.json, json);
        }
        assert!(parse(&["doctor", "--host", "antigravity"]).is_err());
        assert!(parse(&["doctor", "--host", "codex", "--performance"]).is_err());
        assert!(parse(&["doctor", "--performance"]).is_err());
        assert!(parse(&["doctor", "--performance", "--host=generic"]).is_err());
        for arg in ["--which=git", "--which-shell=pwsh", "--cwd=."] {
            assert!(parse(&["doctor", "--host=antigravity", "--performance", arg]).is_err());
        }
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

        let native = parse(&[
            "exec",
            "--program",
            "node.exe",
            "--arg",
            "-e",
            "--arg",
            "--",
            "--arg",
            "",
        ])
        .unwrap();
        let Some(CliCommand::Exec(native)) = native.command else {
            panic!("missing exec subcommand");
        };
        assert_eq!(native.args, ["-e", "--", ""]);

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
            "--encoding",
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
                assert_eq!(a.encoding.as_deref(), Some("gb18030"));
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
        let c_schema_one = parse(&["schema", "job-wait"]).unwrap();
        match c_schema_one.command {
            Some(CliCommand::Schema(s)) => {
                assert_eq!(s.tool.as_deref(), Some("job-wait"));
                assert!(!s.pretty);
            }
            other => panic!("unexpected for schema job-wait: {other:?}"),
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

        // port-listeners & alias port_listeners
        for cmd in ["port-listeners", "port_listeners"] {
            let parsed = parse(&[cmd, "8080", "--check-excluded", "--json"]).unwrap();
            match parsed.command {
                Some(CliCommand::PortListeners(PortListenersArgs {
                    port,
                    check_excluded,
                    json,
                    ..
                })) => {
                    assert_eq!(port.as_deref(), Some("8080"));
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
                Some(CliCommand::FileLocks(FileLocksArgs {
                    path,
                    json,
                    max_depth,
                })) => {
                    assert_eq!(max_depth, 1);
                    assert_eq!(path, r"D:\temp\demo.lock");
                    assert!(json);
                }
                other => panic!("unexpected for {cmd}: {other:?}"),
            }
        }

        for cmd in ["port-listeners", "port_listeners"] {
            let parsed = parse(&[
                cmd,
                "--all",
                "--pid",
                "42",
                "--address",
                "::1",
                "--filter",
                "node",
            ])
            .unwrap();
            let Some(CliCommand::PortListeners(args)) = parsed.command else {
                panic!("expected listeners")
            };
            assert!(args.all && args.port.is_none());
            assert_eq!(args.pid, Some(42));
            assert_eq!(args.process.as_deref(), Some("node"));
            assert_eq!(args.address, Some(std::net::Ipv6Addr::LOCALHOST.into()));
            assert!(parse(&[cmd]).is_err());
            assert!(parse(&[cmd, "80", "--all"]).is_err());
            assert!(parse(&[cmd, "--all", "--check-excluded"]).is_err());
            assert!(parse(&[cmd, "--all", "--pid", "0"]).is_err());
            assert!(parse(&[cmd, "80", "--address", "invalid"]).is_err());
        }
        for cmd in ["file-locks", "file_locks"] {
            assert!(parse(&[cmd, r"D:\temp", "--max-depth", "0"]).is_ok());
            assert!(parse(&[cmd, r"D:\temp", "--depth", "8"]).is_ok());
            assert!(parse(&[cmd, r"D:\temp", "--max-depth", "9"]).is_err());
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
    async fn run_cli_routes_subcommands_and_rejects_invalid_inputs() {
        // schema subcommand exits 0 for valid tool / alias and 1 for unknown tool.
        assert_eq!(run_cli(vec!["schema".to_string()]).await, 0);
        assert_eq!(
            run_cli(vec![
                "schema".to_string(),
                "job-wait".to_string(),
                "--pretty".to_string(),
            ])
            .await,
            0
        );
        assert_eq!(
            run_cli(vec!["schema".to_string(), "does_not_exist".to_string()]).await,
            1
        );

        // exec with no args or conflicting modes exits 1 without blocking on stdin.
        assert_eq!(run_cli(vec!["exec".to_string()]).await, 1);
        assert_eq!(
            run_cli(vec![
                "exec".to_string(),
                "--stdin-json".to_string(),
                "--command".to_string(),
                "echo hi".to_string(),
            ])
            .await,
            1
        );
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
