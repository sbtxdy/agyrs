//! Strict inline MCP tool JSON schemas (re-exported from Tier 0 `shared::schemas`) and
//! `#[serde(deny_unknown_fields)]` argument parsers + cross-field validators for shell tools.

mod diagnostics;
mod parse;

#[cfg(test)]
use crate::shared::schemas::tool_definition_by_name;
pub use crate::shared::schemas::{tool_definitions, tool_definitions_for};
pub(crate) use parse::parse_batch_page_args;
pub use parse::{
    ParsedJobKill, parse_exec_args, parse_exec_batch_args, parse_job_kill_args,
    parse_job_list_args, parse_job_start_args, parse_job_wait_args, parse_log_read_args,
    parse_multi_wait,
};

#[cfg(test)]
#[path = "schemas_tests.rs"]
mod tests;
