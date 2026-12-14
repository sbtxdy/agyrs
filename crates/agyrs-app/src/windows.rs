//! Fast-path CLI and protocol startup for the unified Windows executable.
use crate::edit_backend::{lazy_windows_edit_services, windows_output_compactor};
use crate::options::Options;
use crate::registry::{Engine, Profile, Registry};
use crate::session;
use crate::supervisor;
use agyrs_mcp::cli::{
    CliOutcome, is_cli_subcommand, mcp_help_text_for_tools, root_help_text_for_tools,
    run_apply_with_services, run_cli_subcommand, run_rename_symbol_with_services,
    run_verify_with_services, try_run_cli_subcommand_sync,
};
use agyrs_mcp::{build_cli_runtime, build_mcp_runtime, emit_cli_outcome_sync, run_code_entry};
use agyrs_shell::cli::run_cli_as_with_compactor;
use agyrs_win32::win32;
use std::io::Write;

static SUPERVISOR_SERVER_JOB: std::sync::OnceLock<Option<win32::ServerJob>> =
    std::sync::OnceLock::new();

fn usage(message: impl Into<String>) -> ! {
    emit_cli_outcome_sync(CliOutcome::usage_err(message))
}

pub fn run(args: Vec<String>) -> ! {
    let first = args.first().map(String::as_str);
    if first == Some(win32::CONSOLE_BREAK_HELPER_ARG) {
        std::process::exit(win32::run_console_break_helper(&args));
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
    agyrs_core::workspace::register_file_change_probe(win32::file_change_stamp);
    agyrs_mcp::ipc::register_host_process_identity(
        win32::host_process_identity,
        win32::is_antigravity_terminal_peer,
    );
    agyrs_mcp::ipc::register_owned_process_alive(
        supervisor::reload_cli::is_owned_process_record_alive,
    );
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

    let mut options = Options::parse(args).unwrap_or_else(|err| usage(err));
    let registry = Registry::select(
        options.profile,
        options.tools.as_deref(),
        options.eager.as_deref(),
        options.read_only,
    )
    .unwrap_or_else(|err| usage(err));
    let mut sub = options.command.as_deref().unwrap_or("mcp").to_owned();
    if matches!(sub.as_str(), "-h" | "--help")
        || (sub == "help"
            && (options.args.is_empty()
                || matches!(
                    options.args.as_slice(),
                    [arg] if matches!(arg.as_str(), "help" | "-h" | "--help")
                )))
    {
        emit_cli_outcome_sync(CliOutcome::ok(root_help_text_for_tools(
            &Registry::all_tool_names(),
        )));
    }
    if sub == "help" {
        if options.args.len() != 1 {
            usage("Usage: agyrs help COMMAND");
        }
        sub = options.args.remove(0);
        options.args.push("--help".into());
    }
    if matches!(sub.as_str(), "schema" | "mcp")
        && let Err(err) = agyrs_core::limits::adaptive_output_enabled()
    {
        usage(err);
    }
    if sub == "schema" {
        emit_cli_outcome_sync(
            registry.schema_with_skills(&options.args, crate::guides::skill_bundle),
        );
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
    crate::edit_backend::install_windows_platform_fs();
    if sub == "reload" {
        let runtime = build_cli_runtime();
        let outcome = runtime.block_on(supervisor::reload_cli::run_reload_cli(&options.args));
        emit_cli_outcome_sync(outcome);
    }
    if sub == "mcp" {
        if options
            .args
            .first()
            .is_some_and(|s| matches!(s.as_str(), "--help" | "-h"))
        {
            emit_cli_outcome_sync(CliOutcome::ok(mcp_help_text_for_tools(
                &Registry::all_tool_names(),
            )));
        }
        if !options.args.is_empty() {
            usage(format!(
                "Unexpected MCP arguments: {}",
                options.args.join(" ")
            ));
        }
        options
            .configure_workspace()
            .unwrap_or_else(|err| usage(err));
        if !options.hot_reload_worker {
            cleanup_stale_old_binaries();
        }
        let runtime = build_mcp_runtime();
        let result = if options.hot_reload && !options.hot_reload_worker {
            let _ = SUPERVISOR_SERVER_JOB
                .get_or_init(|| win32::ServerJob::attach_current_process().ok());
            let target_exe = std::env::current_exe().unwrap_or_else(|err| {
                emit_cli_outcome_sync(CliOutcome::tool_err(format!(
                    "Cannot resolve current executable path: {err}"
                )))
            });
            let worker_args = build_worker_args(&options);
            runtime.block_on(supervisor::run_supervisor(target_exe, worker_args))
        } else {
            runtime.block_on(session::serve(
                registry,
                options.workspace,
                options.read_only_dirs,
                options.ipc,
                options.hot_reload_worker,
            ))
        };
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
        usage("Directory permissions are supported by agyrs mcp and agyrs apply.");
    }
    if options.explicit_workspace {
        usage("--workspace is an MCP server option. Use the subcommand's --cwd for a CLI call.");
    }
    if let Some(e) = entry {
        if !is_help && registry.find(e.name).is_none() {
            emit_cli_outcome_sync(CliOutcome::tool_err(format!(
                "{} is disabled on this tool surface. [effects: none]",
                e.name
            )));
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
    if matches!(
        sub.as_str(),
        "audit" | "doctor" | "file-locks" | "file_locks" | "port-listeners" | "port_listeners"
    ) {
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

fn build_worker_args(options: &Options) -> Vec<String> {
    let mut args = vec!["mcp".to_string(), "--hot-reload-worker".to_string()];
    let profile = match options.profile {
        Profile::All => "all",
        Profile::Code => "code",
        Profile::CodeVerify => "code+verify",
        Profile::Shell => "shell",
    };
    args.extend(["--profile".to_string(), profile.to_string()]);
    if let Some(ref tools) = options.tools {
        args.extend(["--tools".to_string(), tools.clone()]);
    }
    if let Some(ref eager) = options.eager {
        args.extend(["--eager-tools".to_string(), eager.clone()]);
    }
    if options.read_only {
        args.push("--read-only".to_string());
    }
    if options.ipc {
        args.push("--ipc".to_string());
    }
    if options.explicit_workspace
        && let Some(ref ws) = options.workspace
    {
        args.extend(["--workspace".to_string(), ws.to_string_lossy().into_owned()]);
    }
    for dir in &options.read_only_dirs {
        args.extend([
            "--read-only-dir".to_string(),
            dir.to_string_lossy().into_owned(),
        ]);
    }
    for dir in &options.writable_dirs {
        args.extend([
            "--writable-dir".to_string(),
            dir.to_string_lossy().into_owned(),
        ]);
    }
    args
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

/// Best-effort cleanup of unlocked `agyrs.exe.old.*` hot-swap leftovers alongside `current_exe`.
fn cleanup_stale_old_binaries() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let is_agyrs_exe = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("agyrs.exe"));
    if !is_agyrs_exe {
        return;
    }
    if let Some(bin_dir) = exe.parent() {
        crate::supervisor::worker::cleanup_stale_old_binaries_in_dir(bin_dir);
    }
}

#[cfg(test)]
mod tests {
    use crate::supervisor::worker::cleanup_stale_old_binaries_in_dir;

    #[test]
    fn startup_cleanup_removes_only_unlocked_old_agyrs_binaries() {
        let dir = std::env::temp_dir().join(format!(
            "agyrs-old-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let old_code = dir.join("agyrs.exe.old.20261203111219063-8172");
        let keep_exe = dir.join("agyrs.exe");
        let keep_other = dir.join("notes.old.txt");
        std::fs::write(&old_code, b"old1").unwrap();
        std::fs::write(&keep_exe, b"live").unwrap();
        std::fs::write(&keep_other, b"keep").unwrap();

        cleanup_stale_old_binaries_in_dir(&dir);

        assert!(
            !old_code.exists(),
            "unlocked agyrs.exe.old.* must be removed"
        );
        assert!(keep_exe.exists(), "live agyrs.exe must remain untouched");
        assert!(keep_other.exists(), "unrelated files must remain untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
