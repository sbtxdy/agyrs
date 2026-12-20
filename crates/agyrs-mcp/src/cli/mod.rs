//! Thin zero-dependency CLI shell over `agyrs` core crates.
//!
//! Subcommands reuse the same async core entrypoints as MCP (`run_batch_search`,
//! `run_quick_outline_request`, `run_read_slices`, `EditServices::apply_request`,
//! `run_diff_impact_request`, `run_dep_graph_request`,
//! `run_affected_tests_request_with_budget`, `run_symbol_refs_request`,
//! `run_pack_context_request`, `EditServices::standalone_verify`,
//! `build_workspace_snapshot_with_options`, plus resident session IPC for `checkpoint`)
//! while adapting `cwd`, stdout/stderr separation, exit codes, and optional JSON stdin/file input
//! for terminal, script, and Skills+CLI usage.

mod affected_tests;
mod analyze;
mod apply;
mod checkpoint;
mod clap_args;
mod dep_graph;
mod diagnostics;
mod diff_impact;
mod help;
mod lsp;
mod options;
mod outline;
mod pack;
mod read;
#[cfg(test)]
mod readme_tests;
mod refs;
mod rename_symbol;
mod search;
mod semantic;
mod semantic_refs;
mod snapshot;
mod trace;
mod verify;

pub use help::{
    mcp_help_text_for_tools, root_help_text, root_help_text_for_tools, subcommand_help_text,
};
#[cfg(test)]
pub(crate) use options::CLI_MAX_BYTES_CEILING;
pub use options::{CliOutcome, split_flag};
#[cfg(test)]
pub(crate) use pack::DEFAULT_PACK_OUT_BYTES;

use crate::tools::TOOL_SPECS;

pub const EXTRA_CLI_SUBCOMMANDS: &[&str] = &[
    "snapshot",
    "verify",
    "schema",
    "help",
    "affected-tests",
    "diff-impact",
    "dep-graph",
    "refs",
    "repo-map",
    "reload",
    "pack",
    "diagnostics",
    "semantic-refs",
    "lsp",
];

pub fn is_cli_subcommand(arg: &str) -> bool {
    EXTRA_CLI_SUBCOMMANDS.contains(&arg) || TOOL_SPECS.iter().any(|spec| spec.cli_subcommand == arg)
}

fn unwrap_outcome(res: Result<CliOutcome, CliOutcome>) -> CliOutcome {
    match res {
        Ok(o) | Err(o) => o,
    }
}

pub async fn run_apply_with_services(
    args: &[String],
    stdin_override: Option<&str>,
    services: &crate::edit_services::EditServices,
) -> CliOutcome {
    unwrap_outcome(apply::run_apply_cli_with_services(args, stdin_override, services).await)
}

pub async fn run_verify_with_services(
    args: &[String],
    services: &crate::edit_services::EditServices,
) -> CliOutcome {
    unwrap_outcome(verify::run_verify_cli_with_services(args, services).await)
}

pub async fn run_changes_with_scope(
    args: &[String],
    stdin_override: Option<&str>,
    include_verification: bool,
) -> CliOutcome {
    unwrap_outcome(checkpoint::run_changes_cli(args, stdin_override, include_verification).await)
}

pub async fn run_rename_symbol_with_services(
    args: &[String],
    stdin_override: Option<&str>,
    services: &crate::edit_services::EditServices,
) -> CliOutcome {
    unwrap_outcome(
        rename_symbol::run_rename_symbol_cli_with_services(args, stdin_override, services).await,
    )
}

pub fn try_run_cli_subcommand_sync(subcmd: &str, args: &[String]) -> Option<CliOutcome> {
    match subcmd {
        "help" => {
            if let Some(target) = args.first() {
                if matches!(target.as_str(), "help" | "-h" | "--help") {
                    Some(CliOutcome::ok(root_help_text()))
                } else {
                    match subcommand_help_text(target) {
                        Some(text) => Some(CliOutcome::ok(text)),
                        None => Some(CliOutcome::usage_err(format!(
                            "Error: unknown subcommand '{target}'.\n\n{}",
                            root_help_text()
                        ))),
                    }
                }
            } else {
                Some(CliOutcome::ok(root_help_text()))
            }
        }
        _ if matches!(args, [arg] if matches!(arg.as_str(), "-h" | "--help")) => {
            subcommand_help_text(subcmd).map(CliOutcome::ok)
        }
        _ => None,
    }
}

pub async fn run_cli_subcommand(
    subcmd: &str,
    args: &[String],
    stdin_override: Option<&str>,
) -> CliOutcome {
    match subcmd {
        "help" => {
            if let Some(target) = args.first() {
                if matches!(target.as_str(), "help" | "-h" | "--help") {
                    CliOutcome::ok(root_help_text())
                } else {
                    match subcommand_help_text(target) {
                        Some(text) => CliOutcome::ok(text),
                        None => CliOutcome::usage_err(format!(
                            "Error: unknown subcommand '{target}'.\n\n{}",
                            root_help_text()
                        )),
                    }
                }
            } else {
                CliOutcome::ok(root_help_text())
            }
        }
        "snapshot" => unwrap_outcome(snapshot::run_snapshot_cli(args).await),
        "analyze" => unwrap_outcome(analyze::run_analyze_cli(args, stdin_override).await),
        "affected-tests" => {
            unwrap_outcome(affected_tests::run_affected_tests_cli(args, stdin_override).await)
        }
        "checkpoint" => unwrap_outcome(checkpoint::run_checkpoint_cli(args, stdin_override).await),
        "changes" => run_changes_with_scope(args, stdin_override, true).await,
        "read" => unwrap_outcome(read::run_read_cli(args, stdin_override).await),
        "outline" => unwrap_outcome(outline::run_outline_cli(args, stdin_override).await),
        "search" => unwrap_outcome(search::run_search_cli(args, stdin_override).await),
        "apply" => unwrap_outcome(apply::run_apply_cli(args, stdin_override).await),
        "trace" => unwrap_outcome(trace::run_trace_cli(args, stdin_override).await),
        "inspect" | "code-actions" => {
            unwrap_outcome(semantic::run(subcmd == "inspect", args, stdin_override).await)
        }
        "rename-symbol" => {
            unwrap_outcome(rename_symbol::run_rename_symbol_cli(args, stdin_override).await)
        }
        "diagnostics" => {
            unwrap_outcome(diagnostics::run_diagnostics_cli(args, stdin_override).await)
        }
        "semantic-refs" => {
            unwrap_outcome(semantic_refs::run_semantic_refs_cli(args, stdin_override).await)
        }
        "lsp" => unwrap_outcome(lsp::run_lsp_cli(args).await),
        "verify" => unwrap_outcome(verify::run_verify_cli(args).await),
        "verify-delta" => unwrap_outcome(verify::run_delta_cli(args).await),
        "diff-impact" => {
            unwrap_outcome(diff_impact::run_diff_impact_cli(args, stdin_override).await)
        }
        "dep-graph" => unwrap_outcome(dep_graph::run_dep_graph_cli(args, stdin_override).await),
        "refs" => unwrap_outcome(refs::run_refs_cli(args, stdin_override).await),
        "repo-map" => CliOutcome::usage_err(
            "Error: subcommand 'repo-map' is retired; use 'analyze task_context' with 'dep-graph' and 'quick_outline'.",
        ),
        "reload" => CliOutcome::usage_err(
            "Error: subcommand 'reload' is retired; replace the binary in its directory and start a new MCP session.",
        ),
        "pack" => unwrap_outcome(pack::run_pack_cli(args, stdin_override).await),
        other => CliOutcome::usage_err(format!(
            "Error: unknown subcommand '{other}'. Run `agyrs --help` for usage."
        )),
    }
}
