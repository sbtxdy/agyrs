//! Unified CLI help and routing for the full tool catalog, independent of the active profile.
use crate::options::Options;
use crate::registry::Registry;
use agyrs_mcp::cli::{CliOutcome, mcp_help_text_for_tools, root_help_text_for_tools};
use agyrs_mcp::emit_cli_outcome_sync;

/// Handle root help and normalize `help COMMAND` before dispatch to the owning engine.
pub fn resolve_command(options: &mut Options) -> String {
    let sub = options.command.as_deref().unwrap_or("mcp");
    if matches!(sub, "-h" | "--help")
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
    if sub != "help" {
        return sub.to_owned();
    }
    let [target] = options.args.as_mut_slice() else {
        emit_cli_outcome_sync(CliOutcome::usage_err("Usage: agyrs help COMMAND"));
    };
    std::mem::replace(target, "--help".into())
}

pub fn show_mcp_help_if_requested(args: &[String]) {
    if args
        .first()
        .is_some_and(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        emit_cli_outcome_sync(CliOutcome::ok(mcp_help_text_for_tools(
            &Registry::all_tool_names(),
        )));
    }
}
