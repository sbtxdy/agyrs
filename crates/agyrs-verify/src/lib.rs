//! Bounded shell verification and noise-compacted build/test log extractor.
//!
//! Shared by standalone `agyrs verify` and `agyrs-edits` inline post-commit verification.

mod compactor;
pub mod delta;
mod line_budget;
mod log_rules;
mod passing;
mod root_cause;
pub mod runner;
mod source_context;
pub(crate) mod template_fold;

pub use compactor::{
    PreparedCommandOutput, PreparedKind, prepare_compact_command_output, render_prepared_to_bytes,
};
pub use runner::{
    ExecutedVerify, StandaloneVerifyConfig, VERIFY_MAX_CAPTURE_BYTES, execute_and_prepare_verify,
    prepare_executed_verify, prepare_executed_verify_in_dir, run_standalone_verify,
};
pub use source_context::extract_line_candidates as diagnostic_locations;
