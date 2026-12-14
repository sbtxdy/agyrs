pub(crate) mod code_actions;
mod diagnostics;
pub(crate) mod hierarchy;
pub(crate) mod inspection;

use crate::client_ready::{
    self, ProgressSettle, StartCancelToken, build_initialize_params, indexing_timeout,
};
use crate::diag_parse::{parse_reference_locations, to_lsp_col};
use crate::edit_plan::{DocumentRevision, WorkspaceEdit, workspace_edit_to_plan};
use crate::position::PositionEncoding;
use crate::transport::LspTransport;
use crate::types::{LspDetectedServer, LspError, LspLocation, LspRenamePlan};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{
    canonicalize_best_effort, normalize_lexical, path_to_file_uri, strip_windows_verbatim,
    to_posix_path,
};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::FileFingerprint;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

const MAX_SYNC_DOC_BYTES: u64 = 16 * 1024 * 1024;
const RECENT_WORKSPACE_CHANGE_WINDOW: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Copy)]
struct WorkspaceChangeMark {
    at: Instant,
    diag_seq: u64,
}

pub(crate) fn open_doc_key(path: &Path) -> String {
    let stripped = strip_windows_verbatim(path.to_path_buf());
    let normalized = normalize_lexical(&stripped);
    let posix = to_posix_path(&normalized.to_string_lossy());
    if cfg!(windows) {
        posix.to_ascii_lowercase()
    } else {
        posix
    }
}

#[derive(Debug, Clone)]
struct OpenDocState {
    path: PathBuf,
    uri: String,
    version: i64,
    len: u64,
    mtime_ns: i128,
    rev: String,
    sync_pending: bool,
    diagnostics_floor: u64,
    diagnostic_baseline: Option<(String, Arc<[u64]>)>,
}

#[derive(Debug, Clone)]
struct SyncedDoc {
    path: PathBuf,
    uri: String,
    version: i64,
    raw_content: String,
    before_seq: u64,
    target_changed: bool,
}

// The reader tasks own the transport too. Dropping initialization or shutdown
// alone cannot close the pipes or release the child process.
struct TransportGuard(Option<Arc<LspTransport>>);

impl Drop for TransportGuard {
    fn drop(&mut self) {
        if let Some(transport) = self.0.take()
            && !transport.is_reaped()
        {
            transport.force_kill_now();
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ServerCapabilitiesSummary {
    supports_inlay_hints: bool,
    supports_call_hierarchy: bool,
    supports_pull_diagnostics: bool,
    supports_prepare_rename: bool,
    position_encoding: PositionEncoding,
}

pub struct LspClient {
    idle_timer: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    detected: LspDetectedServer,
    transport: Arc<LspTransport>,
    caps: ServerCapabilitiesSummary,
    open_docs: Mutex<HashMap<String, OpenDocState>>,
    doc_sync_lock: AsyncMutex<()>,
    started_at: Instant,
    initial_ready_settled: AtomicBool,
    last_workspace_change: Mutex<Option<WorkspaceChangeMark>>,
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // Cancellation can also discard a batch of evicted clients before their first poll.
        if !self.transport.is_reaped() {
            self.transport.force_kill_now();
        }
    }
}

impl LspClient {
    pub async fn start(
        detected: LspDetectedServer,
        timeout: Duration,
        cancel: StartCancelToken,
    ) -> Result<Arc<Self>, LspError> {
        if cancel.is_cancelled() {
            return Err(LspError::Disabled);
        }
        let transport = LspTransport::spawn(&detected)?;
        let mut initializing = TransportGuard(Some(Arc::clone(&transport)));
        if cancel.is_cancelled() {
            return Err(LspError::Disabled);
        }
        let root_uri =
            path_to_file_uri(&detected.project_root).ok_or_else(|| LspError::Protocol {
                method: "initialize".into(),
                message: format!(
                    "Cannot convert project root to file URI: {}",
                    detected.project_root.display()
                ),
            })?;
        let init_params = build_initialize_params(&detected, &root_uri);

        let init_result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LspError::Disabled),
            res = transport.request("initialize", init_params, timeout) => res?,
        };

        let server_caps = init_result.get("capabilities").unwrap_or(&Value::Null);
        let position_encoding = PositionEncoding::from_server_cap(
            server_caps.get("positionEncoding").and_then(|v| v.as_str()),
        );

        let supports_call_hierarchy = server_caps
            .get("callHierarchyProvider")
            .is_some_and(|provider| provider == true || provider.is_object());
        let supports_pull_diagnostics = server_caps
            .get("diagnosticProvider")
            .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
        let supports_prepare_rename = server_caps
            .get("renameProvider")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("prepareProvider"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LspError::Disabled),
            res = transport.notify("initialized", json!({})) => res?,
        };
        initializing.0 = None;

        Ok(Arc::new(Self {
            idle_timer: Mutex::new(None),
            detected,
            transport,
            caps: ServerCapabilitiesSummary {
                supports_inlay_hints: server_caps
                    .get("inlayHintProvider")
                    .is_some_and(|provider| provider == true || provider.is_object()),
                supports_call_hierarchy,
                supports_pull_diagnostics,
                supports_prepare_rename,
                position_encoding,
            },
            open_docs: Mutex::new(HashMap::new()),
            doc_sync_lock: AsyncMutex::new(()),
            started_at: Instant::now(),
            initial_ready_settled: AtomicBool::new(false),
            last_workspace_change: Mutex::new(None),
        }))
    }

    pub fn detected(&self) -> &LspDetectedServer {
        &self.detected
    }

    pub fn is_dead(&self) -> bool {
        self.transport.is_dead()
    }

    pub fn is_reaped(&self) -> bool {
        self.transport.is_reaped()
    }

    pub fn pid(&self) -> Option<u32> {
        self.transport.pid()
    }

    pub fn open_doc_count(&self) -> usize {
        self.open_docs.lock().len()
    }

    pub fn active_progress_count(&self) -> usize {
        self.transport.active_progress_count()
    }

    pub(crate) fn is_ready(&self) -> bool {
        !self.is_dead()
            && self
                .initial_ready_settled
                .load(std::sync::atomic::Ordering::Acquire)
            && self.active_progress_count() == 0
    }

    pub(crate) fn idle_timer_cancelled(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        *self.idle_timer.lock() = Some(cancel);
        cancelled
    }

    pub async fn shutdown(&self) {
        self.idle_timer.lock().take();
        let _guard = TransportGuard(Some(Arc::clone(&self.transport)));
        self.transport.shutdown().await;
        self.open_docs.lock().clear();
    }

    pub fn force_kill_now(&self) {
        self.idle_timer.lock().take();
        self.transport.force_kill_now();
        self.open_docs.lock().clear();
    }

    fn record_workspace_change(&self, diag_seq: u64) {
        *self.last_workspace_change.lock() = Some(WorkspaceChangeMark {
            at: Instant::now(),
            diag_seq,
        });
    }

    fn document_is_current(&self, path: &Path, version: i64, rev: &str) -> bool {
        let key = open_doc_key(&canonicalize_best_effort(path));
        self.open_docs
            .lock()
            .get(&key)
            .is_some_and(|doc| !doc.sync_pending && doc.version == version && doc.rev == rev)
    }

    /// Synchronizes target document and resyncs other open docs, returning
    /// `(synced, others_changed)`.
    async fn sync_target_and_other_open_docs(
        &self,
        path: &Path,
    ) -> Result<(SyncedDoc, bool), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        self.sync_target_and_other_open_docs_inner(path).await
    }

    async fn sync_target_and_other_open_docs_inner(
        &self,
        path: &Path,
    ) -> Result<(SyncedDoc, bool), LspError> {
        let canon = canonicalize_best_effort(path);
        let prev_target = self
            .open_docs
            .lock()
            .get(&open_doc_key(&canon))
            .map(|d| (d.uri.clone(), d.version));
        let others_changed = self.resync_other_open_docs_inner(&canon).await;
        let (uri, version, raw_content, before_seq) = self.sync_document_inner(&canon).await?;
        let target_changed = prev_target
            .as_ref()
            .is_none_or(|(prev_uri, prev_ver)| prev_uri != &uri || *prev_ver != version);
        if prev_target.is_some() && target_changed {
            self.record_workspace_change(before_seq);
        }
        Ok((
            SyncedDoc {
                path: canon,
                uri,
                version,
                raw_content,
                before_seq,
                target_changed,
            },
            others_changed,
        ))
    }

    /// Synchronizes non-batch open docs once, then synchronizes every path in `paths`.
    /// Returns `(per_file_synced, others_changed, any_existing_batch_doc_mutated)`.
    async fn sync_batch_open_docs(
        &self,
        paths: &[PathBuf],
    ) -> (Vec<Result<SyncedDoc, LspError>>, bool, bool) {
        let _guard = self.doc_sync_lock.lock().await;
        let canonicals: Vec<(PathBuf, String)> = paths
            .iter()
            .map(|p| {
                let canon = canonicalize_best_effort(p);
                let key = open_doc_key(&canon);
                (canon, key)
            })
            .collect();
        let exclude_keys: HashSet<String> = canonicals.iter().map(|(_, k)| k.clone()).collect();
        let others_changed = self.resync_other_open_docs_excluding(&exclude_keys).await;

        let batch_seq_before = self.transport.diagnostic_sequence();
        let mut any_existing_mutated = false;
        let mut synced_by_key: HashMap<String, SyncedDoc> =
            HashMap::with_capacity(exclude_keys.len());
        let mut results = Vec::with_capacity(paths.len());

        for (canon, doc_key) in canonicals {
            if let Some(existing) = synced_by_key.get(&doc_key) {
                results.push(Ok(existing.clone()));
                continue;
            }
            let prev_target = self
                .open_docs
                .lock()
                .get(&doc_key)
                .map(|d| (d.uri.clone(), d.version));
            match self.sync_document_inner(&canon).await {
                Ok((uri, version, raw_content, before_seq)) => {
                    let target_changed = prev_target.as_ref().is_none_or(|(prev_uri, prev_ver)| {
                        prev_uri != &uri || *prev_ver != version
                    });
                    if prev_target.is_some() && target_changed {
                        any_existing_mutated = true;
                    }
                    let doc = SyncedDoc {
                        path: canon,
                        uri,
                        version,
                        raw_content,
                        before_seq,
                        target_changed,
                    };
                    synced_by_key.insert(doc_key, doc.clone());
                    results.push(Ok(doc));
                }
                Err(err) => results.push(Err(err)),
            }
        }

        if any_existing_mutated {
            self.record_workspace_change(batch_seq_before);
        }
        (results, others_changed, any_existing_mutated)
    }

    async fn resync_other_open_docs_inner(&self, exclude_canon: &Path) -> bool {
        let mut exclude = HashSet::with_capacity(1);
        exclude.insert(open_doc_key(exclude_canon));
        self.resync_other_open_docs_excluding(&exclude).await
    }

    async fn resync_other_open_docs_excluding(&self, exclude_keys: &HashSet<String>) -> bool {
        let other_open: Vec<PathBuf> = {
            let docs = self.open_docs.lock();
            docs.iter()
                .filter(|(k, _)| !exclude_keys.contains(k.as_str()))
                .map(|(_, doc)| doc.path.clone())
                .collect()
        };
        if other_open.is_empty() {
            return false;
        }
        let seq_before = self.transport.diagnostic_sequence();
        let mut mutated = false;
        for other in other_open {
            if other.is_file() {
                let prev_state = self
                    .open_docs
                    .lock()
                    .get(&open_doc_key(&other))
                    .map(|d| (d.uri.clone(), d.version));
                match self.sync_document_inner(&other).await {
                    Ok((new_uri, new_ver, _, _)) => {
                        if prev_state.as_ref() != Some(&(new_uri, new_ver)) {
                            mutated = true;
                        }
                    }
                    Err(_) if !other.is_file() => {
                        if self.close_document_inner(&other).await.is_some() {
                            mutated = true;
                        }
                    }
                    Err(_) => {}
                }
            } else if self.close_document_inner(&other).await.is_some() {
                mutated = true;
            }
        }
        if mutated {
            self.record_workspace_change(seq_before);
        }
        mutated
    }

    async fn sync_document_if_open(&self, path: &Path) -> Result<(), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        let canon = canonicalize_best_effort(path);
        {
            let mut docs = self.open_docs.lock();
            let Some(doc) = docs.get_mut(&open_doc_key(&canon)) else {
                return Ok(());
            };
            // A failed or cancelled refresh must invalidate outstanding replies, even
            // when the file has become unreadable or exceeds the synchronization cap.
            doc.sync_pending = true;
        }
        let _ = self.sync_document_inner(&canon).await?;
        Ok(())
    }

    async fn close_document(&self, path: &Path) -> Option<String> {
        let _guard = self.doc_sync_lock.lock().await;
        self.close_document_inner(path).await
    }

    async fn close_document_inner(&self, path: &Path) -> Option<String> {
        let canon = canonicalize_best_effort(path);
        let removed = {
            let mut docs = self.open_docs.lock();
            docs.remove(&open_doc_key(&canon))
                .or_else(|| docs.remove(&open_doc_key(path)))
        }?;
        self.transport.clear_superseded_uri(&removed.uri);
        let _ = self
            .transport
            .notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": removed.uri } }),
            )
            .await;
        Some(removed.uri)
    }

    async fn sync_document_inner(
        &self,
        path: &Path,
    ) -> Result<(String, i64, String, u64), LspError> {
        let canon = canonicalize_best_effort(path);
        let doc_key = open_doc_key(&canon);
        let uri = path_to_file_uri(&canon).ok_or_else(|| LspError::Protocol {
            method: "sync_document".into(),
            message: format!("Cannot convert path to file URI: {}", canon.display()),
        })?;

        let read_res = read_text_file_bounded_auto_gb_with_meta(
            &canon,
            MAX_SYNC_DOC_BYTES,
            RequestedEncoding::Auto,
            false,
        )
        .map_err(|err| LspError::Protocol {
            method: "sync_document".into(),
            message: err.to_string(),
        })?;

        let (decoded, meta) = match read_res {
            BoundedTextReadWithMeta::Ok(d, m) => (d, m),
            BoundedTextReadWithMeta::TooLarge(len) => {
                return Err(LspError::Protocol {
                    method: "sync_document".into(),
                    message: format!(
                        "File {} exceeds {} bytes ({len})",
                        canon.display(),
                        MAX_SYNC_DOC_BYTES
                    ),
                });
            }
            BoundedTextReadWithMeta::NotRegularFile => {
                return Err(LspError::Protocol {
                    method: "sync_document".into(),
                    message: format!("Path {} is not a regular file", canon.display()),
                });
            }
        };

        let fp = FileFingerprint::from_metadata(&meta);
        let new_rev = content_rev(&decoded.raw_content);
        let mut existing = self.open_docs.lock().get(&doc_key).cloned();
        if existing.as_ref().is_some_and(|prev| prev.uri != uri)
            && let Some(prev) = existing.take()
        {
            self.open_docs.lock().remove(&doc_key);
            self.transport.mark_superseded_uri(&prev.uri, &uri);
            let _ = self
                .transport
                .notify(
                    "textDocument/didClose",
                    json!({ "textDocument": { "uri": prev.uri } }),
                )
                .await;
        }
        if let Some(prev) = &existing
            && !prev.sync_pending
            && prev.len == fp.len
            && prev.mtime_ns == fp.mtime_ns
            && prev.rev == new_rev
        {
            return Ok((
                prev.uri.clone(),
                prev.version,
                decoded.raw_content,
                prev.diagnostics_floor,
            ));
        }

        let before_seq = self.transport.diagnostic_sequence();
        match existing {
            None => {
                self.transport.clear_superseded_uri_if_matches(&uri);
                let version = 1i64;
                let lang_id = self.detected.language.language_id_for_path(&canon);
                self.transport
                    .notify(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": uri,
                                "languageId": lang_id,
                                "version": version,
                                "text": decoded.raw_content,
                            }
                        }),
                    )
                    .await?;
                self.open_docs.lock().insert(
                    doc_key,
                    OpenDocState {
                        path: canon,
                        uri: uri.clone(),
                        version,
                        len: fp.len,
                        mtime_ns: fp.mtime_ns,
                        rev: new_rev,
                        sync_pending: false,
                        diagnostics_floor: before_seq,
                        diagnostic_baseline: None,
                    },
                );
                Ok((uri, version, decoded.raw_content, before_seq))
            }
            Some(mut prev) => {
                prev.sync_pending = false;
                if prev.rev == new_rev {
                    prev.path = canon;
                    prev.len = fp.len;
                    prev.mtime_ns = fp.mtime_ns;
                    let doc_uri = prev.uri.clone();
                    let version = prev.version;
                    let floor = prev.diagnostics_floor;
                    self.open_docs.lock().insert(doc_key, prev);
                    return Ok((doc_uri, version, decoded.raw_content, floor));
                }
                let next_version = prev.version.saturating_add(1);
                let doc_uri = prev.uri.clone();
                self.transport
                    .notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": doc_uri, "version": next_version },
                            "contentChanges": [{ "text": decoded.raw_content }],
                        }),
                    )
                    .await?;
                prev.path = canon;
                prev.version = next_version;
                prev.len = fp.len;
                prev.mtime_ns = fp.mtime_ns;
                prev.rev = new_rev;
                prev.diagnostics_floor = before_seq;
                self.open_docs.lock().insert(doc_key, prev);
                let _ = self
                    .transport
                    .notify(
                        "textDocument/didSave",
                        json!({ "textDocument": { "uri": doc_uri } }),
                    )
                    .await;
                Ok((doc_uri, next_version, decoded.raw_content, before_seq))
            }
        }
    }

    /// Synchronizes mutated files (or sends didClose on deletion) plus `didChangeWatchedFiles`.
    pub async fn notify_files_changed(&self, paths: &[PathBuf]) {
        if self.is_dead() || paths.is_empty() {
            return;
        }
        let seq_before = self.transport.diagnostic_sequence();
        let mut events = Vec::new();
        for path in paths {
            let canon = canonicalize_best_effort(path);
            if canon.is_dir() {
                if let Some(dir_uri) = path_to_file_uri(&canon) {
                    events.push(json!({ "uri": dir_uri, "type": 2 }));
                }
                let open_under: Vec<PathBuf> = self
                    .open_docs
                    .lock()
                    .values()
                    .map(|doc| &doc.path)
                    .filter(|doc| agyrs_core::paths::rel_posix_under(&canon, doc).is_some())
                    .cloned()
                    .collect();
                for doc_path in open_under {
                    if doc_path.is_file() {
                        let _ = self.sync_document_if_open(&doc_path).await;
                        if let Some(uri) = path_to_file_uri(&doc_path) {
                            events.push(json!({ "uri": uri, "type": 2 }));
                        }
                    } else if self.close_document(&doc_path).await.is_some()
                        && let Some(uri) = path_to_file_uri(&doc_path)
                    {
                        events.push(json!({ "uri": uri, "type": 3 }));
                    }
                }
                continue;
            }
            if canon.is_file() {
                let _ = self.sync_document_if_open(&canon).await;
                if let Some(uri) = path_to_file_uri(&canon) {
                    if cfg!(windows)
                        && let (Some(old_name), Some(new_name)) =
                            (path.file_name(), canon.file_name())
                        && old_name != new_name
                        && old_name
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&new_name.to_string_lossy())
                        && let Some(old_uri) = path_to_file_uri(path)
                        && old_uri != uri
                    {
                        events.push(json!({ "uri": old_uri, "type": 3 }));
                    }
                    events.push(json!({ "uri": uri, "type": 2 }));
                }
            } else {
                let _ = self.close_document(&canon).await;
                if let Some(uri) = path_to_file_uri(&canon) {
                    events.push(json!({ "uri": uri, "type": 3 }));
                }
            }
        }
        if !events.is_empty() {
            let _ = self
                .transport
                .notify(
                    "workspace/didChangeWatchedFiles",
                    json!({ "changes": events }),
                )
                .await;
            self.record_workspace_change(seq_before);
        }
    }

    pub async fn wait_for_initial_ready(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<bool, LspError> {
        client_ready::wait_for_initial_ready(
            &self.transport,
            &self.detected.server_name,
            self.detected.language,
            &self.initial_ready_settled,
            deadline,
        )
        .await
    }

    async fn wait_for_progress_settle(
        &self,
        deadline: tokio::time::Instant,
        idle_probe: Duration,
    ) -> Result<ProgressSettle, LspError> {
        client_ready::wait_for_progress_settle(
            &self.transport,
            &self.detected.server_name,
            deadline,
            idle_probe,
        )
        .await
    }

    async fn request_with_retry(
        &self,
        method: &str,
        params: Value,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
    ) -> Result<Value, LspError> {
        client_ready::request_with_retry(&self.transport, method, params, deadline, total_timeout)
            .await
    }

    async fn request_with_cold_invalid_params_retry(
        &self,
        method: &str,
        params: Value,
        deadline: tokio::time::Instant,
        total_timeout: Duration,
        settled_retry_used: &mut bool,
    ) -> Result<Value, LspError> {
        client_ready::request_with_cold_invalid_params_retry(
            &self.transport,
            &self.detected.server_name,
            method,
            params,
            client_ready::RetryBudget {
                started_at: self.started_at,
                deadline,
                total_timeout,
            },
            settled_retry_used,
        )
        .await
    }

    pub async fn references(
        &self,
        path: &Path,
        line0: u32,
        utf8_byte_col0: u32,
        include_declaration: bool,
        timeout: Duration,
    ) -> Result<Vec<LspLocation>, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (synced, _) = self.sync_target_and_other_open_docs(path).await?;
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout("textDocument/references", timeout));
        }
        let lsp_col = to_lsp_col(
            &synced.raw_content,
            line0,
            utf8_byte_col0,
            self.caps.position_encoding,
        );
        let params = json!({
            "textDocument": { "uri": synced.uri },
            "position": { "line": line0, "character": lsp_col },
            "context": { "includeDeclaration": include_declaration }
        });
        let mut result = self
            .request_with_retry("textDocument/references", params.clone(), deadline, timeout)
            .await?;

        if result.as_array().is_none_or(Vec::is_empty)
            && (self.active_progress_count() > 0
                || (include_declaration && self.started_at.elapsed() < Duration::from_secs(5)))
        {
            let should_retry = match self
                .wait_for_progress_settle(deadline, Duration::from_millis(300))
                .await?
            {
                ProgressSettle::TimedOut => {
                    return Err(indexing_timeout("textDocument/references", timeout));
                }
                ProgressSettle::IdleNoActivity => tokio::time::Instant::now() < deadline,
                ProgressSettle::Settled => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(indexing_timeout("textDocument/references", timeout));
                    }
                    true
                }
            };
            if should_retry {
                result = self
                    .request_with_retry("textDocument/references", params, deadline, timeout)
                    .await?;
                if result.as_array().is_none_or(Vec::is_empty) && self.active_progress_count() > 0 {
                    return Err(indexing_timeout("textDocument/references", timeout));
                }
            }
        }

        let Some(items) = result.as_array() else {
            return Ok(Vec::new());
        };
        Ok(parse_reference_locations(
            items,
            self.caps.position_encoding,
            MAX_SYNC_DOC_BYTES,
        ))
    }

    pub async fn prepare_and_rename(
        &self,
        path: &Path,
        ((line0, utf8_byte_col0), cursor_rev): ((u32, u32), Option<&str>),
        new_name: &str,
        allowed_roots: &[PathBuf],
        timeout: Duration,
    ) -> Result<LspRenamePlan, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let _guard = self.doc_sync_lock.lock().await;
        let (uri, version, raw_content, _) = self.sync_document_inner(path).await?;
        let source = canonicalize_best_effort(path);
        if cursor_rev.is_some_and(|expected| expected != content_rev(&raw_content)) {
            return Err(LspError::CannotRename(format!(
                "{} changed after resolving rename position; retry",
                source.display()
            )));
        }

        let _ = self.resync_other_open_docs_inner(&source).await;

        let mut revisions: HashMap<_, _> = self
            .open_docs
            .lock()
            .values()
            .map(|doc| {
                (
                    doc.path.clone(),
                    DocumentRevision {
                        version: doc.version,
                        raw_rev: doc.rev.clone(),
                    },
                )
            })
            .collect();

        drop(_guard);
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout("textDocument/rename", timeout));
        }

        let lsp_col = to_lsp_col(
            &raw_content,
            line0,
            utf8_byte_col0,
            self.caps.position_encoding,
        );
        let mut settled_retry_used = false;

        if self.caps.supports_prepare_rename {
            let prep = self
                .request_with_cold_invalid_params_retry(
                    "textDocument/prepareRename",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line0, "character": lsp_col },
                    }),
                    deadline,
                    timeout,
                    &mut settled_retry_used,
                )
                .await;
            match prep {
                Ok(val) if val.is_null() => {
                    return Err(LspError::CannotRename(format!(
                        "{}:{}:{}",
                        path.display(),
                        line0 + 1,
                        utf8_byte_col0 + 1
                    )));
                }
                Ok(_) => {}
                Err(LspError::Rpc { code: -32601, .. }) => {}
                Err(err) => return Err(err),
            }
        }

        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line0, "character": lsp_col },
            "newName": new_name,
        });
        let mut edit = self
            .request_rename_edit(
                params.clone(),
                allowed_roots,
                deadline,
                timeout,
                &mut settled_retry_used,
            )
            .await?;
        let mut synchronized_inputs = false;
        for path in edit.existing_inputs() {
            if revisions.contains_key(path) {
                continue;
            }
            let _guard = self.doc_sync_lock.lock().await;
            let (_, version, text, _) = self.sync_document_inner(path).await?;
            synchronized_inputs = true;
            revisions.insert(
                path.clone(),
                DocumentRevision {
                    version,
                    raw_rev: content_rev(&text),
                },
            );
        }
        if synchronized_inputs {
            edit = self
                .request_rename_edit(
                    params,
                    allowed_roots,
                    deadline,
                    timeout,
                    &mut settled_retry_used,
                )
                .await?;
        }
        // The initiating document may have no edits (e.g. a rename from an
        // import site). Its cursor must still identify the original symbol.
        let (_, current_version, current_text, _) = {
            let _guard = self.doc_sync_lock.lock().await;
            self.sync_document_inner(&source).await?
        };
        if current_version != version || current_text != raw_content {
            return Err(LspError::CannotRename(format!(
                "{} changed during rename; retry",
                source.display()
            )));
        }

        workspace_edit_to_plan(
            edit,
            self.caps.position_encoding,
            allowed_roots,
            &revisions,
            &self.detected.server_name,
            self.detected.language,
        )
    }

    async fn request_rename_edit(
        &self,
        params: Value,
        allowed_roots: &[PathBuf],
        deadline: tokio::time::Instant,
        total_timeout: Duration,
        settled_retry_used: &mut bool,
    ) -> Result<WorkspaceEdit, LspError> {
        let value = self
            .request_with_cold_invalid_params_retry(
                "textDocument/rename",
                params,
                deadline,
                total_timeout,
                settled_retry_used,
            )
            .await?;
        WorkspaceEdit::parse(&value, allowed_roots)
    }
}
