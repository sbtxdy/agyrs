use super::{Entry, SliceError};
use crate::slices::coverage::Delivery;
use crate::slices::request::ReadSlice;
use crate::slices::window::Window;
use agyrs_core::{budget::slice_safe_chars, continuation, rev::content_rev};
use serde_json::{Value, json};

#[derive(Clone, Copy, Default)]
pub(in crate::slices) struct Scope<'a> {
    pub cwd: &'a str,
    pub explicit_cwd: bool,
    pub encoding: Option<&'a str>,
    pub session_id: Option<&'a str>,
}

impl Scope<'_> {
    pub fn arguments(self, slices: Value) -> Value {
        let mut args = json!({"cwd":self.cwd, "slices":slices});
        if let Some(label) = self.encoding {
            args["encoding"] = json!(label);
        }
        if let Some(session) = self.session_id {
            args["session_id"] = json!(session);
        }
        args
    }
}

/// Recompute diagnostics on replay instead of accepting arbitrary text in a cursor.
pub(in crate::slices) struct PageError<'a> {
    pub order: usize,
    pub text: String,
    slice: &'a ReadSlice,
    start_char: usize,
    rev: String,
}

impl<'a> PageError<'a> {
    pub fn new(err: SliceError, slice: &'a ReadSlice) -> Result<Self, String> {
        let mut text = format!(
            "[slices[{}]] == {} ==\nERROR: {}",
            slice.input_index, err.display, err.message
        );
        let rev = content_rev(&text);
        let mut start_char = 0;
        if let Some(cursor) = &slice.error_cursor {
            start_char = cursor.start_char;
            let skip = slice_safe_chars(&text, start_char).len();
            if cursor.rev != rev || skip == text.len() {
                return Err(format!(
                    "{}: stale cursor: diagnostic changed or offset outside error",
                    err.display
                ));
            }
            text.drain(..skip);
        }
        Ok(Self {
            order: err.order,
            text,
            slice,
            start_char,
            rev,
        })
    }
}

struct PendingItem {
    // Internal order is unique even when multiple names came from the same symbols[].
    order: usize,
    input: usize,
    slice: Value,
    remaining: u64,
    // Only progress made on this page counts, not a replay's incoming offset.
    started: bool,
}

#[derive(Default)]
pub(super) struct PendingPage(Vec<PendingItem>);

impl PendingPage {
    /// `line` and `chars` apply only to the first entry. Zero means its current start.
    pub fn new(entries: &[Entry<'_>], line: usize, chars: usize) -> Self {
        let mut items = Vec::with_capacity(entries.len());
        for (index, &entry) in entries.iter().enumerate() {
            let advanced = if index == 0 { chars } else { 0 };
            let mut started = advanced > 0;
            let (input, slice, remaining) = match entry {
                Entry::Slice(file, window, input, _) => {
                    if window.unchanged {
                        continue;
                    }
                    let start = if index == 0 {
                        line.max(window.start)
                    } else {
                        window.start
                    };
                    if file.lines > 0 && start > window.end {
                        continue;
                    }
                    started |= start > window.start;
                    let path = file
                        .encoded_source
                        .as_ref()
                        .map_or(&file.display, |(path, _)| path);
                    let mut slice = json!({"path":path,"expected_rev":file.rev});
                    if file.lines > 0 {
                        slice["start_line"] = json!(start);
                        slice["end_line"] = json!(window.end);
                    }
                    let offset = if start == window.start {
                        window.start_char.unwrap_or(0)
                    } else {
                        0
                    };
                    if offset + advanced > 0 {
                        slice["start_char"] = json!(offset + advanced);
                    }
                    (input, slice, window.end.saturating_sub(start) as u64 + 1)
                }
                Entry::Error(error) => {
                    let slice = error
                        .slice
                        .error_arguments(&error.rev, error.start_char + advanced);
                    (error.slice.input_index, slice, 1)
                }
            };
            items.push(PendingItem {
                order: entry.order(),
                input,
                slice,
                remaining,
                started,
            });
        }
        Self(items)
    }

    pub fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    fn arguments(&self, scope: Scope<'_>) -> Value {
        scope.arguments(Value::Array(
            self.0.iter().map(|item| item.slice.clone()).collect(),
        ))
    }

    pub fn hint(&self, scope: Scope<'_>) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        if let [item] = self.0.as_slice()
            && !scope.explicit_cwd
            && scope.encoding.is_none()
            && scope.session_id.is_none()
            && item.slice.get("error_cursor").is_none()
        {
            return format!("[resume slice: {}]", item.slice);
        }
        format!("[resume request: {}]", self.arguments(scope))
    }

    pub fn compact_hint(&self, scope: Scope<'_>) -> String {
        let Some(item) = self.0.first() else {
            return String::new();
        };
        let slice = &item.slice;
        let mut hint = if slice.get("error_cursor").is_some() {
            format!(
                "[slices[{}]: error; start_char={}",
                item.input,
                slice["start_char"].as_u64().unwrap_or_default()
            )
        } else if let Some(start) = slice.get("start_line") {
            let mut hint = format!("[slices[{}]: L{start}-L{}", item.input, slice["end_line"]);
            if let Some(offset) = slice.get("start_char") {
                hint.push_str(&format!("; start_char={offset}"));
            }
            hint
        } else {
            format!("[slices[{}]: empty file", item.input)
        };
        if let Some(label) = scope.encoding {
            hint.push_str(&format!("; top-level encoding={label}"));
        }
        if self.len() > 1 {
            hint.push_str(&format!("; +{} more", self.len() - 1));
        }
        hint.push(']');
        if scope.session_id.is_some() || scope.explicit_cwd {
            hint.push_str(" [resume: cursor.arguments]");
        }
        hint
    }
}

pub(in crate::slices) struct Page {
    pub text: String,
    pub(super) pending: PendingPage,
    pub progressed: bool,
}

impl Page {
    pub(super) fn new(text: String, pending: PendingPage) -> Self {
        Self {
            text,
            pending,
            progressed: true,
        }
    }

    pub fn partial(&self) -> bool {
        !self.progressed || !self.pending.0.is_empty()
    }

    pub fn observed(&self, order: usize) -> bool {
        self.progressed
            && self
                .pending
                .0
                .iter()
                .all(|item| item.order != order || item.started)
    }

    /// The final pending cursor is authoritative after wire refitting, fair
    /// allocation and spill previews. A suffix alone never proves a full row.
    pub fn record_window(&self, window: &Window, delivery: &mut Delivery) {
        let pending = self
            .pending
            .0
            .iter()
            .find(|item| item.order == window.order);
        let next_line = pending
            .and_then(|item| item.slice["start_line"].as_u64())
            .map_or(window.end + 1, |line| line as usize);
        let offset = window.start_char.unwrap_or(0);
        if let Some(next) = pending.and_then(|item| item.slice["start_char"].as_u64()) {
            delivery.fragment(next_line, offset, Some(next as usize));
        } else if offset > 0 && next_line > window.start {
            delivery.fragment(window.start, offset, None);
        }
        let start = window.start + usize::from(offset > 0);
        if start < next_line {
            delivery.ranges.push((start, next_line - 1));
        }
    }

    pub fn metadata(&self, scope: Scope<'_>) -> Value {
        if !self.progressed || self.pending.0.is_empty() {
            return continuation::end(self.progressed);
        }
        let remaining = self.pending.0.iter().map(|item| item.remaining).sum();
        continuation::page("read_slices", self.pending.arguments(scope), remaining)
    }
}
