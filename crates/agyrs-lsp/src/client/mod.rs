pub(crate) mod code_actions;
mod diagnostics;
mod external;
pub(crate) mod hierarchy;
pub(crate) mod inspection;
mod snapshot;
mod watched;

use crate::client_ready::{self, ProgressSettle, StartCancelToken, indexing_timeout};
use crate::diag_parse::{parse_reference_locations, to_lsp_col};
use crate::edit_plan::{DocumentRevision, WorkspaceEdit, workspace_edit_to_plan};
use crate::position::PositionEncoding;
use crate::timeouts::StartTimeout;
use crate::transport::{LspTransport, TransportRegistry};
use crate::types::{LspDetectedServer, LspError, LspLocation, LspRenamePlan};
use agyrs_core::paths::{
    canonicalize_best_effort, normalize_lexical, path_to_file_uri, strip_windows_verbatim,
    to_posix_path,
};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, read_stamped_text_auto_gb};
use parking_lot::Mutex;
use serde_json::{Value, json};
use snapshot::{SyncedDoc, source_changed};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Mutex as AsyncMutex;

/// On-disk byte limit for synchronizing a document and verifying its revision.
pub const MAX_SYNC_DOC_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_OPEN_DOCS: usize = 64;

fn sync_read_error(path: &Path) -> LspError {
    let message = match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_SYNC_DOC_BYTES => format!(
            "File {} exceeds {} bytes ({})",
            path.display(),
            MAX_SYNC_DOC_BYTES,
            meta.len()
        ),
        Ok(meta) if !meta.is_file() => format!("Path {} is not a regular file", path.display()),
        Ok(_) => format!("Cannot read or decode {}", path.display()),
        Err(err) => format!("{}: {err}", path.display()),
    };
    LspError::Protocol {
        method: "sync_document".into(),
        message,
    }
}

pub(crate) fn open_doc_key(path: &Path) -> String {
    let stripped = strip_windows_verbatim(path.to_path_buf());
    let normalized = normalize_lexical(&stripped);
    let posix = to_posix_path(&normalized.to_string_lossy());
    posix.to_ascii_lowercase()
}

#[derive(Debug)]
struct OpenDocState {
    path: PathBuf,
    uri: String,
    // A rename holds another reference across both RPCs. Reopening the same
    // URI gets a distinct identity even when the version restarts at one.
    open_instance: Arc<()>,
    version: i64,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    raw_content: Arc<str>,
    last_used: u64,
    rev: String,
    sync_pending: bool,
    diagnostics_floor: u64,
    diagnostics_generation: u64,
    diagnostic_baseline: Option<(String, Arc<[u64]>)>,
}

impl OpenDocState {
    fn begin_change(&mut self) -> i64 {
        // A cancelled send can still reach the server. Reserve its version now
        // and force another full change on retry, even if the text was restored.
        self.sync_pending = true;
        self.version = self.version.saturating_add(1);
        self.version
    }
}

#[derive(Default, Clone, Copy)]
struct WorkspaceChange {
    diagnostics_floor: u64,
    generation: u64,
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
    supports_code_action_resolve: bool,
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
    doc_tick: AtomicU64,
    watched: Mutex<watched::WatchedFiles>,
    external: Option<external::ExternalChanges>,
    configuration_invalidated: AtomicBool,
    doc_sync_lock: AsyncMutex<()>,
    started_at: Instant,
    initial_ready_settled: AtomicBool,
    workspace_change: Mutex<WorkspaceChange>,
    python_refresh: AsyncMutex<u64>,
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // Cancellation can also discard a batch of evicted clients before their first poll.
        if !self.is_reaped() {
            self.transport.force_kill_now();
        }
    }
}

impl LspClient {
    pub async fn start(
        detected: LspDetectedServer,
        timeout: StartTimeout,
        cancel: StartCancelToken,
        transports: &TransportRegistry,
        watch_external: bool,
    ) -> Result<Arc<Self>, LspError> {
        if cancel.is_cancelled() {
            return Err(LspError::startup_cancelled());
        }
        let watch_start = SystemTime::now();
        let external = watch_external
            .then(|| external::ExternalChanges::start(&detected))
            .flatten();
        let transport = transports.spawn(&detected)?;
        let mut initializing = TransportGuard(Some(Arc::clone(&transport)));
        if cancel.is_cancelled() {
            return Err(LspError::startup_cancelled());
        }
        let root_uri =
            path_to_file_uri(&detected.project_root).ok_or_else(|| LspError::Protocol {
                method: "initialize".into(),
                message: format!(
                    "Cannot convert project root to file URI: {}",
                    detected.project_root.display()
                ),
            })?;
        let initial_ready_settled = AtomicBool::new(false);
        let init_result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LspError::startup_cancelled()),
            res = client_ready::initialize(&transport, &detected, &root_uri, timeout, &initial_ready_settled) => res?,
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

        initializing.0 = None;

        Ok(Arc::new(Self {
            idle_timer: Mutex::new(None),
            detected,
            transport,
            caps: ServerCapabilitiesSummary {
                supports_code_action_resolve: server_caps
                    .pointer("/codeActionProvider/resolveProvider")
                    == Some(&Value::Bool(true)),
                supports_inlay_hints: server_caps
                    .get("inlayHintProvider")
                    .is_some_and(|provider| provider == true || provider.is_object()),
                supports_call_hierarchy,
                supports_pull_diagnostics,
                supports_prepare_rename,
                position_encoding,
            },
            open_docs: Mutex::new(HashMap::new()),
            doc_tick: AtomicU64::new(1),
            watched: Mutex::new(watched::WatchedFiles::new(watch_start)),
            external,
            configuration_invalidated: AtomicBool::new(false),
            doc_sync_lock: AsyncMutex::new(()),
            started_at: Instant::now(),
            initial_ready_settled,
            workspace_change: Mutex::default(),
            python_refresh: AsyncMutex::default(),
        }))
    }

    pub fn detected(&self) -> &LspDetectedServer {
        &self.detected
    }

    pub fn is_dead(&self) -> bool {
        self.transport.is_dead()
    }

    pub(crate) fn invalidate_configuration(&self) {
        self.configuration_invalidated
            .store(true, Ordering::Release);
    }

    pub(crate) fn configuration_is_current(&self) -> bool {
        !self.configuration_invalidated.load(Ordering::Acquire)
    }

    pub(crate) fn crash_time(&self) -> Option<(Instant, Duration)> {
        let died_at = self.transport.died_at()?;
        Some((died_at, died_at.saturating_duration_since(self.started_at)))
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

    pub(crate) fn flycheck_pending(&self) -> bool {
        self.transport.flycheck_pending()
    }

    pub(crate) fn is_ready(&self) -> bool {
        !self.is_dead()
            && self.initial_ready_settled.load(Ordering::Acquire)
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

    fn record_workspace_change(&self, diag_seq: u64) -> u64 {
        // An unchanged document version says nothing about dependencies or config.
        // Older publications stay invalid even after long pauses between queries.
        let mut change = self.workspace_change.lock();
        change.diagnostics_floor = change.diagnostics_floor.max(diag_seq);
        // Two writes may share a publication sequence, notably on pull-only servers.
        change.generation = change.generation.wrapping_add(1);
        change.generation
    }

    async fn sync_target_and_other_open_docs(&self, path: &Path) -> Result<SyncedDoc, LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        self.sync_target_and_other_open_docs_inner(path).await
    }

    async fn sync_target_and_other_open_docs_inner(
        &self,
        path: &Path,
    ) -> Result<SyncedDoc, LspError> {
        let canon = canonicalize_best_effort(path);
        self.resync_other_open_docs_inner(&canon).await;
        let mut doc = self.sync_for_query(&canon, false).await?;
        self.refresh_clangd_diagnostics(&mut doc).await?;
        Ok(doc)
    }

    /// Synchronizes non-batch open docs once, then synchronizes every path in `paths`.
    async fn sync_batch_open_docs(&self, paths: &[PathBuf]) -> Vec<Result<SyncedDoc, LspError>> {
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
        self.resync_other_open_docs_excluding_mode(&exclude_keys, false)
            .await;

        let mut synced_by_key: HashMap<String, SyncedDoc> =
            HashMap::with_capacity(exclude_keys.len());
        let mut results = Vec::with_capacity(paths.len());

        for (canon, doc_key) in canonicals {
            if let Some(existing) = synced_by_key.get(&doc_key) {
                results.push(Ok(existing.clone()));
                continue;
            }
            match self.sync_for_query(&canon, false).await {
                Ok(doc) => {
                    synced_by_key.insert(doc_key, doc.clone());
                    results.push(Ok(doc));
                }
                Err(err) => results.push(Err(err)),
            }
        }

        for result in &mut results {
            if let Ok(doc) = result
                && let Err(error) = self.refresh_clangd_diagnostics(doc).await
            {
                *result = Err(error);
            }
        }
        results
    }

    async fn resync_other_open_docs_inner(&self, exclude_canon: &Path) {
        self.resync_other_open_docs_inner_mode(exclude_canon, false)
            .await
    }

    pub(super) async fn resync_other_open_docs_fresh(&self, exclude_canon: &Path) {
        self.resync_other_open_docs_inner_mode(exclude_canon, true)
            .await
    }

    async fn resync_other_open_docs_inner_mode(&self, exclude_canon: &Path, force_read: bool) {
        let mut exclude = HashSet::with_capacity(1);
        exclude.insert(open_doc_key(exclude_canon));
        self.resync_other_open_docs_excluding_mode(&exclude, force_read)
            .await
    }

    async fn resync_other_open_docs_excluding_mode(
        &self,
        exclude_keys: &HashSet<String>,
        force_read: bool,
    ) {
        let other_open: Vec<PathBuf> = {
            let docs = self.open_docs.lock();
            docs.iter()
                .filter(|(k, _)| !exclude_keys.contains(k.as_str()))
                .map(|(_, doc)| doc.path.clone())
                .collect()
        };
        for other in other_open {
            if self.sync_document(&other, false, force_read).await.is_err() && !other.is_file() {
                self.record_workspace_change(self.transport.diagnostic_sequence());
                let _ = self.close_document_inner(&other).await;
            }
        }
    }

    async fn sync_document_if_open(&self, path: &Path) -> Result<(), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        let canon = canonicalize_best_effort(path);
        if self.open_docs.lock().contains_key(&open_doc_key(&canon)) {
            self.sync_document(&canon, false, true).await?;
        }
        Ok(())
    }

    async fn close_document(&self, path: &Path) -> Result<Option<String>, LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        self.close_document_inner(path).await
    }

    async fn close_document_inner(&self, path: &Path) -> Result<Option<String>, LspError> {
        let canon = canonicalize_best_effort(path);
        let removed = {
            let mut docs = self.open_docs.lock();
            docs.remove(&open_doc_key(&canon))
                .or_else(|| docs.remove(&open_doc_key(path)))
        };
        let Some(removed) = removed else {
            return Ok(None);
        };
        self.transport.clear_superseded_uri(&removed.uri);
        self.transport.clear_published_diagnostics(&removed.uri);
        self.transport
            .notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": removed.uri } }),
            )
            .await?;
        Ok(Some(removed.uri))
    }

    /// Re-reads disk bytes unconditionally, avoiding Windows coarse (~15.6 ms)
    /// NTFS `ChangeTime` collisions across rapid same-size in-place overwrites.
    pub(super) async fn sync_document_fresh(
        &self,
        path: &Path,
    ) -> Result<(String, i64, Arc<str>, u64), LspError> {
        self.sync_document(path, true, true).await
    }

    // Only a direct query promotes a document. Background refreshes visit every
    // open sibling and must not turn hash iteration order into the eviction order.
    async fn sync_document(
        &self,
        path: &Path,
        promote: bool,
        force_read: bool,
    ) -> Result<(String, i64, Arc<str>, u64), LspError> {
        let canon = canonicalize_best_effort(path);
        let doc_key = open_doc_key(&canon);
        let uri = path_to_file_uri(&canon).ok_or_else(|| LspError::Protocol {
            method: "sync_document".into(),
            message: format!("Cannot convert path to file URI: {}", canon.display()),
        })?;

        let probe = (!force_read).then(|| FileChangeStamp::probe_regular_file(&canon));
        // Diagnostics may publish a new baseline while we read or send. Never
        // replace a live entry with a snapshot taken before either operation.
        let mut existing_uri = {
            let mut docs = self.open_docs.lock();
            if let Some(doc) = docs.get_mut(&doc_key) {
                if promote {
                    doc.last_used = self.doc_tick.fetch_add(1, Ordering::Relaxed);
                }
                if !force_read
                    && !doc.sync_pending
                    && doc.uri == uri
                    && doc.stamp != FileChangeStamp::default()
                    && probe == Some(Some((doc.fingerprint, doc.stamp)))
                {
                    return Ok((
                        doc.uri.clone(),
                        doc.version,
                        Arc::clone(&doc.raw_content),
                        doc.diagnostics_floor,
                    ));
                }
                Some(doc.uri.clone())
            } else {
                None
            }
        };
        let read_started = SystemTime::now();
        let Some((content, fingerprint, stamp)) =
            read_stamped_text_auto_gb(&canon, MAX_SYNC_DOC_BYTES)
        else {
            // A failed refresh must invalidate outstanding replies, including oversized files.
            if let Some(doc) = self.open_docs.lock().get_mut(&doc_key) {
                doc.sync_pending = true;
            }
            return Err(sync_read_error(&canon));
        };
        let stamp = if stamp.is_stable_at(fingerprint, read_started) {
            stamp
        } else {
            FileChangeStamp::default()
        };
        let raw_content: Arc<str> = content.into();
        let new_rev = content_rev(&raw_content);
        if let Some(old_uri) = existing_uri.take_if(|old| old.as_str() != uri) {
            self.record_workspace_change(self.transport.diagnostic_sequence());
            self.open_docs.lock().remove(&doc_key);
            self.transport.mark_superseded_uri(&old_uri, &uri);
            self.transport.clear_published_diagnostics(&old_uri);
            let _ = self
                .transport
                .notify(
                    "textDocument/didClose",
                    json!({ "textDocument": { "uri": old_uri } }),
                )
                .await;
        }
        let before_seq = self.transport.diagnostic_sequence();
        match existing_uri {
            None => {
                let victim = {
                    let docs = self.open_docs.lock();
                    if docs.len() >= MAX_OPEN_DOCS {
                        let victim = docs
                            .values()
                            .filter(|doc| Arc::strong_count(&doc.open_instance) == 1)
                            .min_by_key(|doc| doc.last_used)
                            .ok_or_else(|| LspError::Protocol {
                                method: "sync_document".into(),
                                message: "All open documents are in use by active renames".into(),
                            })?;
                        Some(victim.path.clone())
                    } else {
                        None
                    }
                };
                if let Some(path) = victim {
                    self.close_document_inner(&path).await?;
                }
                self.transport.clear_superseded_uri_if_matches(&uri);
                let version = 1i64;
                let diagnostics_generation = self.workspace_change.lock().generation;
                let lang_id = self.detected.language.language_id_for_path(&canon);
                self.transport
                    .notify(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": uri,
                                "languageId": lang_id,
                                "version": version,
                                "text": raw_content.as_ref(),
                            }
                        }),
                    )
                    .await?;
                self.open_docs.lock().insert(
                    doc_key,
                    OpenDocState {
                        path: canon,
                        uri: uri.clone(),
                        open_instance: Arc::new(()),
                        version,
                        fingerprint,
                        stamp,
                        raw_content: Arc::clone(&raw_content),
                        last_used: self.doc_tick.fetch_add(1, Ordering::Relaxed),
                        rev: new_rev,
                        sync_pending: false,
                        diagnostics_floor: before_seq,
                        diagnostics_generation,
                        diagnostic_baseline: None,
                    },
                );
                Ok((uri, version, raw_content, before_seq))
            }
            Some(doc_uri) => {
                let closed = || source_changed("sync_document");
                let refresh = |doc: &mut OpenDocState| {
                    doc.path = canon;
                    doc.fingerprint = fingerprint;
                    doc.stamp = stamp;
                    doc.raw_content = Arc::clone(&raw_content);
                };
                let next_version = {
                    let mut docs = self.open_docs.lock();
                    let doc = docs.get_mut(&doc_key).ok_or_else(closed)?;
                    if !doc.sync_pending && doc.rev == new_rev {
                        refresh(doc);
                        return Ok((doc_uri, doc.version, raw_content, doc.diagnostics_floor));
                    }
                    doc.begin_change()
                };
                let generation = self.record_workspace_change(before_seq);
                self.transport
                    .notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": doc_uri, "version": next_version },
                            "contentChanges": [{ "text": raw_content.as_ref() }],
                        }),
                    )
                    .await?;
                {
                    let mut docs = self.open_docs.lock();
                    let doc = docs.get_mut(&doc_key).ok_or_else(closed)?;
                    refresh(doc);
                    doc.sync_pending = false;
                    doc.rev = new_rev;
                    doc.diagnostics_floor = before_seq;
                    doc.diagnostics_generation = generation;
                }
                let _ = self
                    .transport
                    .notify(
                        "textDocument/didSave",
                        json!({ "textDocument": { "uri": doc_uri } }),
                    )
                    .await;
                Ok((doc_uri, next_version, raw_content, before_seq))
            }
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
        ((line0, utf8_byte_col0), cursor_rev): ((u32, u32), Option<&str>),
        include_declaration: bool,
        timeout: Duration,
    ) -> Result<Vec<LspLocation>, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        const METHOD: &str = "textDocument/references";
        let synced = self.sync_target_and_other_open_docs(path).await?;
        if cursor_rev.is_some_and(|rev| rev != synced.rev) {
            return Err(source_changed(METHOD));
        }
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout(METHOD, timeout));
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
        let request =
            |params| self.request_for_document(&synced, METHOD, params, deadline, timeout);
        let mut result = request(params.clone()).await?;

        let empty = |value: &Value| value.is_null() || value.as_array().is_some_and(Vec::is_empty);
        if empty(&result)
            && (self.active_progress_count() > 0
                || (include_declaration && self.started_at.elapsed() < Duration::from_secs(5)))
        {
            self.check_source(&synced, METHOD).await?;
            let should_retry = match self
                .wait_for_progress_settle(deadline, Duration::from_millis(300))
                .await?
            {
                ProgressSettle::TimedOut => {
                    return Err(indexing_timeout(METHOD, timeout));
                }
                ProgressSettle::IdleNoActivity => tokio::time::Instant::now() < deadline,
                ProgressSettle::Settled => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(indexing_timeout(METHOD, timeout));
                    }
                    true
                }
            };
            if should_retry {
                result = request(params).await?;
                if empty(&result) && self.active_progress_count() > 0 {
                    return Err(indexing_timeout(METHOD, timeout));
                }
            }
        }

        self.check_source(&synced, METHOD).await?;
        parse_reference_locations(&result, self.caps.position_encoding, MAX_SYNC_DOC_BYTES)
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
        let source = canonicalize_best_effort(path);
        let (uri, version, raw_content, _) = self.sync_document_fresh(&source).await?;
        let source_key = open_doc_key(&source);
        let source_instance = self
            .open_docs
            .lock()
            .get(&source_key)
            .map(|doc| Arc::clone(&doc.open_instance))
            .ok_or_else(|| LspError::CannotRename("Source closed before rename".into()))?;
        if cursor_rev.is_some_and(|expected| expected != content_rev(&raw_content)) {
            return Err(LspError::CannotRename(format!(
                "{} changed after resolving rename position; retry",
                source.display()
            )));
        }

        self.resync_other_open_docs_fresh(&source).await;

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
            let (_, version, text, _) = self.sync_document_fresh(path).await?;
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
        let source_unchanged = {
            let _guard = self.doc_sync_lock.lock().await;
            let (_, current_version, current_text, _) = self.sync_document_fresh(&source).await?;
            current_version == version
                && current_text == raw_content
                && self
                    .open_docs
                    .lock()
                    .get(&source_key)
                    .is_some_and(|doc| Arc::ptr_eq(&source_instance, &doc.open_instance))
        };
        if !source_unchanged {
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
        .map_err(|err| {
            err.into_lsp(|path| {
                LspError::CannotRename(format!(
                    "{} changed during rename or has no matching document version; retry",
                    path.display()
                ))
            })
        })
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
