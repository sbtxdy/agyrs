//! On-demand lazy multi-language LSP proxy with Windows `.cmd` shim unwrapping,
//! UTF-16/UTF-8 coordinate conversion, pull/push diagnostics, and CAS rename planning.

mod client;
mod detect;
mod diag_parse;
mod edit_plan;
mod manager;
mod position;
mod transport;
mod types;

pub use detect::resolve_language_server;
pub use manager::{LspManager, is_lsp_disabled};
pub use types::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticSeverity, LspError, LspLanguage, LspLocation,
    LspRenamePlan, LspServerState, LspServerStatusSnapshot, LspStatusSnapshot, LspWorkspaceFileOp,
};
