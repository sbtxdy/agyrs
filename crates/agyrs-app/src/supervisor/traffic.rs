//! Host and worker JSON-RPC frame routing, reverse-RPC remapping, and passive drift checks.

use super::control::ReloadOutcome;
use super::protocol::{
    compute_tools_digest, ensure_list_changed_capability, inspect_host_frame, jsonrpc_error_frame,
    prune_queued_request, request_id_to_value,
};
use super::proxy::{ProxyCtx, ProxyState, reply_reload_waiters};
use super::reload_flow::DEFER_RECHECK_INTERVAL;
use agyrs_core::mcp_proto::RequestIdKey;
use serde_json::Value;
use std::io;
use std::sync::Arc;
use tokio::io::AsyncWrite;
use tokio::time::{Duration, Instant};

const MAX_PENDING_HOST_QUEUE: usize = 128;
#[cfg(not(test))]
const DRIFT_STAT_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(test)]
pub(super) const DRIFT_STAT_INTERVAL: Duration = Duration::from_millis(50);

impl<W: AsyncWrite + Unpin> ProxyCtx<W> {
    pub(super) async fn handle_host_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let is_first = std::mem::replace(&mut self.first_host_frame, false);
        let Some(plan) = inspect_host_frame(
            bytes,
            is_first,
            &mut self.bootstrap,
            &mut self.outbound_worker_reqs,
            self.active.generation,
        ) else {
            return Ok(());
        };

        if plan.roots_list_changed {
            self.last_workspace_roots.clear();
            self.last_active_roots.clear();
            self.last_session_default_root = None;
            self.last_ambiguous_session_roots.clear();
            self.last_checkpoint_sessions.clear();
        }

        let mut worker_dead = false;
        for raw in plan.immediate_to_active {
            if !matches!(self.state, ProxyState::Swapping)
                && self.send_to_active_worker(raw).await.is_err()
            {
                worker_dead = true;
                break;
            }
        }
        let mut cancelled_in_flight = false;
        for (cancel_key, cancel_json) in plan.cancellations {
            let pruned = cancel_key
                .as_ref()
                .is_some_and(|k| prune_queued_request(&mut self.pending_host_queue, k));
            if !pruned {
                if let Some(ref k) = cancel_key {
                    if !self.reply_on_cancel_reqs.contains(k) {
                        cancelled_in_flight |= self.in_flight_client_reqs.remove(k);
                    }
                    self.pending_init_reqs.remove(k);
                    self.pending_tools_list_reqs.remove(k);
                }
                if !worker_dead
                    && !matches!(self.state, ProxyState::Swapping)
                    && self.send_to_active_worker(cancel_json).await.is_err()
                {
                    worker_dead = true;
                }
            }
        }
        if worker_dead {
            self.recover_unexpected_worker_exit().await?;
            cancelled_in_flight = false;
        }

        if let Some(frame) = plan.forward_or_queue {
            if self.state.is_queuing() {
                if self.pending_host_queue.len() >= MAX_PENDING_HOST_QUEUE {
                    if matches!(self.state, ProxyState::Draining { .. }) {
                        let prev = std::mem::replace(&mut self.state, ProxyState::Running);
                        let old_pid = self.active.pid;
                        let fg = self.in_flight_client_reqs.len() as u64;
                        let (started_at, expected_sha256, force, waiters) = match prev {
                            ProxyState::Draining {
                                started_at,
                                expected_sha256,
                                force,
                                waiters,
                                ..
                            } => (Some(started_at), expected_sha256, force, waiters),
                            _ => (None, None, false, Vec::new()),
                        };
                        self.state = ProxyState::ReloadDeferred {
                            expected_sha256,
                            force,
                            next_probe_at: Instant::now() + DEFER_RECHECK_INTERVAL,
                        };
                        if self.try_flush_queued_to_active().await {
                            if let Some(started) = started_at {
                                reply_reload_waiters(
                                    waiters,
                                    ReloadOutcome::deferred(
                                        old_pid,
                                        self.last_active_jobs.unwrap_or(0),
                                        fg,
                                        started.elapsed().as_millis() as u64,
                                    ),
                                );
                            }
                            self.send_queued_frame(frame).await?;
                        } else {
                            if let Some(started) = started_at {
                                reply_reload_waiters(
                                    waiters,
                                    ReloadOutcome::failed(
                                        old_pid,
                                        fg,
                                        started.elapsed().as_millis() as u64,
                                        "worker exited unexpectedly while flushing deferred requests",
                                    ),
                                );
                            }
                            self.state = ProxyState::Running;
                            self.pending_host_queue.push_back(frame);
                            self.recover_unexpected_worker_exit().await?;
                        }
                    } else {
                        for k in &frame.req_keys {
                            let err = jsonrpc_error_frame(
                                &request_id_to_value(k),
                                -32000,
                                "Server busy hot-reloading; retry request.",
                            );
                            self.send_to_host(err).await?;
                        }
                    }
                } else {
                    self.pending_host_queue.push_back(frame);
                }
            } else {
                self.send_queued_frame(frame).await?;
            }
        }

        if cancelled_in_flight {
            self.maybe_advance_idle_reload().await?;
        }
        if matches!(self.state, ProxyState::Running)
            && self.in_flight_client_reqs.is_empty()
            && self.pending_host_queue.is_empty()
        {
            self.maybe_passive_drift_check().await?;
        }
        Ok(())
    }

    async fn maybe_passive_drift_check(&mut self) -> io::Result<()> {
        if self.last_drift_check.elapsed() < DRIFT_STAT_INTERVAL {
            return Ok(());
        }
        self.last_drift_check = Instant::now();
        let Some(disk_stamp) = self.spawner.disk_stamp() else {
            return Ok(());
        };
        if self.active.file_stamp == Some(disk_stamp) {
            return Ok(());
        }
        let spawner = Arc::clone(&self.spawner);
        let disk_sha = tokio::task::spawn_blocking(move || spawner.disk_sha256())
            .await
            .ok()
            .flatten();
        let Some(new_sha) = disk_sha else {
            return Ok(());
        };
        if self.active.sha256.as_deref() != Some(new_sha.as_str()) {
            self.initiate_reload(None, false, Vec::new()).await?;
        } else {
            self.active.file_stamp = Some(disk_stamp);
        }
        Ok(())
    }

    pub(super) async fn handle_worker_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let raw_str = String::from_utf8_lossy(bytes).trim().to_string();
        let Ok(mut parsed) = serde_json::from_slice::<Value>(bytes) else {
            return self.send_to_host(raw_str).await;
        };

        if let Some(obj) = parsed.as_object()
            && !obj.contains_key("method")
            && let Some(id_str) = obj.get("id").and_then(Value::as_str)
            && id_str.starts_with("__agyrs_sup_")
        {
            return self.handle_internal_worker_reply(id_str, obj).await;
        }

        if let Some(obj) = parsed.as_object_mut()
            && obj.contains_key("method")
            && obj.contains_key("id")
        {
            let orig_id = obj.get("id").cloned().unwrap_or(Value::Null);
            self.outbound_seq = self.outbound_seq.wrapping_add(1);
            let remapped = format!("__agyrs_w{}_{}", self.active.generation, self.outbound_seq);
            if self.outbound_worker_reqs.len() >= 512 {
                self.outbound_worker_reqs.clear();
            }
            self.outbound_worker_reqs
                .insert(remapped.clone(), (self.active.generation, orig_id));
            obj.insert("id".to_string(), Value::String(remapped));
            return self.send_to_host(parsed.to_string()).await;
        }

        let mut rewrote = false;
        match &mut parsed {
            Value::Array(items) => {
                for item in items {
                    if self.process_worker_response_item(item) {
                        rewrote = true;
                    }
                }
            }
            single => {
                if self.process_worker_response_item(single) {
                    rewrote = true;
                }
            }
        }

        let outbound_json = if rewrote { parsed.to_string() } else { raw_str };
        self.send_to_host(outbound_json).await?;

        if self.active.stdin.is_none() {
            return Ok(());
        }
        self.maybe_advance_idle_reload().await?;
        if matches!(self.state, ProxyState::Running)
            && self.in_flight_client_reqs.is_empty()
            && self.pending_host_queue.is_empty()
        {
            self.maybe_passive_drift_check().await?;
        }
        Ok(())
    }

    fn process_worker_response_item(&mut self, item: &mut Value) -> bool {
        let Some(obj) = item.as_object_mut() else {
            return false;
        };
        if obj.contains_key("method") {
            return false;
        }
        let Some(id_val) = obj.get("id") else {
            return false;
        };
        let Some(key) = RequestIdKey::from_value(id_val) else {
            return false;
        };
        self.in_flight_client_reqs.remove(&key);
        self.reply_on_cancel_reqs.remove(&key);

        let mut rewrote = false;
        if self.pending_init_reqs.remove(&key) && ensure_list_changed_capability(obj) {
            rewrote = true;
        }
        if self.pending_tools_list_reqs.remove(&key)
            && let Some(digest) =
                compute_tools_digest(obj.get("result").and_then(|r| r.get("tools")))
        {
            self.bootstrap.tools_digest = Some(digest);
        }
        rewrote
    }
}
