//! Phase 2 CAS verification, atomic backup-swap disk transactions, and filesystem guards.

pub(crate) mod cas;
pub(crate) mod file_lock;
pub(crate) mod formatter;
pub(crate) mod fs_ops;
pub(crate) mod identity;
pub(crate) mod rollback;
pub(crate) mod transaction;

use crate::types::EditEffects;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub(crate) struct RollbackFailure {
    pub(crate) path: String,
    pub(crate) reason: String,
}

impl fmt::Display for RollbackFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

impl std::error::Error for RollbackFailure {}

#[derive(Debug)]
pub(crate) struct CommitWriteError {
    pub(crate) primary_message: String,
    pub(crate) conflicting_path: Option<PathBuf>,
    pub(crate) rollback_failures: Vec<RollbackFailure>,
    pub(crate) cleanup_warnings: Vec<String>,
}

impl fmt::Display for CommitWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.rollback_failures.is_empty() {
            write!(f, "{}", self.primary_message)?;
        } else {
            let details = self
                .rollback_failures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            write!(
                f,
                "Write failed (incomplete rollback; {} rollback failure(s); workspace may be partially modified) {}: {} | Rollback failures: {details}",
                self.rollback_failures.len(),
                EditEffects::Unknown.text_tag(),
                self.primary_message
            )?;
        }
        if !self.cleanup_warnings.is_empty() {
            write!(
                f,
                " | Cleanup warnings: {}",
                self.cleanup_warnings.join("; ")
            )?;
        }
        Ok(())
    }
}
