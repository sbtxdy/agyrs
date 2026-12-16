//! Tier 2 audit logging facade: credential redaction, rotated JSONL storage and multi-generation queries.

mod query;
mod redaction;
mod storage;

pub(crate) const MCP_CANCELLED: &str = "mcp_cancelled";
pub(crate) const FOREGROUND_WAIT_ELAPSED: &str = "foreground_wait_elapsed";
pub(crate) const STOP_FAILED: &str = "stop_failed";

pub use query::{AuditFilter, is_failure_record, parse_iso_bound, query_audit};
pub use redaction::{redact_command, redact_text};
pub use storage::{
    AUDIT_RECORD_MAX_BYTES, AuditDirCheck, AuditRecord, audit_dir, audit_dir_from, audit_file_path,
    check_audit_directory_writable, flush_audit, prev_file_path_for, spawn_audit_append,
};
