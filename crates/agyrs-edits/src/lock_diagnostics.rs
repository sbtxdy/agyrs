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

const WINDOWS_FILE_LOCK_HINT: &str = " (Windows file lock suspected; inspect holding processes via `agyrs file-locks <path> --json` before retrying)";

pub(crate) fn format_io_error(err: &io::Error) -> String {
    let base = err.to_string();
    if is_lock_conflict(err) && !base.contains(WINDOWS_FILE_LOCK_HINT) {
        format!("{base}{WINDOWS_FILE_LOCK_HINT}")
    } else {
        base
    }
}

pub(crate) fn is_lock_conflict(err: &io::Error) -> bool {
    cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33))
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
        for path in paths {
            if !path.is_file() {
                continue;
            }
            let owners = diagnostics.owners(&path).await;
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
        if !locks.is_empty() {
            let notice = truncate_with_byte_notice(&details, max_bytes / 2);
            out = clamp_output_to_bytes(out, max_bytes.saturating_sub(notice.len()));
            out.text.push_str(&notice);
            match out
                .structured_content
                .as_mut()
                .and_then(Value::as_object_mut)
            {
                Some(existing) => {
                    existing.insert("file_locks".to_string(), Value::Array(locks));
                    if truncated {
                        existing.insert("truncated".to_string(), Value::Bool(true));
                    }
                }
                None => {
                    let mut data = json!({"file_locks": locks});
                    if truncated {
                        data["truncated"] = Value::Bool(true);
                    }
                    out.structured_content = Some(data);
                }
            }
        }
        out
    }
}
