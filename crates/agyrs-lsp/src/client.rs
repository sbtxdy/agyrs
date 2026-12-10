use crate::edit_plan::workspace_edit_to_plan;
use crate::position::{
    PositionEncoding, byte_col_to_lsp_col, lsp_pos_to_one_based_utf8, nth_line_without_eol,
};
use crate::transport::LspTransport;
use crate::types::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticSeverity, LspError, LspLocation, LspRenamePlan,
};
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
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const MAX_SYNC_DOC_BYTES: u64 = 16 * 1024 * 1024;
const CONTENT_MODIFIED_ERR: i64 = -32801;

#[derive(Debug, Clone)]
struct OpenDocState {
    uri: String,
    version: i64,
    len: u64,
    mtime_ns: i128,
    rev: String,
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
}

impl LspClient {
    pub async fn start(
        detected: LspDetectedServer,
        timeout: Duration,
    ) -> Result<Arc<Self>, LspError> {
        let transport = LspTransport::spawn(&detected)?;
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

        let init_result = match transport.request("initialize", init_params, timeout).await {
            Ok(v) => v,
            Err(err) => {
                transport.shutdown().await;
                return Err(err);
            }
        };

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

        if let Err(err) = transport.notify("initialized", json!({})).await {
            transport.shutdown().await;
            return Err(err);
        }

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
    }

    /// Ensures `path` is opened and up-to-date in the LSP server, returning `(uri, version, raw_content)`.
    async fn sync_document(&self, path: &Path) -> Result<(String, i64, String), LspError> {
        let _guard = self.doc_sync_lock.lock().await;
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
        let existing = self.open_docs.lock().get(&canon).cloned();
        if let Some(prev) = &existing
            && prev.len == fp.len
            && prev.mtime_ns == fp.mtime_ns
        {
            return Ok((prev.uri.clone(), prev.version, decoded.raw_content));
        }

        let new_rev = content_rev(&decoded.raw_content);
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
                    },
                );
                Ok((uri, version, decoded.raw_content))
            }
            Some(mut prev) => {
                if prev.rev == new_rev {
                    prev.len = fp.len;
                    prev.mtime_ns = fp.mtime_ns;
                    self.open_docs.lock().insert(canon, prev.clone());
                    return Ok((prev.uri, prev.version, decoded.raw_content));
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
                self.open_docs.lock().insert(canon, prev.clone());
                Ok((prev.uri, next_version, decoded.raw_content))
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
                let open_under: Vec<PathBuf> = self
                    .open_docs
                    .lock()
                    .keys()
                    .filter(|doc| agyrs_core::paths::rel_posix_under(&canon, doc).is_some())
                    .cloned()
                    .collect();
                for doc_path in open_under {
                    if doc_path.is_file() {
                        let _ = self.sync_document(&doc_path).await;
                        if let Some(uri) = path_to_file_uri(&doc_path) {
                            events.push(json!({ "uri": uri, "type": 2 }));
                        }
                    } else {
                        let removed = self.open_docs.lock().remove(&doc_path);
                        if let Some(prev) = removed {
                            let _ = self
                                .transport
                                .notify(
                                    "textDocument/didClose",
                                    json!({ "textDocument": { "uri": prev.uri } }),
                                )
                                .await;
                            if let Some(uri) = path_to_file_uri(&doc_path) {
                                events.push(json!({ "uri": uri, "type": 3 }));
                            }
                        }
                    }
                }
                continue;
            }
            let exists = canon.is_file();
            let was_open = self.open_docs.lock().contains_key(&canon);
            if exists {
                if was_open {
                    let _ = self.sync_document(&canon).await;
                }
                if let Some(uri) = path_to_file_uri(&canon) {
                    events.push(json!({ "uri": uri, "type": 2 }));
                }
            } else {
                let removed = if was_open {
                    self.open_docs.lock().remove(&canon)
                } else {
                    None
                };
                if let Some(prev) = removed {
                    let _ = self
                        .transport
                        .notify(
                            "textDocument/didClose",
                            json!({ "textDocument": { "uri": prev.uri } }),
                        )
                        .await;
                }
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

    pub async fn diagnostics(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let before_diag = path_to_file_uri(&canonicalize_best_effort(path))
            .and_then(|u| self.transport.get_published_diagnostics(&u));
        let before_seq = before_diag.as_ref().map_or(0, |d| d.sequence);
        let before_version = {
            let canon = canonicalize_best_effort(path);
            self.open_docs.lock().get(&canon).map(|d| d.version)
        };

        let (uri, version, raw_content) = self.sync_document(path).await?;
        let doc_unchanged = before_version == Some(version);

        if self.caps.supports_pull_diagnostics {
            let pull_res = self
                .request_with_retry(
                    "textDocument/diagnostic",
                    json!({ "textDocument": { "uri": uri } }),
                    timeout,
                )
                .await;
            match pull_res {
                Ok(val) => {
                    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
                        return Ok(parse_diagnostics_for_file(
                            path,
                            items,
                            Some(&raw_content),
                            self.caps.position_encoding,
                        ));
                    }
                    if val.get("kind").and_then(|k| k.as_str()) == Some("unchanged")
                        && let Some(cached) = self.transport.get_published_diagnostics(&uri)
                    {
                        return Ok(parse_diagnostics_for_file(
                            path,
                            &cached.raw_items,
                            Some(&raw_content),
                            self.caps.position_encoding,
                        ));
                    }
                }
                Err(LspError::Rpc { code: -32601, .. }) => {}
                Err(err) => return Err(err),
            }
        }

        if let Some(cached) = self.transport.get_published_diagnostics(&uri)
            && self.transport.active_progress_count() == 0
            && (cached.version.is_some_and(|v| v >= version)
                || (doc_unchanged && cached.version.is_none()))
        {
            return Ok(parse_diagnostics_for_file(
                path,
                &cached.raw_items,
                Some(&raw_content),
                self.caps.position_encoding,
            ));
        }

        let notify = self.transport.diag_notify();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(published) = self.transport.get_published_diagnostics(&uri) {
                let fresh = published.version.is_some_and(|v| v >= version)
                    || (published.version.is_none() && published.sequence > before_seq);
                if fresh {
                    return Ok(parse_diagnostics_for_file(
                        path,
                        &published.raw_items,
                        Some(&raw_content),
                        self.caps.position_encoding,
                    ));
                }
            }
            if self.is_dead() {
                return Err(LspError::Protocol {
                    method: "publishDiagnostics".into(),
                    message: format!(
                        "LSP server {} exited before publishing diagnostics",
                        self.detected.server_name
                    ),
                });
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let wait_for = (deadline - now).min(Duration::from_millis(250));
            let _ = tokio::time::timeout(wait_for, notify.notified()).await;
        }

        if let Some(published) = self.transport.get_published_diagnostics(&uri) {
            return Ok(parse_diagnostics_for_file(
                path,
                &published.raw_items,
                Some(&raw_content),
                self.caps.position_encoding,
            ));
        }
        Ok(Vec::new())
    }

    pub async fn references(
        &self,
        path: &Path,
        line0: u32,
        utf8_byte_col0: u32,
        include_declaration: bool,
        timeout: Duration,
    ) -> Result<Vec<LspLocation>, LspError> {
        let (uri, _ver, raw_content) = self.sync_document(path).await?;
        let lsp_col = to_lsp_col(
            &raw_content,
            line0,
            utf8_byte_col0,
            self.caps.position_encoding,
        );
        let result = self
            .request_with_retry(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line0, "character": lsp_col },
                    "context": { "includeDeclaration": include_declaration }
                }),
                timeout,
            )
            .await?;

        let Some(items) = result.as_array() else {
            return Ok(Vec::new());
        };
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
            let Some((sl, sc)) = parse_pos(range.get("start")) else {
                continue;
            };
            let Some((el, ec)) = parse_pos(range.get("end")) else {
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
        Ok(out)
    }

    pub async fn prepare_and_rename(
        &self,
        path: &Path,
        line0: u32,
        utf8_byte_col0: u32,
        new_name: &str,
        allowed_roots: &[PathBuf],
        timeout: Duration,
    ) -> Result<LspRenamePlan, LspError> {
        let (uri, _ver, raw_content) = self.sync_document(path).await?;
        let lsp_col = to_lsp_col(
            &raw_content,
            line0,
            utf8_byte_col0,
            self.caps.position_encoding,
        );

        if self.caps.supports_prepare_rename {
            let prep = self
                .request_with_retry(
                    "textDocument/prepareRename",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line0, "character": lsp_col },
                    }),
                    timeout,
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

        let edit_val = self
            .request_with_retry(
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line0, "character": lsp_col },
                    "newName": new_name,
                }),
                timeout,
            )
            .await?;

        workspace_edit_to_plan(
            &edit_val,
            self.caps.position_encoding,
            allowed_roots,
            &self.detected.server_name,
            self.detected.language,
        )
    }

    async fn request_with_retry(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut backoff_ms = 50u64;
        loop {
            let now = tokio::time::Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(LspError::Timeout {
                    method: method.to_string(),
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                });
            }
            match self
                .transport
                .request(method, params.clone(), remaining)
                .await
            {
                Ok(v) => return Ok(v),
                Err(LspError::Rpc {
                    code: CONTENT_MODIFIED_ERR,
                    ..
                }) => {
                    let sleep_for = Duration::from_millis(backoff_ms).min(remaining);
                    if sleep_for.is_zero() {
                        return Err(LspError::Timeout {
                            method: method.to_string(),
                            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                        });
                    }
                    tokio::time::sleep(sleep_for).await;
                    backoff_ms = (backoff_ms * 2).min(400);
                }
                Err(err) => return Err(err),
            }
        }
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

fn parse_pos(val: Option<&Value>) -> Option<(u32, u32)> {
    let obj = val?;
    let line = u32::try_from(obj.get("line")?.as_u64()?).ok()?;
    let col = u32::try_from(obj.get("character")?.as_u64()?).ok()?;
    Some((line, col))
}

fn parse_diagnostics_for_file(
    path: &Path,
    items: &[Value],
    raw_content: Option<&str>,
    encoding: PositionEncoding,
) -> Vec<LspDiagnostic> {
    let canon = canonicalize_best_effort(path);
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(range) = item.get("range") else {
            continue;
        };
        let (sl, sc) = parse_pos(range.get("start")).unwrap_or((0, 0));
        let (el, ec) = parse_pos(range.get("end")).unwrap_or((sl, sc));
        let (line, column) = lsp_pos_to_one_based_utf8(raw_content, sl, sc, encoding);
        let (end_line, end_column) = lsp_pos_to_one_based_utf8(raw_content, el, ec, encoding);
        let severity =
            LspDiagnosticSeverity::from_lsp_code(item.get("severity").and_then(|v| v.as_u64()));
        let code = item.get("code").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = item
            .get("source")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let message = item
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(LspDiagnostic {
            path: canon.clone(),
            line,
            column,
            end_line,
            end_column,
            severity,
            code,
            source,
            message,
        });
    }
    out.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
    });
    out
}
