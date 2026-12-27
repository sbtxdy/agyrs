//! One consistent view of the channel for byte windows and line scans.

use super::{ChannelInner, OutputChannel, StreamEncoding};

/// Snapshot before opening a spill. A verified reader can recover from a previous
/// read error, but cannot extend the page past the captured byte count.
pub(in crate::output) struct ChannelReadState {
    pub total_bytes: u64,
    pub head_bytes: u64,
    pub readable_bytes: u64,
    pub encoding: StreamEncoding,
    pub finished: bool,
    pub head_truncated: bool,
    pub capture_truncated: bool,
    pub spill_error: Option<String>,
}

impl ChannelInner {
    pub(super) fn readable_bytes(&self) -> u64 {
        let mem = self.memory.len() as u64;
        if self.spill_read_error.is_some() || self.spill_write_error.is_some() {
            return mem;
        }
        mem.max(self.spill_bytes_written)
    }

    pub(super) fn spill_error(&self) -> Option<String> {
        match (
            self.spill_write_error.as_deref(),
            self.spill_read_error.as_deref(),
        ) {
            (Some(w), Some(r)) if w != r => Some(format!("{w}; {r}")),
            (Some(w), _) => Some(w.to_string()),
            (None, Some(r)) => Some(r.to_string()),
            (None, None) => None,
        }
    }

    pub(super) fn capture_truncated(&self) -> bool {
        if (self.finished && !self.reached_eof) || self.spill_write_error.is_some() {
            return true;
        }
        if self.spill_path.is_some() || self.spill_bytes_written > 0 {
            self.spill_truncated
        } else {
            !self.spill_opening && self.head_truncated
        }
    }
}

impl OutputChannel {
    /// Metadata-only streams never open a reader. A settled summary can request a
    /// spill probe first so a missing file or a successful recovery stays visible.
    pub(crate) fn read_stats(&self, probe: bool) -> (u64, u64, Option<String>, bool) {
        let probed = (probe && self.spill_path().is_some()).then(|| self.probe_readable_bytes());
        let state = self.read_state(None);
        let (readable, error) = match probed {
            Some(Err(error)) => (state.head_bytes, Some(error)),
            Some(Ok(len)) => (len, state.spill_error),
            None => (state.readable_bytes, state.spill_error),
        };
        let truncated = state.capture_truncated || error.is_some();
        (state.total_bytes, readable, error, truncated)
    }

    pub(in crate::output) fn read_state(
        &self,
        encoding: Option<StreamEncoding>,
    ) -> ChannelReadState {
        let inner = self.lock();
        ChannelReadState {
            total_bytes: inner.total_bytes,
            head_bytes: inner.memory.len() as u64,
            readable_bytes: inner.readable_bytes(),
            encoding: inner.resolve_encoding(encoding.unwrap_or(self.shared.encoding)),
            finished: inner.finished,
            head_truncated: inner.head_truncated,
            capture_truncated: inner.capture_truncated(),
            spill_error: inner.spill_error(),
        }
    }
}
