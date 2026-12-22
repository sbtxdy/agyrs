use super::{LspClient, SyncedDoc, WorkspaceChange};
use crate::client_ready::{self, ProgressSettle, PublishedDiagWait, indexing_timeout};
use crate::diag_parse::{merge_and_dedup_diagnostics, parse_diagnostics_for_file};
use crate::transport::PublishedUriDiagnostics;
use crate::types::{LspDiagnostic, LspError, LspLanguage};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::rev::content_rev;
use serde_json::json;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CROSS_FILE_GRACE: Duration = Duration::from_millis(350);

fn fingerprint(item: &LspDiagnostic) -> u64 {
    // Moving an existing diagnostic down a few lines is not a new error.
    let mut state = DefaultHasher::new();
    (item.severity, &item.source, &item.code, &item.message).hash(&mut state);
    state.finish()
}

impl LspClient {
    /// Snapshot the revision and its prior baseline under the same lease. Edits
    /// may proceed during the RPC, so reject replies for a changed workspace.
    pub(crate) async fn diagnostics_for_revision(
        &self,
        path: &Path,
        rev: &str,
        before: Option<&str>,
        timeout: Duration,
    ) -> Option<Vec<LspDiagnostic>> {
        let deadline = tokio::time::Instant::now() + timeout;
        let external_generation = self.external_generation();
        let _guard = self.doc_sync_lock.lock().await;
        let synced = self
            .sync_target_and_other_open_docs_inner(path)
            .await
            .ok()?;
        if rev != content_rev(&normalize_crlf_cow(&synced.raw_content)) {
            return None;
        }
        let prior = self
            .open_docs
            .lock()
            .get(&super::open_doc_key(&synced.path))?
            .diagnostic_baseline
            .as_ref()
            .filter(|(known, _)| before == Some(known.as_str()))
            .map(|(_, hashes)| std::sync::Arc::clone(hashes));
        drop(_guard);
        let mut items = self
            .query_synced_diagnostics(&synced, external_generation, true, deadline, timeout)
            .await
            .ok()?;
        if !self.document_is_current(
            &synced.path,
            synced.version,
            &content_rev(&synced.raw_content),
        ) {
            return None;
        }
        items.sort_by_cached_key(|item| {
            let known = prior
                .as_ref()
                .is_some_and(|hashes| hashes.contains(&fingerprint(item)));
            (item.severity, known)
        });
        Some(items)
    }

    pub async fn diagnostics(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let external_generation = self.external_generation();
        let synced = self.sync_target_and_other_open_docs(path).await?;
        let ready = self.wait_for_initial_ready(deadline).await?;
        self.query_synced_diagnostics(&synced, external_generation, ready, deadline, timeout)
            .await
    }

    pub(crate) async fn diagnostics_batch(
        &self,
        paths: &[PathBuf],
        per_file_cap: Duration,
        overall_deadline: tokio::time::Instant,
        total_budget: Duration,
    ) -> Vec<Result<Vec<LspDiagnostic>, LspError>> {
        if paths.is_empty() {
            return Vec::new();
        }
        // The manager drains external events once per group, not between files.
        let external_generation = self.external_generation();
        let synced_docs = self.sync_batch_open_docs(paths).await;
        if synced_docs.iter().all(Result::is_err) {
            return synced_docs
                .into_iter()
                .filter_map(Result::err)
                .map(Err)
                .collect();
        }

        let ready = match self.wait_for_initial_ready(overall_deadline).await {
            Ok(r) => r,
            Err(err) => {
                return synced_docs
                    .into_iter()
                    .map(|res| match res {
                        Ok(_) => Err(err.clone_for_batch()),
                        Err(sync_err) => Err(sync_err),
                    })
                    .collect();
            }
        };
        if self.active_progress_count() > 0 {
            match self
                .wait_for_progress_settle(overall_deadline, Duration::from_millis(250))
                .await
            {
                Ok(ProgressSettle::TimedOut) => {
                    let timeout_err = indexing_timeout("diagnostics", total_budget);
                    return synced_docs
                        .into_iter()
                        .map(|res| match res {
                            Ok(_) => Err(timeout_err.clone_for_batch()),
                            Err(sync_err) => Err(sync_err),
                        })
                        .collect();
                }
                Ok(ProgressSettle::Settled | ProgressSettle::IdleNoActivity) => {}
                Err(err) => {
                    return synced_docs
                        .into_iter()
                        .map(|res| match res {
                            Ok(_) => Err(err.clone_for_batch()),
                            Err(sync_err) => Err(sync_err),
                        })
                        .collect();
                }
            }
        }

        let mut out = Vec::with_capacity(synced_docs.len());
        for item in synced_docs {
            let synced = match item {
                Ok(doc) => doc,
                Err(err) => {
                    out.push(Err(err));
                    continue;
                }
            };
            let now = tokio::time::Instant::now();
            let remaining = overall_deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                out.push(Err(LspError::Timeout {
                    method: "diagnostics (shared batch budget exhausted)".to_string(),
                    timeout_ms: client_ready::timeout_ms(total_budget),
                }));
                continue;
            }
            let file_timeout = remaining.min(per_file_cap);
            let file_deadline = now + file_timeout;
            out.push(
                self.query_synced_diagnostics(
                    &synced,
                    external_generation,
                    ready,
                    file_deadline,
                    file_timeout,
                )
                .await,
            );
        }
        out
    }

    async fn query_synced_diagnostics(
        &self,
        synced: &SyncedDoc,
        external_generation: u64,
        ready: bool,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let workspace = *self.workspace_change.lock();
        let items = self
            .fetch_diagnostics(synced, workspace, ready, deadline, timeout)
            .await?;
        let rev = content_rev(&synced.raw_content);
        if !self.document_is_current(&synced.path, synced.version, &rev)
            || workspace.generation != self.workspace_change.lock().generation
            || !self.external_is_current(external_generation).await
        {
            return Err(LspError::Protocol {
                method: "diagnostics".to_string(),
                message: "source changed during diagnostics query; retry".to_string(),
            });
        }
        let baseline = (items.len() <= 256).then(|| {
            (
                content_rev(&normalize_crlf_cow(&synced.raw_content)),
                items.iter().map(fingerprint).collect(),
            )
        });
        if let Some(doc) = self
            .open_docs
            .lock()
            .get_mut(&super::open_doc_key(&synced.path))
            && doc.uri == synced.uri
            && doc.version == synced.version
            && !doc.sync_pending
        {
            doc.diagnostic_baseline = baseline;
        }
        Ok(items)
    }

    // Called under doc_sync_lock, after all siblings (including later batch
    // targets) are synchronized. clangd can skip unchanged translation units
    // after watched-file events. Rebuild once per invalidation without marking
    // another workspace change. A fresh version excludes pushes in flight.
    pub(super) async fn refresh_clangd_diagnostics(
        &self,
        path: &Path,
        version: &mut i64,
        before_seq: &mut u64,
    ) -> Result<(), LspError> {
        if self.detected.language != LspLanguage::Cpp || self.caps.supports_pull_diagnostics {
            return Ok(());
        }
        let generation = self.workspace_change.lock().generation;
        let key = super::open_doc_key(path);
        let closed = || LspError::Protocol {
            method: "diagnostics".into(),
            message: "document closed during synchronization".into(),
        };
        let uri = {
            let docs = self.open_docs.lock();
            let doc = docs.get(&key).ok_or_else(closed)?;
            // A duplicate request in this batch may have already refreshed it.
            *version = doc.version;
            *before_seq = doc.diagnostics_floor;
            if doc.diagnostics_generation == generation {
                return Ok(());
            }
            doc.uri.clone()
        };
        *version = version.saturating_add(1);
        *before_seq = self.transport.diagnostic_sequence();
        self.transport
            .notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": *version },
                    "contentChanges": [],
                    "wantDiagnostics": true,
                    "forceRebuild": true,
                }),
            )
            .await?;
        let mut docs = self.open_docs.lock();
        let doc = docs.get_mut(&key).ok_or_else(closed)?;
        doc.version = *version;
        doc.diagnostics_floor = *before_seq;
        doc.diagnostics_generation = generation;
        Ok(())
    }

    async fn fetch_diagnostics(
        &self,
        synced: &SyncedDoc,
        workspace: WorkspaceChange,
        ready: bool,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        if self.active_progress_count() > 0 {
            match self
                .wait_for_progress_settle(deadline, Duration::from_millis(250))
                .await?
            {
                ProgressSettle::TimedOut => {
                    return Err(indexing_timeout("diagnostics", timeout));
                }
                ProgressSettle::Settled | ProgressSettle::IdleNoActivity => {}
            }
        }

        if self.caps.supports_pull_diagnostics
            && let Some(pull_diags) = self
                .pull_diagnostics(synced, deadline, timeout, ready)
                .await?
        {
            let push_diags = self
                .collect_fresh_published_diagnostics(synced, workspace.diagnostics_floor, deadline)
                .await;
            return Ok(merge_and_dedup_diagnostics(pull_diags, push_diags));
        }

        let pending = client_ready::wait_for_published_diagnostics(
            &self.transport,
            &self.detected.server_name,
            PublishedDiagWait {
                uri: &synced.uri,
                version: synced.version,
                before_seq: synced.before_seq.max(workspace.diagnostics_floor),
                deadline,
                timeout,
            },
        );
        let published = if self.detected.language == LspLanguage::Python
            && workspace.diagnostics_floor > synced.before_seq
        {
            // Keep the original wait active, including its caller's deadline.
            tokio::pin!(pending);
            tokio::select! {
                biased;
                result = &mut pending => result,
                refresh = self.refresh_python_diagnostics(workspace, deadline) => {
                    refresh?;
                    pending.await
                }
            }
        } else {
            pending.await
        }?;
        Ok(parse_diagnostics_for_file(
            &synced.path,
            &published.raw_items,
            Some(&synced.raw_content),
            self.caps.position_encoding,
        ))
    }

    async fn refresh_python_diagnostics(
        &self,
        workspace: WorkspaceChange,
        deadline: tokio::time::Instant,
    ) -> Result<(), LspError> {
        // Pyright may skip unchanged, unrelated documents. Give its regular
        // config reload or dependency recheck time to publish, then request one
        // fresh workspace pass without modifying any document versions.
        tokio::time::sleep(Duration::from_secs(1)).await;
        if self.active_progress_count() != 0
            && matches!(
                self.wait_for_progress_settle(deadline, Duration::from_millis(250))
                    .await?,
                ProgressSettle::TimedOut
            )
        {
            return Ok(());
        }
        let mut last_refresh = self.python_refresh.lock().await;
        if *last_refresh == workspace.generation
            || self.workspace_change.lock().generation != workspace.generation
            || self.active_progress_count() != 0
        {
            return Ok(());
        }
        self.notify_python_configuration().await?;
        *last_refresh = workspace.generation;
        Ok(())
    }

    pub(super) async fn notify_python_configuration(&self) -> Result<(), LspError> {
        self.transport
            .notify(
                "workspace/didChangeConfiguration",
                json!({ "settings": crate::configuration::workspace_settings(LspLanguage::Python) }),
            )
            .await
    }

    async fn collect_fresh_published_diagnostics(
        &self,
        synced: &SyncedDoc,
        ws_seq: u64,
        deadline: tokio::time::Instant,
    ) -> Vec<LspDiagnostic> {
        let Some(published) = self.transport.get_published_diagnostics(&synced.uri) else {
            return Vec::new();
        };
        if !published_matches_synced_doc(&published, synced) {
            return Vec::new();
        }
        if published.sequence > ws_seq {
            return parse_diagnostics_for_file(
                &synced.path,
                &published.raw_items,
                Some(&synced.raw_content),
                self.caps.position_encoding,
            );
        }
        if published.raw_items.is_empty() {
            return Vec::new();
        }

        // A successful pull can stand on its own. Only the optional push
        // supplement (e.g. rust-analyzer flycheck) gets a short grace period.
        let grace_deadline = (tokio::time::Instant::now() + CROSS_FILE_GRACE).min(deadline);
        let notify = self.transport.diag_notify();
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(latest) = self.transport.get_published_diagnostics(&synced.uri)
                && latest.sequence > ws_seq
                && published_matches_synced_doc(&latest, synced)
            {
                return parse_diagnostics_for_file(
                    &synced.path,
                    &latest.raw_items,
                    Some(&synced.raw_content),
                    self.caps.position_encoding,
                );
            }
            if self.transport.is_dead() || tokio::time::Instant::now() >= grace_deadline {
                break;
            }
            if tokio::time::timeout_at(grace_deadline, notified)
                .await
                .is_err()
            {
                break;
            }
        }

        if let Some(latest) = self
            .transport
            .take_fresh_or_discard_stale_published_diagnostics(&synced.uri, ws_seq)
            && published_matches_synced_doc(&latest, synced)
        {
            return parse_diagnostics_for_file(
                &synced.path,
                &latest.raw_items,
                Some(&synced.raw_content),
                self.caps.position_encoding,
            );
        }
        Vec::new()
    }

    async fn pull_diagnostics(
        &self,
        synced: &SyncedDoc,
        deadline: tokio::time::Instant,
        timeout: Duration,
        ready: bool,
    ) -> Result<Option<Vec<LspDiagnostic>>, LspError> {
        if !ready {
            return Err(indexing_timeout("textDocument/diagnostic", timeout));
        }
        let params = json!({ "textDocument": { "uri": synced.uri } });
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
            if self.active_progress_count() > 0 {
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
                                    &synced.path,
                                    items,
                                    Some(&synced.raw_content),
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
                &synced.path,
                items,
                Some(&synced.raw_content),
                self.caps.position_encoding,
            )));
        }
        Ok(None)
    }
}

fn published_matches_synced_doc(published: &PublishedUriDiagnostics, synced: &SyncedDoc) -> bool {
    published.version.is_none_or(|v| v >= synced.version) && published.sequence > synced.before_seq
}
