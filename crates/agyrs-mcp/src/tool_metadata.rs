//! Low-level tool policy metadata shared by protocol and registration layers.
//!
//! This module deliberately has no dependency on `protocol` or the dispatch table. Keeping
//! policy facts here prevents the protocol adapter from importing `tools.rs`, whose handlers
//! depend on the protocol types, and therefore avoids an intra-crate module cycle.

const FILE_WRITE_TOOL_NAMES: &[&str] = &["apply_edits", "rename_symbol", "code_actions"];

// Tools whose workspace selection depends on the host's `roots/list` capability.
// Keep this beside the other policy metadata so protocol routing and host
// registration cannot silently drift apart when a tool is added or retired.
const WORKSPACE_ROOT_TOOL_NAMES: &[&str] = &[
    "apply_edits",
    "read_slices",
    "checkpoint",
    "changes",
    "rename_symbol",
    "inspect",
    "trace",
    "code_actions",
    "diagnostics",
    "semantic_refs",
    "lsp_status",
];

const SESSION_TOOL_NAMES: &[&str] = &[
    "apply_edits",
    "rename_symbol",
    "code_actions",
    "checkpoint",
    "changes",
    "verify_delta",
    "read_slices",
];

const IPC_FORWARDABLE_TOOL_NAMES: &[&str] = &[
    "batch_search",
    "apply_edits",
    "quick_outline",
    "analyze",
    "diff_impact",
    "dep_graph",
    "affected_tests",
    "symbol_refs",
    "pack_context",
    "read_slices",
    "checkpoint",
    "changes",
    "verify_delta",
    "rename_symbol",
    "inspect",
    "trace",
    "code_actions",
    "diagnostics",
    "semantic_refs",
    "lsp_status",
];

pub(crate) fn file_write_tools() -> &'static [&'static str] {
    FILE_WRITE_TOOL_NAMES
}

pub(crate) fn workspace_root_tools() -> &'static [&'static str] {
    WORKSPACE_ROOT_TOOL_NAMES
}

pub(crate) fn session_tools() -> &'static [&'static str] {
    SESSION_TOOL_NAMES
}

pub(crate) fn ipc_forwardable_tools() -> &'static [&'static str] {
    IPC_FORWARDABLE_TOOL_NAMES
}
