//! Fast-path CLI and protocol startup for the unified Windows executable.
use crate::edit_backend::{lazy_windows_edit_services, windows_output_compactor};
use crate::options::{Options, command_args, is_help_invocation};
use crate::registry::{Engine, Profile, Registry};
use crate::session;
use agyrs_mcp::cli::{
    CliOutcome, is_cli_subcommand, run_apply_with_services, run_cli_subcommand,
    run_rename_symbol_with_services, run_verify_with_services, try_run_cli_subcommand_sync,
};
use agyrs_mcp::{build_cli_runtime, build_mcp_runtime, emit_cli_outcome_sync, run_code_entry};
use agyrs_shell::cli::{format_cli_error, run_cli_as_with_compactor};
use agyrs_win32::win32;
use std::io::Write;

fn usage(message: impl Into<String>) -> ! {
    emit_cli_outcome_sync(CliOutcome::usage_err(message))
}

fn is_shell_diagnostic(sub: &str) -> bool {
    matches!(
        sub,
        "audit" | "doctor" | "file-locks" | "file_locks" | "port-listeners" | "port_listeners"
    )
}

/// Dispatch errors can precede shell argument parsing. Keep the same JSON and exit
/// conventions as the owning subcommand, without examining a child command's argv.
fn dispatch_error(args: &[String], error: CliOutcome) -> ! {
    let command = command_args(args);
    if command
        .first()
        .is_some_and(|sub| matches!(sub.as_str(), "exec" | "run") || is_shell_diagnostic(sub))
    {
        let (stdout, stderr, exit_code) = format_cli_error(command, &error.stderr);
        emit_cli_outcome_sync(CliOutcome {
            stdout,
            stderr,
            exit_code,
        });
    }
    emit_cli_outcome_sync(error)
}

pub fn run(args: Vec<String>) -> ! {
    let first = args.first().map(String::as_str);
    if first == Some(win32::CONSOLE_BREAK_HELPER_ARG) {
        std::process::exit(win32::run_console_break_helper(&args));
    }
    if first == Some(agyrs_mcp::ipc::broker::WORKER_ARG) {
        let result = build_mcp_runtime().block_on(agyrs_mcp::ipc::broker::serve(&args));
        std::process::exit(i32::from(result.is_err()));
    }
    if matches!(first, Some("--version" | "-V" | "-v" | "--build-info")) {
        if args.len() != 1 {
            usage("Version and build information require a standalone invocation.");
        }
        if first == Some("-v") {
            run_code_entry(vec!["--version".into()]);
        }
        run_code_entry(args);
    }
    let help_requested = is_help_invocation(&args);
    if !help_requested
        && let Ok(profile) = std::env::var("AGYRS_HOST_PROFILE")
        && let Err(err) = crate::options::reject_retired_host("AGYRS_HOST_PROFILE", &profile)
    {
        dispatch_error(&args, CliOutcome::usage_err(err));
    }
    if matches!(
        first,
        Some(
            "session-start"
                | "hook-codex"
                | "hook-pre-tool"
                | "hook-post-tool"
                | "hook-pre-invocation"
        )
    ) {
        run_code_entry(args);
    }

    let invalid = |err: String| -> ! { dispatch_error(&args, CliOutcome::usage_err(err)) };
    let mut options = Options::parse(&args).unwrap_or_else(|err| invalid(err));
    let registry = Registry::select(
        options.profile,
        options.tools.as_deref(),
        options.eager.as_deref(),
        options.read_only,
    )
    .unwrap_or_else(|err| invalid(err));
    let mut sub = crate::help::resolve_command(&mut options);
    if !help_requested
        && matches!(sub.as_str(), "schema" | "mcp")
        && let Err(err) = agyrs_core::limits::validate_output_settings()
    {
        usage(err);
    }
    if sub == "schema" {
        emit_cli_outcome_sync(registry.schema_with_skills(
            &options.args,
            options.schema_host,
            crate::guides::skill_bundle,
        ));
    }
    if matches!(
        sub.as_str(),
        "--version"
            | "-v"
            | "-V"
            | "--build-info"
            | "session-start"
            | "hook-codex"
            | "hook-pre-tool"
            | "hook-post-tool"
            | "hook-pre-invocation"
    ) {
        let mut args = vec![if sub == "-v" { "--version".into() } else { sub }];
        args.extend(options.args);
        run_code_entry(args);
    }

    win32::suppress_wer_dialogs();
    if sub == "mcp" {
        crate::help::show_mcp_help_if_requested(&options.args);
        if !options.args.is_empty() {
            usage(format!(
                "Unexpected MCP arguments: {}",
                options.args.join(" ")
            ));
        }
        options
            .configure_workspace()
            .unwrap_or_else(|err| usage(err));
        // The MCP process owns the host job so its descendants are released on exit.
        // Code-only servers may never construct a shell execution service.
        agyrs_shell::session::ensure_server_job_attached();
        let runtime = build_mcp_runtime();
        let result = runtime.block_on(session::serve(
            registry,
            options.workspace,
            options.read_only_dirs,
            options.ipc,
        ));
        if let Err(err) = result {
            emit_cli_outcome_sync(CliOutcome::tool_err(format!("MCP transport: {err}")));
        }
        emit_cli_outcome_sync(CliOutcome::ok(""));
    }
    let entry = Registry::cli_entry(&sub);
    // Only the standalone help form may bypass tool-surface selection.
    let is_help =
        matches!(options.args.as_slice(), [arg] if matches!(arg.as_str(), "-h" | "--help"));
    let canonical_sub = entry.and_then(|e| e.cli).unwrap_or(sub.as_str());
    if (!options.read_only_dirs.is_empty() || !options.writable_dirs.is_empty())
        && canonical_sub != "apply"
    {
        invalid("Directory permissions are supported by agyrs mcp and agyrs apply.".into());
    }
    if options.explicit_workspace {
        invalid(
            "--workspace is an MCP server option. Use the subcommand's --cwd for a CLI call."
                .into(),
        );
    }
    if let Some(e) = entry {
        if !is_help && registry.find(e.name).is_none() {
            dispatch_error(
                &args,
                CliOutcome::tool_err(format!(
                    "{} is disabled on this tool surface. [effects: none]",
                    e.name
                )),
            );
        }
        if matches!(e.engine, Engine::Shell) {
            shell_cli(sub, options.args);
        }
        if let Some(canonical) = e.cli {
            sub = canonical.to_owned();
        }
    }
    if !is_help && (!options.read_only_dirs.is_empty() || !options.writable_dirs.is_empty()) {
        let mut flags = Vec::new();
        for (flag, dirs) in [
            ("--read-only-dir", &options.read_only_dirs),
            ("--writable-dir", &options.writable_dirs),
        ] {
            for dir in dirs {
                flags.extend([flag.to_owned(), dir.to_string_lossy().into_owned()]);
            }
        }
        options.args.splice(0..0, flags);
    }
    if is_shell_diagnostic(&sub) {
        shell_cli(sub, options.args);
    }
    if sub == "verify" && !is_help && !registry.can_execute() {
        emit_cli_outcome_sync(CliOutcome::tool_err(
            "Command execution is disabled on this tool surface. [effects: none]",
        ));
    }
    match sub.as_str() {
        "diff_impact" => sub = "diff-impact".to_owned(),
        "dep_graph" => sub = "dep-graph".to_owned(),
        "affected_tests" => sub = "affected-tests".to_owned(),
        "symbol_refs" => sub = "refs".to_owned(),
        "repo_map" => sub = "repo-map".to_owned(),
        "pack_context" => sub = "pack".to_owned(),
        "rename_symbol" => sub = "rename-symbol".to_owned(),
        "code_actions" => sub = "code-actions".to_owned(),
        "semantic_refs" => sub = "semantic-refs".to_owned(),
        "lsp_status" => sub = "lsp".to_owned(),
        _ => {}
    }
    if !is_cli_subcommand(&sub) {
        usage(format!("Unknown subcommand '{sub}'. Run agyrs --help."));
    }
    if options.profile == Profile::Shell && !is_help {
        usage(format!("'{sub}' belongs to the code engine."));
    }
    if let Some(outcome) = try_run_cli_subcommand_sync(&sub, &options.args) {
        emit_cli_outcome_sync(outcome);
    }
    let runtime = build_cli_runtime();
    let result = if sub == "changes" {
        runtime.block_on(agyrs_mcp::cli::run_changes_with_scope(
            &options.args,
            None,
            registry.find("verify_delta").is_some(),
        ))
    } else if sub == "apply" || sub == "verify" || sub == "rename-symbol" {
        runtime.block_on(async {
            // Delay constructing `ExecutionService` until local verify or lock inspection runs,
            // so IPC hits, dry-runs, non-verify edits, and usage errors pay zero shell startup.
            let (services, lazy_exec) = lazy_windows_edit_services(registry.can_execute(), false);
            let result = match sub.as_str() {
                "apply" => run_apply_with_services(&options.args, None, &services).await,
                "rename-symbol" => {
                    run_rename_symbol_with_services(&options.args, None, &services).await
                }
                _ => run_verify_with_services(&options.args, &services).await,
            };
            lazy_exec.close_if_initialized().await;
            agyrs_lsp::LspManager::global().shutdown_all().await;
            result
        })
    } else {
        runtime.block_on(async {
            let outcome = run_cli_subcommand(&sub, &options.args, None).await;
            agyrs_lsp::LspManager::global().shutdown_all().await;
            outcome
        })
    };
    emit_cli_outcome_sync(result)
}

fn shell_cli(sub: String, mut args: Vec<String>) -> ! {
    args.insert(0, sub);
    let runtime = build_cli_runtime();
    let exit_code = runtime.block_on(run_cli_as_with_compactor(
        "agyrs",
        args,
        Some(windows_output_compactor()),
    ));
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(exit_code);
}
