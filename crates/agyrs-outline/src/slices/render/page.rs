use super::{Entry, LocKind, Location};
use serde_json::{Value, json};

pub(in crate::slices) struct Page {
    pub text: String,
    pub pending: Vec<Value>,
}

impl Page {
    pub(super) fn resume(
        text: String,
        entries: &[Entry<'_>],
        first: usize,
        line: usize,
        chars: usize,
    ) -> Self {
        let mut pending = Vec::new();
        for (index, entry) in entries.iter().enumerate().skip(first) {
            let Entry::Slice(file, window, _, _) = entry else {
                continue;
            };
            let start = if index == first {
                line.max(window.start)
            } else {
                window.start
            };
            if start > window.end {
                continue;
            }
            let mut range = json!({
                "path":file.display, "expected_rev":file.rev,
                "start_line":start, "end_line":window.end
            });
            if start == window.start {
                let offset = window.start_char + if index == first { chars } else { 0 };
                if offset > 0 {
                    range["start_char"] = json!(offset);
                }
            }
            pending.push(range);
        }
        Self { text, pending }
    }

    pub(super) fn at_boundary(text: String, entries: &[Entry<'_>], loc: Location<'_>) -> Self {
        let line = match loc.kind {
            LocKind::SliceMid { line, .. } | LocKind::SliceOmitted { line, .. } => line,
            _ => 0,
        };
        Self::resume(text, entries, loc.entry_idx, line, 0)
    }

    pub fn metadata(
        &self,
        encoding: Option<&str>,
        session_id: Option<&str>,
        truncated: bool,
    ) -> Value {
        if self.pending.is_empty() {
            return agyrs_core::continuation::end(!truncated);
        }
        let mut args = json!({"slices": self.pending});
        if let Some(label) = encoding {
            args["encoding"] = json!(label);
        }
        if let Some(session) = session_id {
            args["session_id"] = json!(session);
        }
        let remaining = self
            .pending
            .iter()
            .map(|slice| {
                slice["end_line"].as_u64().unwrap_or_default() + 1
                    - slice["start_line"].as_u64().unwrap_or_default()
            })
            .sum();
        agyrs_core::continuation::page("read_slices", args, remaining)
    }
}
