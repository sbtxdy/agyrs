use crate::client_ready::{self, ProgressSettle, indexing_timeout, timeout_ms};
use crate::diag_parse::{parse_diagnostics_for_file, parse_pos};
use crate::edit_plan::{DocumentRevision, WorkspaceEdit, workspace_edit_to_plan};
use crate::position::{
    PositionEncoding, byte_col_to_lsp_col, lsp_pos_to_one_based_utf8, nth_line_without_eol,
};
use crate::transport::LspTransport;
use crate::types::{LspDetectedServer, LspDiagnostic, LspError, LspLocation, LspRenamePlan};
use agyrs_core::encoding::{
    RequestedEncoding, read_text_file_bounded, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{canonicalize_best_effort, file_uri_to_path, path_to_file_uri};
use agyrs_core::rev::content_rev;
use agyrs_core::workspace::FileFingerprint;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

const MAX_SYNC_DOC_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct OpenDocState {
    uri: String,
    version: i64,
    len: u64,
    mtime_ns: i128,
    rev: String,
    diagnostics_floor: u64,
}

// The reader tasks own the transport too. Dropping the initialize future alone
// cannot close the pipes or release the child process.
struct InitializingTransport(Option<Arc<LspTransport>>);

impl Drop for InitializingTransport {
    fn drop(&mut self) {
        if let Some(transport) = self.0.take() {
            transport.force_kill_now();
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ServerCapabilitiesSummary {
    supports_pull_diagnostics: bool,
    supports_prepare_rename: bool,
    position_encoding: PositionEncoding,
}

pub struct LspClient {
    detected: LspDetectedServer,
    transport: Arc<LspTransport>,
    caps: ServerCapabilitiesSummary,
    open_docs: Mutex<HashMap<PathBuf, OpenDocState>>,
    doc_sync_lock: AsyncMutex<()>,
    started_at: Instant,
    initial_ready_settled: AtomicBool,
}

impl LspClient {
    pub async fn start(
        detected: LspDetectedServer,
        timeout: Duration,
    ) -> Result<Arc<Self>, LspError> {
        let transport = LspTransport::spawn(&detected)?;
        let mut initializing = InitializingTransport(Some(Arc::clone(&transport)));
        let root_uri =
            path_to_file_uri(&detected.project_root).ok_or_else(|| LspError::Protocol {
                method: "initialize".into(),
                message: format!(
                    "Cannot convert project root to file URI: {}",
                    detected.project_root.display()
                ),
            })?;
        let folder_name = detected
            .project_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("workspace");

        let mut init_params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "agyrs-lsp", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": folder_name }],
            "capabilities": {
                "general": {
                    "positionEncodings": ["utf-8", "utf-16"]
                },
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                    "applyEdit": false,
                    "didChangeWatchedFiles": { "dynamicRegistration": false }
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                        "didSave": true
                    },
                    "publishDiagnostics": {
                        "versionSupport": true,
                        "relatedInformation": false
                    },
                    "diagnostic": {
                        "dynamicRegistration": false
                    },
                    "references": {
                        "dynamicRegistration": false
                    },
                    "rename": {
                        "dynamicRegistration": false,
                        "prepareSupport": true,
                        "prepareSupportDefaultBehavior": 1
                    }
                }
            }
        });
        if let Some(ref tsserver) = detected.tsserver_path
            && let Some(obj) = init_params.as_object_mut()
        {
            obj.insert(
                "initializationOptions".to_string(),
                json!({ "tsserver": { "path": tsserver.to_string_lossy() } }),
            );
        }

        let init_result = transport
            .request("initialize", init_params, timeout)
            .await?;

        let server_caps = init_result.get("capabilities").unwrap_or(&Value::Null);
        let position_encoding = PositionEncoding::from_server_cap(
            server_caps.get("positionEncoding").and_then(|v| v.as_str()),
        );

        let supports_pull_diagnostics = server_caps
            .get("diagnosticProvider")
            .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
        let supports_prepare_rename = server_caps
            .get("renameProvider")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("prepareProvider"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        transport.notify("initialized", json!({})).await?;
        initializing.0 = None;

        Ok(Arc::new(Self {
            detected,
            transport,
            caps: ServerCapabilitiesSummary {
                supports_pull_diagnostics,
                supports_prepare_rename,
                position_encoding,
            },
            open_docs: Mutex::new(HashMap::new()),
            doc_sync_lock: AsyncMutex::new(()),
            started_at: Instant::now(),
            initial_ready_settled: AtomicBool::new(false),
        }))
    }

    pub fn detected(&self) -> &LspDetectedServer {
        &self.detected
    }

    pub fn is_dead(&self) -> bool {
        self.transport.is_dead()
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

    pub async fn shutdown(&self) {
        self.transport.shutdown().await;
        self.open_docs.lock().clear();
    }

    pub fn force_kill_now(&self) {
        self.transport.force_kill_now();
        self.open_docs.lock().clear();
    }

    /// Returns the URI, version, text and last diagnostic sequence before that version was sent.
    async fn sync_document_tracked(
        &self,
        path: &Path,
    ) -> Result<(String, i64, String, u64), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        self.sync_document_inner(path).await
    }

    async fn sync_document_if_open(&self, path: &Path) -> Result<(), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
        let canon = canonicalize_best_effort(path);
        if !self.open_docs.lock().contains_key(&canon) {
            return Ok(());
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
            docs.remove(&canon).or_else(|| docs.remove(path))
        }?;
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
            agyrs_core::encoding::BoundedTextReadWithMeta::Ok(d, m) => (d, m),
            agyrs_core::encoding::BoundedTextReadWithMeta::TooLarge(len) => {
                return Err(LspError::Protocol {
                    method: "sync_document".into(),
                    message: format!(
                        "File {} exceeds {} bytes ({len})",
                        canon.display(),
                        MAX_SYNC_DOC_BYTES
                    ),
                });
            }
            agyrs_core::encoding::BoundedTextReadWithMeta::NotRegularFile => {
                return Err(LspError::Protocol {
                    method: "sync_document".into(),
                    message: format!("Path {} is not a regular file", canon.display()),
                });
            }
        };

        let fp = FileFingerprint::from_metadata(&meta);
        let new_rev = content_rev(&decoded.raw_content);
        let existing = self.open_docs.lock().get(&canon).cloned();
        if let Some(prev) = &existing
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
                    canon,
                    OpenDocState {
                        uri: uri.clone(),
                        version,
                        len: fp.len,
                        mtime_ns: fp.mtime_ns,
                        rev: new_rev,
                        diagnostics_floor: before_seq,
                    },
                );
                Ok((uri, version, decoded.raw_content, before_seq))
            }
            Some(mut prev) => {
                if prev.rev == new_rev {
                    prev.len = fp.len;
                    prev.mtime_ns = fp.mtime_ns;
                    self.open_docs.lock().insert(canon, prev.clone());
                    return Ok((
                        prev.uri,
                        prev.version,
                        decoded.raw_content,
                        prev.diagnostics_floor,
                    ));
                }
                let next_version = prev.version.saturating_add(1);
                self.transport
                    .notify(
                        "textDocument/didChange",
                        json!({
                            "textDocument": { "uri": prev.uri, "version": next_version },
                            "contentChanges": [{ "text": decoded.raw_content }],
                        }),
                    )
                    .await?;
                let _ = self
                    .transport
                    .notify(
                        "textDocument/didSave",
                        json!({ "textDocument": { "uri": prev.uri } }),
                    )
                    .await;
                prev.version = next_version;
                prev.len = fp.len;
                prev.mtime_ns = fp.mtime_ns;
                prev.rev = new_rev;
                prev.diagnostics_floor = before_seq;
                self.open_docs.lock().insert(canon, prev.clone());
                Ok((prev.uri, next_version, decoded.raw_content, before_seq))
            }
        }
    }

    /// Synchronizes mutated files (or sends didClose on deletion) plus `didChangeWatchedFiles`.
    pub async fn notify_files_changed(&self, paths: &[PathBuf]) {
        if self.is_dead() || paths.is_empty() {
            return;
        }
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
                    .keys()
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

    fn ensure_alive(&self, method: &str, detail: &str) -> Result<(), LspError> {
        client_ready::ensure_alive(&self.transport, &self.detected.server_name, method, detail)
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

    pub async fn diagnostics(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (uri, version, raw_content, before_seq) = self.sync_document_tracked(path).await?;
        let ready = self.wait_for_initial_ready(deadline).await?;

        if self.caps.supports_pull_diagnostics
            && let Some(diags) = self
                .pull_diagnostics(path, &uri, &raw_content, deadline, timeout, ready)
                .await?
        {
            return Ok(diags);
        }

        let notify = self.transport.diag_notify();
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(published) = self.transport.get_published_diagnostics(&uri)
                && published.sequence > before_seq
                && published.version.is_none_or(|v| v == version)
            {
                return Ok(parse_diagnostics_for_file(
                    path,
                    &published.raw_items,
                    Some(&raw_content),
                    self.caps.position_encoding,
                ));
            }
            self.ensure_alive("publishDiagnostics", "exited before publishing diagnostics")?;
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ =
                tokio::time::timeout((deadline - now).min(Duration::from_millis(250)), notified)
                    .await;
        }

        Err(LspError::Timeout {
            method: "publishDiagnostics".into(),
            timeout_ms: timeout_ms(timeout),
        })
    }

    async fn pull_diagnostics(
        &self,
        path: &Path,
        uri: &str,
        raw_content: &str,
        deadline: tokio::time::Instant,
        timeout: Duration,
        ready: bool,
    ) -> Result<Option<Vec<LspDiagnostic>>, LspError> {
        if !ready {
            return Err(indexing_timeout("textDocument/diagnostic", timeout));
        }
        let params = json!({ "textDocument": { "uri": uri } });
        for attempt in 0..2 {
            let val = match self
                .request_with_retry("textDocument/diagnostic", params.clone(), deadline, timeout)
                .await
            {
                Ok(v) => v,
                Err(LspError::Rpc { code: -32601, .. }) => return Ok(None),
                Err(err) => return Err(err),
            };
            let Some(items) = val.get("items").and_then(|v| v.as_array()) else {
                return Ok(None);
            };
            if items.is_empty() && self.active_progress_count() > 0 {
                if attempt == 0 {
                    match self
                        .wait_for_progress_settle(deadline, Duration::from_millis(250))
                        .await?
                    {
                        ProgressSettle::TimedOut => {
                            return Err(indexing_timeout("textDocument/diagnostic", timeout));
                        }
                        ProgressSettle::IdleNoActivity => {
                            if tokio::time::Instant::now() >= deadline {
                                return Ok(Some(parse_diagnostics_for_file(
                                    path,
                                    items,
                                    Some(raw_content),
                                    self.caps.position_encoding,
                                )));
                            }
                        }
                        ProgressSettle::Settled => {
                            if tokio::time::Instant::now() >= deadline {
                                return Err(indexing_timeout("textDocument/diagnostic", timeout));
                            }
                        }
                    }
                    continue;
                }
                return Err(indexing_timeout("textDocument/diagnostic", timeout));
            }
            return Ok(Some(parse_diagnostics_for_file(
                path,
                items,
                Some(raw_content),
                self.caps.position_encoding,
            )));
        }
        Ok(None)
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
        let (uri, _ver, raw_content, _) = self.sync_document_tracked(path).await?;
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout("textDocument/references", timeout));
        }
        let lsp_col = to_lsp_col(
            &raw_content,
            line0,
            utf8_byte_col0,
            self.caps.position_encoding,
        );
        let params = json!({
            "textDocument": { "uri": uri },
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
        Ok(self.parse_reference_locations(items))
    }

    fn parse_reference_locations(&self, items: &[Value]) -> Vec<LspLocation> {
        let mut out = Vec::with_capacity(items.len());
        let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
        for item in items {
            let Some(loc_uri) = item.get("uri").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(loc_path) = file_uri_to_path(loc_uri) else {
                continue;
            };
            let canon = canonicalize_best_effort(&loc_path);
            let Some(range) = item.get("range") else {
                continue;
            };
            let (Some((sl, sc)), Some((el, ec))) =
                (parse_pos(range.get("start")), parse_pos(range.get("end")))
            else {
                continue;
            };
            let text_opt = file_cache
                .entry(canon.clone())
                .or_insert_with(|| {
                    read_text_file_bounded(
                        &canon,
                        MAX_SYNC_DOC_BYTES,
                        RequestedEncoding::Auto,
                        false,
                    )
                    .ok()
                    .and_then(|r| match r {
                        agyrs_core::encoding::BoundedTextRead::Ok(d) => Some(d.raw_content),
                        _ => None,
                    })
                })
                .as_deref();
            let (line, column) =
                lsp_pos_to_one_based_utf8(text_opt, sl, sc, self.caps.position_encoding);
            let (end_line, end_column) =
                lsp_pos_to_one_based_utf8(text_opt, el, ec, self.caps.position_encoding);
            out.push(LspLocation {
                path: canon,
                line,
                column,
                end_line,
                end_column,
            });
        }
        out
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

        let other_open: Vec<PathBuf> = {
            let docs = self.open_docs.lock();
            docs.keys().filter(|p| *p != &source).cloned().collect()
        };
        for other in other_open {
            if other.is_file() {
                if self.sync_document_inner(&other).await.is_err() && !other.is_file() {
                    let _ = self.close_document_inner(&other).await;
                }
            } else {
                let _ = self.close_document_inner(&other).await;
            }
        }

        let mut revisions: HashMap<_, _> = self
            .open_docs
            .lock()
            .iter()
            .map(|(p, doc)| {
                (
                    p.clone(),
                    DocumentRevision {
                        version: doc.version,
                        raw_rev: doc.rev.clone(),
                    },
                )
            })
            .collect();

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
        let (_, current_version, _, _) = self.sync_document_inner(&source).await?;
        if current_version != version {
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

fn to_lsp_col(
    raw_content: &str,
    line0: u32,
    utf8_byte_col0: u32,
    encoding: PositionEncoding,
) -> u32 {
    match nth_line_without_eol(raw_content, line0) {
        Some(line) => byte_col_to_lsp_col(line, utf8_byte_col0 as usize, encoding),
        None => utf8_byte_col0,
    }
}
