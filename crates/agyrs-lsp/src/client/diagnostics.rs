use super::{LspClient, RECENT_WORKSPACE_CHANGE_WINDOW, SyncedDoc};
use crate::client_ready::{self, ProgressSettle, PublishedDiagWait, indexing_timeout};
use crate::diag_parse::{merge_and_dedup_diagnostics, parse_diagnostics_for_file};
use crate::transport::PublishedUriDiagnostics;
use crate::types::{LspDiagnostic, LspError};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

impl LspClient {
    pub async fn diagnostics(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (synced, others_changed) = self.sync_target_and_other_open_docs(path).await?;
        let ready = self.wait_for_initial_ready(deadline).await?;
        self.query_synced_diagnostics(&synced, others_changed, ready, deadline, timeout)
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
        let (synced_docs, others_changed, any_existing_mutated) =
            self.sync_batch_open_docs(paths).await;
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

        let workspace_mutated = others_changed || any_existing_mutated;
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
                    workspace_mutated,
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
        workspace_mutated: bool,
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

        let recent_ws_change_seq = if !synced.target_changed {
            let mark = *self.last_workspace_change.lock();
            mark.and_then(|m| {
                (workspace_mutated || m.at.elapsed() <= RECENT_WORKSPACE_CHANGE_WINDOW)
                    .then_some(m.diag_seq)
            })
        } else {
            None
        };

        if self.caps.supports_pull_diagnostics
            && let Some(pull_diags) = self
                .pull_diagnostics(synced, deadline, timeout, ready)
                .await?
        {
            let push_diags = self
                .collect_fresh_published_diagnostics(synced, recent_ws_change_seq, deadline)
                .await;
            return Ok(merge_and_dedup_diagnostics(pull_diags, push_diags));
        }

        let published = client_ready::wait_for_published_diagnostics(
            &self.transport,
            &self.detected.server_name,
            PublishedDiagWait {
                uri: &synced.uri,
                version: synced.version,
                before_seq: synced.before_seq,
                recent_ws_change_seq,
                deadline,
                timeout,
            },
        )
        .await?;
        Ok(parse_diagnostics_for_file(
            &synced.path,
            &published.raw_items,
            Some(&synced.raw_content),
            self.caps.position_encoding,
        ))
    }

    async fn collect_fresh_published_diagnostics(
        &self,
        synced: &SyncedDoc,
        recent_ws_change_seq: Option<u64>,
        deadline: tokio::time::Instant,
    ) -> Vec<LspDiagnostic> {
        let Some(published) = self.transport.get_published_diagnostics(&synced.uri) else {
            return Vec::new();
        };
        if !published_matches_synced_doc(&published, synced) {
            return Vec::new();
        }
        let Some(ws_seq) = recent_ws_change_seq else {
            return parse_diagnostics_for_file(
                &synced.path,
                &published.raw_items,
                Some(&synced.raw_content),
                self.caps.position_encoding,
            );
        };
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

        let grace_deadline =
            (tokio::time::Instant::now() + client_ready::CROSS_FILE_GRACE).min(deadline);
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
    let version_ok = published.version.is_none_or(|v| v >= synced.version);
    let seq_ok = published.version.is_some() || published.sequence > synced.before_seq;
    version_ok && seq_ok
}
