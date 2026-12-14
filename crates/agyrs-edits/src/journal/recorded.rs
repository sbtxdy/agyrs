//! `Recorded` transaction guard and inline rollback verification.

use super::{CheckpointScope, registry, resolve_scope};
use crate::types::PlannedWrite;
use std::path::{Path, PathBuf};

#[cfg(test)]
use super::Session;
#[cfg(test)]
use super::registry::with_session_in;

pub(crate) struct Recorded {
    scope: Option<CheckpointScope>,
    id: Option<u64>,
    pub suffix: String,
    pending: Option<super::PendingVerifications>,
}

impl Drop for Recorded {
    fn drop(&mut self) {
        if let (Some(pending), Some(id)) = (&self.pending, self.id) {
            pending.lock().remove(&id);
        }
    }
}

impl Recorded {
    pub fn empty() -> Self {
        Self {
            scope: None,
            id: None,
            suffix: String::new(),
            pending: None,
        }
    }

    pub fn capture_for_scope(
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        root: &Path,
        session_id: Option<&str>,
        enabled: bool,
        pending: bool,
    ) -> Self {
        if !enabled || plans.iter().all(|p| p.is_no_op) {
            return Self::empty();
        }
        let scope = resolve_scope(root, session_id);
        match registry::with_session_for_scope(root, session_id, |s| {
            let id = s
                .record(root, plans, created_dirs, &[])
                .map_err(|e| e.to_string())?;
            let prev = s.resolve(root, "last")?;
            let active = pending.then(|| {
                s.pending.lock().insert(id);
                std::sync::Arc::clone(&s.pending)
            });
            Ok((id, prev, active))
        }) {
            Ok((id, prev, pending)) => Self {
                scope: Some(scope),
                id: Some(id),
                pending,
                suffix: format!(" [tx: t{id:03}] [prev: t{prev:03}]"),
            },
            Err(err) => Self {
                scope: None,
                id: None,
                pending: None,
                suffix: format!(" [checkpoint unavailable: {err}]"),
            },
        }
    }

    #[cfg(test)]
    pub(super) fn capture_in(
        store: &parking_lot::Mutex<Option<Session>>,
        plans: &[PlannedWrite],
        created_dirs: &[PathBuf],
        root: &Path,
        enabled: bool,
        pending: bool,
    ) -> Self {
        if !enabled || plans.iter().all(|p| p.is_no_op) {
            return Self::empty();
        }
        match with_session_in(store, Some(root), |s| {
            let id = s
                .record(root, plans, created_dirs, &[])
                .map_err(|e| e.to_string())?;
            let pending_set = pending.then(|| {
                s.pending.lock().insert(id);
                std::sync::Arc::clone(&s.pending)
            });
            let prev = s.resolve(root, "last")?;
            Ok((id, prev, pending_set))
        }) {
            Ok((id, prev, pending_set)) => Self {
                scope: None,
                id: Some(id),
                pending: pending_set,
                suffix: format!(" [tx: t{id:03}] [prev: t{prev:03}]"),
            },
            Err(err) => Self {
                scope: None,
                id: None,
                pending: None,
                suffix: format!(" [checkpoint unavailable: {err}]"),
            },
        }
    }

    pub(crate) fn discard_for(scope: Option<&CheckpointScope>, id: Option<u64>) {
        if let (Some(scope), Some(id)) = (scope, id) {
            let _ = registry::with_existing_scope(scope, |s| {
                s.remove_record(id);
                Ok(())
            });
        }
    }

    pub(crate) fn id(&self) -> Option<u64> {
        self.id
    }

    pub(crate) fn scope(&self) -> Option<&CheckpointScope> {
        self.scope.as_ref()
    }
}

pub(crate) fn verify_inline_rollback(
    plans: &[PlannedWrite],
    created_dirs: &[PathBuf],
) -> Result<(), String> {
    // Build an ephemeral Capture directly from this commit's PlannedWrites to verify committed
    // images, bypassing global journal quota eviction.
    let recorded = super::capture::Capture::from_plans(0, PathBuf::new(), plans, created_dirs, &[])
        .map_err(|e| e.to_string())?;
    super::restore::verify_committed_images(&recorded.record.changes)
}
