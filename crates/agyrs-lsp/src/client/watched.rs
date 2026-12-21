use super::{LspClient, open_doc_key};
use agyrs_core::paths::{canonicalize_best_effort, path_to_file_uri, rel_posix_under};
use serde_json::json;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CREATED: u8 = 1;
const CHANGED: u8 = 2;
const DELETED: u8 = 3;

pub(super) struct WatchedFiles {
    since: SystemTime,
    recent: VecDeque<(String, bool)>,
}

impl WatchedFiles {
    pub(super) fn new(since: SystemTime) -> Self {
        Self {
            since,
            recent: VecDeque::new(),
        }
    }

    // External invalidations carry paths only. Prefer observed transitions over
    // creation time, which Windows can preserve across a delete and recreate.
    fn observe(
        &mut self,
        key: String,
        exists: bool,
        created: Option<SystemTime>,
        open: bool,
    ) -> u8 {
        let previous = self
            .recent
            .iter()
            .position(|(path, _)| *path == key)
            .and_then(|index| self.recent.remove(index));
        if self.recent.len() >= 256 {
            self.recent.pop_front();
        }
        self.recent.push_back((key, exists));
        if !exists {
            return DELETED;
        }
        match previous {
            Some((_, false)) => CREATED,
            None if !open && created.is_some_and(|time| time >= self.since) => CREATED,
            _ => CHANGED,
        }
    }
}

pub(super) fn old_case_uri(path: &Path, canon: &Path) -> Option<String> {
    let (old, new) = (path.file_name()?, canon.file_name()?);
    if old != new
        && old
            .to_string_lossy()
            .eq_ignore_ascii_case(&new.to_string_lossy())
    {
        return path_to_file_uri(path);
    }
    None
}

impl LspClient {
    pub(super) async fn send_file_changes(
        &self,
        paths: &[PathBuf],
        created: &HashSet<String>,
    ) -> Result<(), super::LspError> {
        if self.is_dead() || paths.is_empty() {
            return Ok(());
        }
        let seq_before = self.transport.diagnostic_sequence();
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        // IPC and transaction receipts can order either spelling first. Process the
        // old name before deduplicating the shared Windows document key.
        let mut entries: Vec<_> = paths
            .iter()
            .map(|path| {
                let canon = canonicalize_best_effort(path);
                let old = old_case_uri(path, &canon);
                (canon, old)
            })
            .collect();
        entries.sort_by_key(|(_, old)| old.is_none());
        for (canon, old) in entries {
            let uri = path_to_file_uri(&canon)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let metadata = match std::fs::metadata(&canon) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.close_document(&canon).await?;
                    self.watched
                        .lock()
                        .observe(open_doc_key(&canon), false, None, false);
                    events.push(json!({"uri": uri, "type": DELETED}));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if metadata.is_dir() {
                events.push(json!({"uri": uri, "type": CHANGED}));
                let open_under: Vec<PathBuf> = self
                    .open_docs
                    .lock()
                    .values()
                    .filter(|doc| rel_posix_under(&canon, &doc.path).is_some())
                    .map(|doc| doc.path.clone())
                    .collect();
                for doc_path in open_under {
                    if doc_path.is_file() {
                        self.sync_document_if_open(&doc_path).await?;
                        if let Some(uri) = path_to_file_uri(&doc_path) {
                            events.push(json!({"uri": uri, "type": CHANGED}));
                        }
                    } else if let Some(uri) = self.close_document(&doc_path).await? {
                        events.push(json!({"uri": uri, "type": DELETED}));
                    }
                }
                continue;
            }
            let key = open_doc_key(&canon);
            if let Some(old_uri) = &old {
                events.push(json!({"uri": old_uri, "type": DELETED}));
            }
            if !seen.insert(key.clone()) {
                continue;
            }
            let open = self.open_docs.lock().contains_key(&key);
            let explicit_create = old.is_some() || created.contains(&key);
            let observed = self
                .watched
                .lock()
                .observe(key, true, metadata.created().ok(), open);
            let kind = if explicit_create { CREATED } else { observed };
            self.sync_document_if_open(&canon).await?;
            events.push(json!({"uri": uri, "type": kind}));
        }
        if !events.is_empty() {
            self.transport
                .notify(
                    "workspace/didChangeWatchedFiles",
                    json!({ "changes": events }),
                )
                .await?;
            self.record_workspace_change(seq_before);
        }
        Ok(())
    }
}
