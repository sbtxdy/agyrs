//! On-demand lazy multi-language LSP proxy with Windows `.cmd` shim unwrapping,
//! UTF-16/UTF-8 coordinate conversion, pull/push diagnostics, and CAS rename planning.

mod client;
mod client_ready;
mod configuration;
mod detect;
mod diag_parse;
mod edit_plan;
mod manager;
mod position;
mod timeouts;
mod transport;
mod types;

pub use client::MAX_SYNC_DOC_BYTES;
pub use client::code_actions::LspCodeAction;
pub use client::hierarchy::{CallHierarchy, CallTarget};
pub use client::inspection::{InspectionSite, LspInspection, TypeHint};
pub use detect::{find_project_root, resolve_language_server};
pub use manager::{LspFileDiagnostics, LspManager, is_lsp_disabled};
pub use types::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticRelated, LspDiagnosticSeverity, LspError,
    LspLanguage, LspLocation, LspRenamePlan, LspServerState, LspServerStatusSnapshot,
    LspStatusSnapshot, LspWorkspaceFileOp,
};
