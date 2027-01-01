//! Unified JSON presentation pipeline (Tier 0 SSOT): compact field trimming, healthy `doctor`
//! projection, `previewOverlap` deduplication, unselected-stream cursor pruning, canonical
//! outcome/batch/diagnostic key ordering, and exact serialized compact screen-budget sizing
//! for the negotiated host budget.

use crate::shared::limits::{DEFAULT_TIMEOUT_MS, minimum_receipt_bytes};
use serde_json::{Map, Value, json};

const OPTIONAL_ZERO_DIAGNOSTICS: &[&str] = &[
    "stdout",
    "stderr",
    "stdout_spill_path",
    "stderr_spill_path",
    "spill_bytes",
    "spill_truncated",
    "truncated",
    "kill_failed",
    "killed_by",
    "timed_out",
    "queued_ms",
    "ended_at",
    "log_path",
    "stdout_log_path",
    "stderr_log_path",
    "log_truncated",
    "stdout_log_truncated",
    "stderr_log_truncated",
];

const OUTCOME_PRIORITY_KEYS: &[&str] = &[
    "exit_code",
    "error_code",
    "status_known",
    "status",
    "wait_reason",
    "still_running",
    "timed_out",
    "kill_failed",
    "audit_id",
    "hint",
    "read_hint",
    "job_id",
    "log_id",
];

const OUTCOME_TRAILING_KEYS: &[&str] = &[
    "match",
    "verify_summary",
    "digest",
    "omitted",
    "stderr",
    "warnings",
    "command",
    "stdout",
    "stdout_tail",
    "stderr_tail",
];

const HOST_DOCTOR_PRIORITY_KEYS: &[&str] = &[
    "probe_exit_code",
    "server",
    "which",
    "windows",
    "candidates",
];
const DIAGNOSTIC_LEADING_KEYS: &[&str] = &["ok", "error_code", "hint"];
const DIAGNOSTIC_TRAILING_PRIORITY_KEYS: &[&str] =
    &["warnings", "port", "excluded", "port_listeners"];

/// Options configuring the unified presentation pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentOptions {
    pub compact: bool,
    pub omit_unselected_cursors: bool,
    /// Optional single selected stream (`"stdout"` or `"stderr"`) for compact terminal reads.
    pub selected_stream: Option<&'static str>,
}

impl PresentOptions {
    pub const fn new(
        compact: bool,
        omit_unselected_cursors: bool,
        selected_stream: Option<&'static str>,
    ) -> Self {
        Self {
            compact,
            omit_unselected_cursors,
            selected_stream,
        }
    }

    pub const fn compact_screen(omit_unselected_cursors: bool) -> Self {
        Self {
            compact: true,
            omit_unselected_cursors,
            selected_stream: None,
        }
    }
}

fn is_empty_or_false(v: &Value) -> bool {
    matches!(v, Value::Null | Value::Bool(false))
        || v.as_str().is_some_and(str::is_empty)
        || v.as_i64() == Some(0)
        || v.as_u64() == Some(0)
}

fn bool_at(map: &Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

fn no_error(map: &Map<String, Value>) -> bool {
    map.get("error").is_none_or(Value::is_null)
}

fn remove_object_if(
    map: &mut Map<String, Value>,
    key: &str,
    pred: impl FnOnce(&Map<String, Value>) -> bool,
) {
    if map.get(key).and_then(Value::as_object).is_some_and(pred) {
        map.shift_remove(key);
    }
}

fn has_any_key(map: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|&k| map.contains_key(k))
}

fn is_host_doctor_map(map: &Map<String, Value>) -> bool {
    has_any_key(
        map,
        &[
            "candidates",
            "search_path",
            "native_tools",
            "available_tools",
            "bash_path",
            "windows",
            "which",
        ],
    )
}

fn is_settled_handle(map: &Map<String, Value>) -> bool {
    has_any_key(map, &["job_id", "log_id"])
        && bool_at(map, "status_known") != Some(false)
        && bool_at(map, "still_running") != Some(true)
}

fn prune_stream_cursors(
    map: &mut Map<String, Value>,
    stream: &str,
    next_key: &str,
    require_full_read: bool,
) {
    let bytes_key = format!("{stream}_bytes");
    let Some(total) = map.get(&bytes_key).and_then(Value::as_u64) else {
        return;
    };
    let readable_key = format!("{stream}_readable_bytes");
    let off_key = format!("{stream}_offset");
    let readable = map.get(&readable_key).and_then(Value::as_u64);
    let log_trunc = bool_at(map, &format!("{stream}_log_truncated")) == Some(true);
    let sel_trunc = map
        .get("selection_truncated")
        .and_then(Value::as_object)
        .and_then(|sel| bool_at(sel, stream))
        == Some(true);
    let range_ok = if require_full_read {
        map.get(&off_key).and_then(Value::as_u64) == Some(0)
            && map.get(next_key).and_then(Value::as_u64) == Some(total)
    } else {
        total == 0
    };
    if readable == Some(total) && !log_trunc && !sel_trunc && range_ok {
        for key in [off_key.as_str(), next_key, &bytes_key, &readable_key] {
            map.shift_remove(key);
        }
    }
}

fn reorder_map(
    mut map: Map<String, Value>,
    leading: &[&str],
    trailing: &[&str],
) -> Map<String, Value> {
    let mut ordered = Map::with_capacity(map.len());
    for &key in leading {
        if let Some(v) = map.shift_remove(key) {
            ordered.insert(key.to_string(), v);
        }
    }
    let tail: Vec<_> = trailing
        .iter()
        .filter_map(|&k| map.shift_remove(k).map(|v| (k.to_string(), v)))
        .collect();
    ordered.extend(map);
    ordered.extend(tail);
    ordered
}

/// Remove inactive diagnostics and redundant defaults from an execution/job/diagnostic JSON object.
pub fn compact_object(
    mut map: Map<String, Value>,
    omit_unselected_cursors: bool,
) -> Map<String, Value> {
    for &key in OPTIONAL_ZERO_DIAGNOSTICS {
        if map.get(key).is_some_and(is_empty_or_false) {
            map.shift_remove(key);
        }
    }
    let dup_log = map
        .get("log_path")
        .and_then(Value::as_str)
        .is_some_and(|lp| {
            map.get("stdout_log_path").and_then(Value::as_str) == Some(lp)
                || map.get("stderr_log_path").and_then(Value::as_str) == Some(lp)
        });
    if dup_log {
        map.shift_remove("log_path");
    }

    let clean_fg = map
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_some_and(|c| c >= 0)
        && bool_at(&map, "still_running") == Some(false)
        && !has_any_key(
            &map,
            &[
                "job_id",
                "status",
                "error_code",
                "timed_out",
                "killed_by",
                "kill_failed",
            ],
        );
    if clean_fg {
        map.shift_remove("still_running");
        if map.get("timeout_ms").and_then(Value::as_u64) == Some(DEFAULT_TIMEOUT_MS)
            && !map.contains_key("warnings")
        {
            map.shift_remove("timeout_ms");
        }
    }

    if map.contains_key("job_id") && map.contains_key("status") {
        if bool_at(&map, "still_running") == Some(false) {
            map.shift_remove("still_running");
        }
        if map.get("status").and_then(Value::as_str) == Some("running")
            && !map.contains_key("mode")
            && map.contains_key("started_at")
        {
            map.shift_remove("command");
        }
    }

    if omit_unselected_cursors && is_settled_handle(&map) {
        for (stream, next_key) in [("stdout", "next_offset"), ("stderr", "next_stderr_offset")] {
            prune_stream_cursors(&mut map, stream, next_key, true);
        }
    }

    map
}

/// Compact a healthy `doctor` JSON payload:
/// omits verbose healthy sub-objects while preserving anomalies and failed reports verbatim.
pub fn compact_doctor_json(val: Value) -> Value {
    let Value::Object(mut map) = val else {
        return val;
    };
    if bool_at(&map, "ok") != Some(true) || !is_host_doctor_map(&map) {
        return Value::Object(map);
    }

    map.shift_remove("search_path");
    map.shift_remove("native_tools");

    if bool_at(&map, "incomplete") != Some(true) {
        map.shift_remove("candidates");
        map.shift_remove("incomplete");
    } else if let Some(Value::Array(items)) = map.get_mut("candidates") {
        items.retain(|cand| {
            cand.get("resolved").is_some_and(|v| !v.is_null())
                || cand.get("incomplete").and_then(Value::as_bool) == Some(true)
        });
    }

    if map.get("probe_exit_code").and_then(Value::as_i64) == Some(0) {
        map.shift_remove("probe_exit_code");
    }
    if map
        .get("scrubbed_credentials")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        map.shift_remove("scrubbed_credentials");
    }

    remove_object_if(&mut map, "audit_directory", |dir| {
        bool_at(dir, "writable") == Some(true) && no_error(dir)
    });
    remove_object_if(&mut map, "home_encoding", |home| {
        bool_at(home, "directory_exists") == Some(true)
            && bool_at(home, "matches_userprofile") != Some(false)
    });
    remove_object_if(&mut map, "windows", |win| {
        no_error(win)
            && win
                .get("job_object")
                .and_then(Value::as_object)
                .is_some_and(|job| bool_at(job, "ok") == Some(true) && no_error(job))
            && win
                .get("long_paths_enabled")
                .is_none_or(|v| v.as_bool() == Some(true))
    });

    Value::Object(map)
}

fn omit_empty_unselected_stream(map: &mut Map<String, Value>, selected_stream: Option<&str>) {
    if !is_settled_handle(map) {
        return;
    }
    let Some((unselected, next_key, selected_offset_key)) = (match selected_stream {
        Some("stdout") => Some(("stderr", "next_stderr_offset", "stdout_offset")),
        Some("stderr") => Some(("stdout", "next_offset", "stderr_offset")),
        _ => None,
    }) else {
        return;
    };
    if map.contains_key(selected_offset_key) {
        prune_stream_cursors(map, unselected, next_key, false);
    }
}

/// Remove `previewOverlap` metadata from `map`, and when `compact` is `true`, strip any
/// duplicated tail range from `stdout`/`stderr` previews.
pub fn apply_preview_overlap(map: &mut Map<String, Value>, compact: bool) {
    if let Some(Value::Object(overlaps)) = map.shift_remove("previewOverlap")
        && compact
    {
        for (stream, range) in overlaps {
            if let Some(arr) = range.as_array()
                && arr.len() == 2
                && let (Some(from), Some(to)) = (arr[0].as_u64(), arr[1].as_u64())
                && let Some(Value::String(existing)) = map.get(&stream).cloned()
            {
                let f = from as usize;
                let t = to as usize;
                if f <= t
                    && t <= existing.len()
                    && existing.is_char_boundary(f)
                    && existing.is_char_boundary(t)
                {
                    let trimmed = format!("{}{}", &existing[..f], &existing[t..]);
                    if trimmed.is_empty() {
                        map.shift_remove(&stream);
                    } else {
                        map.insert(stream, Value::String(trimmed));
                    }
                }
            }
        }
    }
}

/// Order outcome keys ahead of long text bodies (`stderr` ahead of `stdout`) so compact
/// screen clipping never hides exit status, errors, hints or recovery handles.
pub fn order_outcome_object(map: Map<String, Value>) -> Map<String, Value> {
    if !has_any_key(&map, &["exit_code", "job_id", "log_id"]) {
        return map;
    }
    reorder_map(map, OUTCOME_PRIORITY_KEYS, OUTCOME_TRAILING_KEYS)
}

fn order_match_object(val: &mut Value) {
    if let Some(slot) = val.as_object_mut().and_then(|m| m.get_mut("match"))
        && slot.is_object()
        && let Value::Object(match_obj) = std::mem::take(slot)
    {
        *slot = Value::Object(reorder_map(match_obj, &[], &["text", "line"]));
    }
}

fn order_batch_and_diagnostic_keys(val: Value) -> Value {
    let Value::Object(mut map) = val else {
        return val;
    };
    if let Some(nested) = map.get_mut("result") {
        *nested = order_batch_and_diagnostic_keys(std::mem::take(nested));
    }
    if map.get("results").and_then(Value::as_array).is_some() {
        return Value::Object(map);
    }
    if has_any_key(&map, &["exit_code", "job_id", "log_id"]) {
        return Value::Object(map);
    }
    if map.contains_key("ok") || map.contains_key("error_code") {
        let mut leading = DIAGNOSTIC_LEADING_KEYS.to_vec();
        if is_host_doctor_map(&map) {
            leading.extend_from_slice(HOST_DOCTOR_PRIORITY_KEYS);
        }
        leading.extend_from_slice(DIAGNOSTIC_TRAILING_PRIORITY_KEYS);
        return Value::Object(reorder_map(map, &leading, &[]));
    }
    Value::Object(map)
}

fn present_core(val: Value, compact: bool, omit_unselected_cursors: bool) -> Value {
    let Value::Object(mut map) = val else {
        return val;
    };

    if compact {
        map = compact_object(map, omit_unselected_cursors);
    }
    apply_preview_overlap(&mut map, compact);

    if let Some(nested) = map.get_mut("result") {
        *nested = present_core(std::mem::take(nested), compact, false);
    }
    if let Some(Value::Array(items)) = map.get_mut("results") {
        for item in items.iter_mut() {
            *item = present_core(std::mem::take(item), compact, false);
        }
    }
    if compact && let Some(Value::Array(jobs)) = map.get_mut("jobs") {
        for item in jobs.iter_mut() {
            if item.is_object()
                && let Value::Object(obj) = std::mem::take(item)
            {
                *item = Value::Object(compact_object(obj, false));
            }
        }
    }

    Value::Object(order_outcome_object(map))
}

/// Unified presentation pipeline applying unselected-stream pruning, healthy doctor compaction,
/// compact field trimming, `previewOverlap` deduplication, recursive nested formatting, and
/// canonical outcome/batch/diagnostic key ordering.
pub fn present_value(mut payload: Value, opts: PresentOptions) -> Value {
    if opts.compact {
        if opts.omit_unselected_cursors
            && let Value::Object(ref mut map) = payload
        {
            omit_empty_unselected_stream(map, opts.selected_stream);
        }
        payload = compact_doctor_json(payload);
    }
    let mut presented = present_core(payload, opts.compact, opts.omit_unselected_cursors);
    order_match_object(&mut presented);
    order_batch_and_diagnostic_keys(presented)
}

/// Present `payload` and return both the transformed value and its exact serialized JSON string,
/// letting callers inspect wire length without repeating `present_value` + `to_string`.
pub fn present_to_json_string(payload: Value, opts: PresentOptions) -> (Value, String) {
    let presented = present_value(payload, opts);
    let text = serde_json::to_string(&presented).unwrap_or_else(|_| "{}".to_string());
    (presented, text)
}

/// Wire budget used by Shell execution paths before the MCP response wrapper is built.
///
/// Shell handlers return a JSON payload as `content[0].text`, and some hosts also receive the
/// same value in `structuredContent`. Measuring only the payload misses JSON string escaping and
/// the duplicated structured value. This helper measures the complete JSON-RPC tools/call frame
/// shape with a six-digit placeholder. The caller deducts excess request ID bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShellWireBudget {
    pub(crate) max_wire_bytes: usize,
    pub(crate) include_structured: bool,
    pub(crate) compact: bool,
    pub(crate) selected_stream: Option<&'static str>,
}

impl ShellWireBudget {
    /// Check after argument validation, before starting or stopping a process.
    pub(crate) fn require_receipt_space(self, multi_job: bool) -> Result<(), String> {
        if self.max_wire_bytes < minimum_receipt_bytes(multi_job) {
            return Err("Use a shorter JSON-RPC request ID.".into());
        }
        Ok(())
    }

    pub(crate) const fn new(
        max_wire_bytes: usize,
        include_structured: bool,
        compact: bool,
    ) -> Self {
        Self {
            max_wire_bytes,
            include_structured,
            compact,
            selected_stream: None,
        }
    }

    pub(crate) const fn with_selected_stream(
        mut self,
        selected_stream: Option<&'static str>,
    ) -> Self {
        self.selected_stream = selected_stream;
        self
    }

    pub(crate) const fn without_structured(mut self) -> Self {
        self.include_structured = false;
        self
    }

    pub(crate) fn fits(&self, payload: &Value, is_error: bool) -> bool {
        self.measured_bytes(payload, is_error) <= self.max_wire_bytes
    }

    pub(crate) fn measured_bytes(&self, payload: &Value, is_error: bool) -> usize {
        // Include the advertised structured copy and reserve space for late
        // decorations. Otherwise an apparent fit can skip retaining the log.
        let opts = PresentOptions::new(self.compact, false, self.selected_stream);
        shell_wire_len(payload, opts, self.include_structured, is_error)
            .saturating_add(agyrs_core::budget::MCP_TOOL_RESULT_FRAME_RESERVE_BYTES)
    }
}

/// Build the same MCP result for wire fitting and delivery.
pub(crate) fn wrap_tool_result(
    presented: Value,
    is_error: bool,
    include_structured: bool,
) -> Value {
    let text = serde_json::to_string(&presented).expect("JSON Value serializes to string");
    let mut result = json!({"content": [{"type": "text", "text": text}]});
    if is_error {
        result["isError"] = Value::Bool(true);
    } else if include_structured {
        result["structuredContent"] = presented;
    }
    result
}

/// Exact serialized UTF-8 size of the Shell JSON-RPC response wrapper.
pub(crate) fn shell_wire_len(
    payload: &Value,
    opts: PresentOptions,
    include_structured: bool,
    is_error: bool,
) -> usize {
    let presented = present_value(payload.clone(), opts);
    let result = json!({
        "jsonrpc": "2.0",
        "id": 999999,
        "result": wrap_tool_result(presented, is_error, include_structured),
    });
    serde_json::to_vec(&result).map_or(usize::MAX, |bytes| bytes.len())
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_serialized_len<T: serde::Serialize + ?Sized>(val: &T) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, val);
    counter.0
}

/// Clone `val` while replacing non-empty large stream text fields (`stdout`/`stderr`/tails)
/// with `"x"` placeholders when `previewOverlap` is absent, recording their exact JSON byte delta
/// in `extra_bytes`. This avoids cloning multi-kilobyte log strings purely to measure wire length.
fn clone_with_text_delta(val: &Value, extra_bytes: &mut usize) -> Value {
    const PLACEHOLDER_JSON_BYTES: usize = 3; // `"x"`
    let Value::Object(map) = val else {
        return val.clone();
    };
    let has_overlap = map.contains_key("previewOverlap");
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        let cloned = if !has_overlap
            && matches!(
                k.as_str(),
                "stdout" | "stderr" | "stdout_tail" | "stderr_tail" | "digest"
            )
            && let Value::String(s) = v
            && s.len() > 64
        {
            let actual = json_serialized_len(s.as_str());
            *extra_bytes =
                extra_bytes.saturating_add(actual.saturating_sub(PLACEHOLDER_JSON_BYTES));
            Value::String("x".to_string())
        } else if k == "result" && v.is_object() {
            clone_with_text_delta(v, extra_bytes)
        } else if k == "results"
            && let Value::Array(items) = v
        {
            Value::Array(
                items
                    .iter()
                    .map(|item| clone_with_text_delta(item, extra_bytes))
                    .collect(),
            )
        } else {
            v.clone()
        };
        out.insert(k.clone(), cloned);
    }
    Value::Object(out)
}

/// Exact serialized UTF-8 byte length of `payload` after passing through the compact presentation pipeline.
pub fn compact_wire_len(payload: &Value, omit_unselected_cursors: bool) -> usize {
    let mut extra_bytes = 0usize;
    let skeleton = clone_with_text_delta(payload, &mut extra_bytes);
    let presented = present_value(
        skeleton,
        PresentOptions::compact_screen(omit_unselected_cursors),
    );
    json_serialized_len(&presented).saturating_add(extra_bytes)
}

/// Returns `true` when the compact JSON wire representation of `payload` exceeds `budget` bytes.
pub fn exceeds_screen_budget(
    payload: &Value,
    budget: usize,
    omit_unselected_cursors: bool,
) -> bool {
    compact_wire_len(payload, omit_unselected_cursors) > budget
}

pub(crate) const FIT_SEARCH_TOLERANCE: usize = 32;

/// Binary search for the largest budget in `[*lo, *hi]` accepted by `try_fn`, starting from a
/// known-good `best` at `*lo` and an optional first heuristic `initial_probe`.
pub(crate) fn binary_search_budget<T>(
    lo: &mut usize,
    hi: &mut usize,
    mut best: T,
    initial_probe: Option<usize>,
    mut try_fn: impl FnMut(usize) -> Option<T>,
) -> T {
    if let Some(probe) = initial_probe {
        if let Some(cand) = try_fn(probe) {
            best = cand;
            *lo = probe;
        } else {
            *hi = probe.saturating_sub(1);
        }
    }
    while hi.saturating_sub(*lo) > FIT_SEARCH_TOLERANCE {
        let mid = *lo + (*hi - *lo) / 2;
        if let Some(cand) = try_fn(mid) {
            best = cand;
            *lo = mid;
        } else {
            *hi = mid.saturating_sub(1);
        }
    }
    if *hi > *lo
        && let Some(cand) = try_fn(*hi)
    {
        best = cand;
    }
    best
}

/// Estimate an initial probe budget between `lo` and `hi` given remaining wire-byte `slack`.
pub(crate) fn estimate_fit_probe(
    lo: usize,
    hi: usize,
    budget: usize,
    lo_wire_len: usize,
    active_streams: usize,
) -> Option<usize> {
    (hi.saturating_sub(lo) > FIT_SEARCH_TOLERANCE).then(|| {
        let slack = budget.saturating_sub(lo_wire_len);
        (lo + slack / active_streams.max(1))
            .saturating_sub(FIT_SEARCH_TOLERANCE)
            .clamp(lo + 1, hi)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn places_outcome_and_handles_ahead_of_stderr_and_stdout() {
        let obj = json!({
            "stdout": "very long output",
            "stderr": "err line",
            "duration_ms": 12,
            "exit_code": 1,
            "hint": "fix it",
            "log_id": "log-1"
        })
        .as_object()
        .unwrap()
        .clone();
        let ordered = order_outcome_object(obj);
        let keys: Vec<&str> = ordered.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "exit_code",
                "hint",
                "log_id",
                "duration_ms",
                "stderr",
                "stdout"
            ]
        );
    }

    #[test]
    fn present_value_unifies_overlap_trim_and_screen_budget_measurement() {
        let payload = json!({
            "exit_code": 0,
            "still_running": false,
            "stdout": "abcdef",
            "stdout_tail": "ef",
            "previewOverlap": { "stdout": [4, 6] },
            "truncated": false
        });
        let presented = present_value(payload.clone(), PresentOptions::new(true, false, None));
        assert_eq!(presented["stdout"], json!("abcd"));
        assert!(presented.get("previewOverlap").is_none());
        assert!(presented.get("still_running").is_none());
        assert_eq!(
            compact_wire_len(&payload, false),
            serde_json::to_string(&presented).unwrap().len()
        );
    }

    #[test]
    fn compact_wire_len_matches_full_serialization_for_large_escaped_and_nested_streams() {
        let large_stdout = "line with \"quotes\" \\ slashes\tand 中文\n".repeat(400);
        let large_stderr = "err\x07\n".repeat(120);
        let payload = json!({
            "job_id": "job-1",
            "status": "exited",
            "still_running": false,
            "exit_code": 0,
            "stdout": large_stdout,
            "stderr": large_stderr,
            "stdout_offset": 0,
            "next_offset": large_stdout.len(),
            "stdout_bytes": large_stdout.len(),
            "stdout_readable_bytes": large_stdout.len(),
            "truncated": false
        });
        for omit in [false, true] {
            let expected =
                present_to_json_string(payload.clone(), PresentOptions::compact_screen(omit))
                    .1
                    .len();
            assert_eq!(compact_wire_len(&payload, omit), expected, "omit={omit}");
        }

        let batch = json!({
            "ok": true,
            "results": [
                { "exit_code": 0, "still_running": false, "stdout": "abc\n".repeat(100), "stderr": "" },
                { "exit_code": 1, "still_running": false, "stdout": "head".repeat(80), "stdout_tail": "tail".repeat(50) }
            ]
        });
        let expected_batch =
            present_to_json_string(batch.clone(), PresentOptions::compact_screen(false))
                .1
                .len();
        assert_eq!(compact_wire_len(&batch, false), expected_batch);
    }
}
