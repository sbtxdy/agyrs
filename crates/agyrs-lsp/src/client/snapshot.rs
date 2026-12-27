//! Document identity and source checks shared by semantic requests.

use super::{LspClient, LspError, MAX_SYNC_DOC_BYTES, OpenDocState, client_ready, open_doc_key};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, read_stamped_text_auto_gb};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

#[derive(Debug, Clone)]
pub(super) struct SyncedDoc {
    pub(super) path: PathBuf,
    pub(super) key: String,
    // A URI can reopen at the same version. Observe this instance without pinning the LRU slot.
    instance: Weak<()>,
    pub(super) rev: String,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    pub(super) uri: String,
    pub(super) version: i64,
    pub(super) raw_content: Arc<str>,
    pub(super) before_seq: u64,
}

impl SyncedDoc {
    pub(super) fn matches(&self, doc: &OpenDocState) -> bool {
        !doc.sync_pending
            && doc.version == self.version
            && doc.rev == self.rev
            && self.instance.ptr_eq(&Arc::downgrade(&doc.open_instance))
    }

    fn disk_matches(&self) -> bool {
        // A replaced directory may redirect this previously canonical path.
        if canonicalize_best_effort(&self.path) != self.path {
            return false;
        }
        // Use the same stable-stamp fast path as synchronization. For recent writes
        // timestamps can collide, so compare the actual decoded text.
        (self.stamp != FileChangeStamp::default()
            && FileChangeStamp::probe_regular_file(&self.path)
                == Some((self.fingerprint, self.stamp)))
            || read_stamped_text_auto_gb(&self.path, MAX_SYNC_DOC_BYTES)
                .is_some_and(|(text, _, _)| text == self.raw_content.as_ref())
    }
}

pub(super) fn source_changed(method: &str) -> LspError {
    LspError::Protocol {
        method: method.into(),
        message: "source changed during request; retry".into(),
    }
}

impl LspClient {
    // Capture the identity under doc_sync_lock. Never hold that lock across a query.
    pub(super) async fn sync_for_query(
        &self,
        path: &Path,
        fresh: bool,
    ) -> Result<SyncedDoc, LspError> {
        let (uri, version, raw_content, before_seq) = self.sync_document(path, true, fresh).await?;
        let key = open_doc_key(path);
        let docs = self.open_docs.lock();
        let doc = docs
            .get(&key)
            .filter(|doc| !doc.sync_pending && doc.version == version && doc.uri == uri)
            .ok_or_else(|| source_changed("sync_document"))?;
        Ok(SyncedDoc {
            path: doc.path.clone(),
            key,
            instance: Arc::downgrade(&doc.open_instance),
            rev: doc.rev.clone(),
            fingerprint: doc.fingerprint,
            stamp: doc.stamp,
            uri,
            version,
            raw_content,
            before_seq,
        })
    }

    pub(super) fn check_current(&self, doc: &SyncedDoc, method: &str) -> Result<(), LspError> {
        self.open_docs
            .lock()
            .get(&doc.key)
            .filter(|open| doc.matches(open))
            .map(|_| ())
            .ok_or_else(|| source_changed(method))
    }

    pub(super) async fn check_source(&self, doc: &SyncedDoc, method: &str) -> Result<(), LspError> {
        self.check_current(doc, method)?;
        let snapshot = doc.clone();
        let unchanged = tokio::task::spawn_blocking(move || snapshot.disk_matches())
            .await
            .map_err(|error| LspError::Protocol {
                method: method.into(),
                message: format!("source verification failed: {error}"),
            })?;
        if !unchanged {
            return Err(source_changed(method));
        }
        self.check_current(doc, method)
    }

    pub(super) async fn request_for_document(
        &self,
        doc: &SyncedDoc,
        method: &str,
        params: Value,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
    ) -> Result<Value, LspError> {
        client_ready::request_while_current(
            &self.transport,
            method,
            params,
            deadline,
            total_timeout,
            || self.check_current(doc, method),
        )
        .await
    }
}
