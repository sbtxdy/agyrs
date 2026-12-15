//! Resident replay stores only the original edits, never pre-authorized writes or commands.
use crate::commit::fs_ops::anchor_workspace_boundary;
use crate::types::PreparedBatch;
use crate::{EditServices, journal};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(300);
const MAX_PREVIEWS: usize = 32;
const BYTE_LIMIT: usize = 16 * 1024 * 1024;
pub(crate) const CACHE_MISS: &str = "No matching resident preview for plan_id. Resend the original edits and options or repeat dry_run.";

struct Preview {
    id: String,
    base: PathBuf,
    checkpoint_root: PathBuf,
    session: String,
    saved: Instant,
    edits: Vec<u8>,
}

static PREVIEWS: Mutex<VecDeque<Arc<Preview>>> = Mutex::new(VecDeque::new());

pub(crate) fn remember(batch: &PreparedBatch, id: &str, edits: Value) -> bool {
    let Some(session) = &batch.session_id else {
        return false;
    };
    let Ok(edits) = serde_json::to_vec(&edits) else {
        return false;
    };
    if edits.len() > BYTE_LIMIT {
        return false;
    }
    let preview = Arc::new(Preview {
        id: id.to_owned(),
        base: batch.canon_base.clone(),
        checkpoint_root: batch.checkpoint_root.clone(),
        session: session.clone(),
        saved: Instant::now(),
        edits,
    });
    let mut entries = PREVIEWS.lock();
    entries.retain(|item| item.saved.elapsed() < TTL && item.id != id);
    let mut bytes = entries.iter().map(|item| item.edits.len()).sum::<usize>();
    while entries.len() >= MAX_PREVIEWS || bytes + preview.edits.len() > BYTE_LIMIT {
        if let Some(old) = entries.pop_front() {
            bytes -= old.edits.len();
        }
    }
    entries.push_back(preview);
    true
}

pub fn cached_base(id: &str) -> Option<PathBuf> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut entries = PREVIEWS.lock();
    entries.retain(|item| item.saved.elapsed() < TTL);
    entries
        .iter()
        .find(|item| item.id.eq_ignore_ascii_case(id))
        .map(|item| item.base.clone())
}

pub(crate) fn restore(
    args: &mut Value,
    cwd: &Path,
    services: EditServices<'_>,
) -> Result<(), String> {
    let Some(id) = args.get("plan_id").and_then(Value::as_str) else {
        return Ok(());
    };
    if args.get("edits").is_some() || id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    let preview = {
        let mut entries = PREVIEWS.lock();
        entries.retain(|item| item.saved.elapsed() < TTL);
        entries
            .iter()
            .find(|item| item.id.eq_ignore_ascii_case(id))
            .cloned()
    }
    .ok_or(CACHE_MISS)?;
    if anchor_workspace_boundary(cwd).1 != preview.base {
        return Err(CACHE_MISS.into());
    }
    let explicit = args.get("session_id").and_then(Value::as_str);
    let session = match services.sessions {
        Some(sessions) => sessions.resolve(&preview.checkpoint_root, explicit)?,
        None => journal::checked_session_id(&preview.checkpoint_root, explicit)?,
    };
    if session != preview.session {
        return Err(CACHE_MISS.into());
    }
    args["edits"] = serde_json::from_slice(&preview.edits).map_err(|_| CACHE_MISS)?;
    Ok(())
}
