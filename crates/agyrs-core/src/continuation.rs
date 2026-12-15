use crate::budget::{enforce_char_and_byte_budget, slice_safe_chars, slice_utf8_bytes};
use serde_json::{Value, json};

/// Evidence about the operation, independent of the next transport page.
/// A complete scan may still have more matches than a page can display.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    scan_incomplete: bool,
    results_omitted: bool,
    reasons: Vec<&'static str>,
}

impl Coverage {
    pub fn scan_gap(&mut self, reason: &'static str) {
        self.scan_incomplete = true;
        self.add_reason(reason);
    }

    pub fn omit(&mut self, reason: &'static str) {
        self.results_omitted = true;
        self.add_reason(reason);
    }

    fn add_reason(&mut self, reason: &'static str) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.scan_incomplete |= other.scan_incomplete;
        self.results_omitted |= other.results_omitted;
        for reason in &other.reasons {
            self.add_reason(reason);
        }
    }

    pub fn complete(&self) -> bool {
        self.scan_complete() && !self.results_omitted
    }

    pub fn scan_complete(&self) -> bool {
        !self.scan_incomplete
    }

    pub fn attach(&self, metadata: &mut Value) {
        metadata["scan_complete"] = Value::Bool(!self.scan_incomplete);
        metadata["results_omitted"] = Value::Bool(self.results_omitted);
        metadata["reasons"] = json!(self.reasons);
    }

    pub fn metadata(&self) -> Value {
        let mut metadata = end(self.complete());
        self.attach(&mut metadata);
        metadata
    }
}

/// Omit a suffix at a whole-line boundary so spill reads start at the first
/// unseen row. Never water-fill or reorder an already paginated snapshot.
pub fn preview(full: &str, chars: usize, bytes: usize) -> String {
    if full.len() <= bytes && full.chars().count() <= chars {
        return full.to_owned();
    }
    const NOTE: &str = "\n[partial] ... [truncated: continue in spill]";
    let prefix = slice_utf8_bytes(full, bytes.saturating_sub(NOTE.len()));
    let prefix = slice_safe_chars(prefix, chars.saturating_sub(NOTE.len()));
    match prefix.rsplit_once('\n') {
        Some((lines, _)) => format!("{lines}{NOTE}"),
        None => enforce_char_and_byte_budget(NOTE.trim(), chars, bytes),
    }
}

pub fn page(tool: &str, arguments: Value, remaining: u64) -> Value {
    json!({
        "cursor": {"tool":tool, "arguments":arguments},
        "remaining":remaining,
        "complete":false
    })
}

pub fn end(complete: bool) -> Value {
    json!({"cursor": null, "remaining": complete.then_some(0), "complete":complete})
}

pub fn overhead(metadata: &Value) -> usize {
    metadata.to_string().len() + 24
}

pub fn omit_for_budget(metadata: &mut Value) {
    metadata["complete"] = Value::Bool(false);
    metadata["remaining"] = Value::Null;
    metadata["results_omitted"] = Value::Bool(true);
    if metadata["reasons"].as_array().is_none() {
        metadata["reasons"] = json!([]);
    }
    if let Some(reasons) = metadata["reasons"].as_array_mut()
        && !reasons.iter().any(|reason| reason == "output_budget")
    {
        reasons.push(Value::from("output_budget"));
    }
}
