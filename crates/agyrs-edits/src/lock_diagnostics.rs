//! Request-local Windows lock attribution. OS errors select the exact paths to inspect.
use crate::services::LockDiagnostics;

use agyrs_core::ToolOutput;
use agyrs_core::budget::{clamp_output_to_bytes, truncate_with_byte_notice};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const WINDOWS_FILE_LOCK_HINT: &str = " (Windows file lock suspected; inspect holding processes via `agyrs file-locks <path> --json` before retrying)";
const LOCK_DIAGNOSTICS_BUDGET: Duration = Duration::from_secs(3);

pub(crate) fn format_io_error(err: &io::Error) -> String {
    let base = err.to_string();
    if is_lock_conflict(err) && !base.contains(WINDOWS_FILE_LOCK_HINT) {
        format!("{base}{WINDOWS_FILE_LOCK_HINT}")
    } else {
        base
    }
}

pub(crate) fn is_lock_conflict(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

#[derive(Clone, Default)]
pub(crate) struct LockConflicts(Arc<Mutex<BTreeSet<PathBuf>>>);

impl LockConflicts {
    pub(crate) fn record(&self, path: &Path) {
        self.0.lock().insert(path.to_owned());
    }

    pub(crate) fn format(&self, path: &Path, err: &io::Error) -> String {
        if is_lock_conflict(err) {
            self.record(path);
        }
        format_io_error(err)
    }

    pub(crate) async fn annotate(
        &self,
        mut out: ToolOutput,
        diagnostics: Option<&dyn LockDiagnostics>,
        max_bytes: usize,
    ) -> ToolOutput {
        let Some(diagnostics) = diagnostics else {
            return out;
        };
        let paths = std::mem::take(&mut *self.0.lock());
        let mut details = String::new();
        let mut locks = Vec::new();
        let mut detail_bytes = 0;
        let mut truncated = false;
        let mut timed_out = false;
        let deadline = Instant::now() + LOCK_DIAGNOSTICS_BUDGET;
        for path in paths {
            // The Windows backend checks file type inside its bounded worker. A separate
            // synchronous metadata lookup here could itself block on an unavailable drive.
            let Ok(owners) = timeout_at(deadline, diagnostics.owners(&path)).await else {
                timed_out = true;
                details.insert_str(
                    0,
                    "\nFile lock lookup timed out. Owner information is incomplete.",
                );
                break;
            };
            for owner in owners {
                let mut entry = json!({"path": path.to_string_lossy(), "pid": owner.pid, "process_name": owner.process_name});
                if let Some(job_id) = &owner.job_id {
                    entry["job_id"] = Value::String(job_id.clone());
                }
                let size = entry.to_string().len() + 1;
                if detail_bytes + size + 40 > max_bytes {
                    truncated = true;
                    break;
                }
                detail_bytes += size;
                locks.push(entry);
                let job = owner
                    .job_id
                    .map_or(String::new(), |id| format!(", job_id: {id}"));
                let proc_label = if owner.process_name.is_empty() {
                    "unknown process"
                } else {
                    &owner.process_name
                };
                details.push_str(&format!(
                    "\nFile lock: {proc_label} (PID {}{job}) on {}",
                    owner.pid,
                    path.display()
                ));
            }
            if truncated {
                break;
            }
        }
        if !locks.is_empty() || timed_out {
            let notice = truncate_with_byte_notice(&details, max_bytes / 2);
            out = clamp_output_to_bytes(out, max_bytes.saturating_sub(notice.len()));
            out.text.push_str(&notice);
            let data = out.structured_content.get_or_insert_with(|| json!({}));
            if !data.is_object() {
                *data = json!({});
            }
            data["file_locks"] = Value::Array(locks);
            if truncated || timed_out {
                data["truncated"] = Value::Bool(true);
            }
            if timed_out {
                data["file_locks_timed_out"] = Value::Bool(true);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockOwner;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn lock_lookup_deadline_covers_all_conflicts_and_preserves_the_edit_error() {
        struct Blocked(AtomicUsize);
        impl LockDiagnostics for Blocked {
            fn owners<'a>(
                &'a self,
                _path: &'a Path,
            ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Box::pin(std::future::pending())
            }
        }
        let blocked = Blocked(AtomicUsize::new(0));
        let conflicts = LockConflicts::default();
        conflicts.record(Path::new("a.txt"));
        conflicts.record(Path::new("b.txt"));
        let output = conflicts
            .annotate(ToolOutput::err("edit failed"), Some(&blocked), 4096)
            .await;
        assert_eq!(blocked.0.load(Ordering::Relaxed), 1);
        assert!(output.is_error && output.text.contains("edit failed"));
        assert!(output.text.contains("timed out"));
        assert_eq!(
            output.structured_content.unwrap()["file_locks_timed_out"],
            true
        );
    }
}
