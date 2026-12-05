//! Rate-limited MCP `notifications/progress` heartbeat implementation.

use crate::exec::Heartbeat;
use crate::shared::limits::MIN_HEARTBEAT_INTERVAL_MS;
use agyrs_core::mcp_proto::NotificationSink;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

struct HeartbeatState {
    counter: u64,
    last_sent: Option<Instant>,
    stopped: bool,
}

/// Request-scoped progress heartbeat bound to a client-supplied `_meta.progressToken`.
///
/// Enforces a minimum interval of [`MIN_HEARTBEAT_INTERVAL_MS`] (3 seconds) between normal beats,
/// emits strictly increasing `progress` counters starting at `1`, maps canonical execution phases,
/// and permanently silences itself after [`Self::stop`] or request cancellation.
pub struct McpHeartbeat {
    token: Value,
    sink: NotificationSink,
    cancel: CancellationToken,
    min_interval: Duration,
    state: Mutex<HeartbeatState>,
}

impl McpHeartbeat {
    /// Construct a heartbeat if `token` is a valid MCP `ProgressToken` (JSON string or number).
    pub fn from_token(
        token: Option<Value>,
        sink: NotificationSink,
        cancel: CancellationToken,
    ) -> Option<Self> {
        let valid_token = token.filter(|v| v.is_string() || v.is_number())?;
        Some(Self::with_interval(
            valid_token,
            sink,
            cancel,
            Duration::from_millis(MIN_HEARTBEAT_INTERVAL_MS),
        ))
    }

    /// Construct a heartbeat with an explicit minimum interval (useful for deterministic tests).
    pub(crate) fn with_interval(
        token: Value,
        sink: NotificationSink,
        cancel: CancellationToken,
        min_interval: Duration,
    ) -> Self {
        Self {
            token,
            sink,
            cancel,
            min_interval,
            state: Mutex::new(HeartbeatState {
                counter: 0,
                last_sent: None,
                stopped: false,
            }),
        }
    }

    /// Permanently silence this heartbeat so handed-off, completed, or cancelled requests emit no more frames.
    pub fn stop(&self) {
        let mut st = self.state.lock();
        st.stopped = true;
    }

    fn emit(&self, phase: &str, detail: Option<&str>, bypass_interval: bool) {
        if self.cancel.is_cancelled() {
            return;
        }
        let now = Instant::now();
        let next_progress = {
            let mut st = self.state.lock();
            if st.stopped {
                return;
            }
            if !bypass_interval
                && let Some(last) = st.last_sent
                && now.duration_since(last) < self.min_interval
            {
                return;
            }
            st.last_sent = Some(now);
            st.counter = st.counter.saturating_add(1);
            st.counter
        };

        let label = map_phase_label(phase);
        let message = match detail.filter(|d| !d.is_empty()) {
            Some(d) => format!("{label}, {d}"),
            None => label.to_string(),
        };
        let params = json!({
            "progressToken": self.token,
            "progress": next_progress,
            "message": message,
        });
        (self.sink)("notifications/progress", params);
    }
}

impl Heartbeat for McpHeartbeat {
    fn beat(&self, phase: &str, detail: Option<&str>) {
        self.emit(phase, detail, false);
    }

    fn finish(&self, phase: &str, detail: Option<&str>) {
        self.emit(phase, detail, true);
    }
}

impl Drop for McpHeartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

fn map_phase_label(phase: &str) -> &str {
    match phase {
        "queued" => "queued",
        "running" => "running",
        "waiting_ready" => "waiting for a readiness marker",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn accepts_string_and_number_tokens_only() {
        let sink: NotificationSink = Arc::new(|_, _| {});
        let cancel = CancellationToken::new();
        assert!(McpHeartbeat::from_token(None, Arc::clone(&sink), cancel.clone()).is_none());
        assert!(
            McpHeartbeat::from_token(Some(Value::Null), Arc::clone(&sink), cancel.clone())
                .is_none()
        );
        assert!(
            McpHeartbeat::from_token(Some(Value::Bool(true)), Arc::clone(&sink), cancel.clone())
                .is_none()
        );
        assert!(
            McpHeartbeat::from_token(Some(json!({})), Arc::clone(&sink), cancel.clone()).is_none()
        );
        assert!(
            McpHeartbeat::from_token(Some(json!("tok-1")), Arc::clone(&sink), cancel.clone())
                .is_some()
        );
        assert!(McpHeartbeat::from_token(Some(json!(42)), sink, cancel).is_some());
    }

    #[test]
    fn throttles_maps_phases_allows_finish_bypass_and_silences_after_stop() {
        let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_clone = Arc::clone(&sent);
        let sink: NotificationSink = Arc::new(move |method, params| {
            sent_clone.lock().push((method.to_string(), params));
        });
        let cancel = CancellationToken::new();
        let hb = McpHeartbeat::with_interval(json!("p1"), sink, cancel, Duration::from_secs(60));

        hb.beat("queued", None);
        // Immediate second beat is throttled.
        hb.beat("running", Some("ignored"));
        // Finish bypasses throttle interval.
        hb.finish("waiting_ready", Some("elapsed_ms=50"));
        hb.stop();
        hb.finish("running", Some("after stop"));

        let events = sent.lock();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, "notifications/progress");
        assert_eq!(events[0].1["progressToken"], json!("p1"));
        assert_eq!(events[0].1["progress"], json!(1));
        assert_eq!(events[0].1["message"], json!("queued"));

        assert_eq!(events[1].1["progress"], json!(2));
        assert_eq!(
            events[1].1["message"],
            json!("waiting for a readiness marker, elapsed_ms=50")
        );
    }
}
