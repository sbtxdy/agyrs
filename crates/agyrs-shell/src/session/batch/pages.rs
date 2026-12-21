//! Page an exceptionally crowded batch when even the receipts exceed the
//! negotiated screen. Reading a cursor has no path to command scheduling.

use super::{BatchBudget, ExecutionService};
use crate::shared::error_code::all_batch_items_rejected;
use agyrs_core::continuation;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use uuid::Uuid;

const SUMMARY_KEYS: [&str; 4] = [
    "failure_summary",
    "handoff_summary",
    "not_started_summary",
    "success_log_summary",
];

type CachedPages = Vec<(String, Value)>;

// At most 8 batches of 16 receipts, never another copy of the raw logs.
#[derive(Default)]
pub(in crate::session) struct BatchPages(Mutex<VecDeque<CachedPages>>);

fn page(src: &Value, indexes: &[usize], next: &str, remaining: usize) -> Value {
    let mut page = if remaining == 0 {
        continuation::end(true)
    } else {
        continuation::page(
            "exec_batch",
            json!({"result_cursor": next}),
            remaining as u64,
        )
    };
    for key in [
        "ok",
        "all_rejected",
        "total",
        "succeeded",
        "failed",
        "not_started",
        "handed_off",
        "duration_ms",
    ] {
        if let Some(value) = src.get(key) {
            page[key] = value.clone();
        }
    }
    page["results"] = Value::Array(
        indexes
            .iter()
            .map(|&idx| src["results"][idx].clone())
            .collect(),
    );
    for key in SUMMARY_KEYS {
        if let Some(rows) = src[key].as_array() {
            let selected: Vec<_> = rows
                .iter()
                .filter(|row| {
                    row["index"]
                        .as_u64()
                        .is_some_and(|idx| indexes.contains(&(idx as usize)))
                })
                .cloned()
                .collect();
            if !selected.is_empty() {
                page[key] = Value::Array(selected);
            }
        }
    }
    page
}

impl BatchPages {
    pub(super) fn first(&self, mut src: Value, limits: BatchBudget) -> Value {
        if limits.fits(&src) {
            return src;
        }
        let Some(rows) = src["results"].as_array().filter(|rows| !rows.is_empty()) else {
            return src;
        };
        // Keep the original indexes and bring failures to the first page.
        let mut order: Vec<_> = (0..rows.len()).collect();
        order.sort_by_key(|&i| {
            let failed = src["failure_summary"]
                .as_array()
                .is_some_and(|items| items.iter().any(|row| row["index"] == i));
            !failed
        });
        if all_batch_items_rejected(rows) {
            src["all_rejected"] = json!(true);
        }
        let mut start = 0;
        let mut pages = Vec::new();
        let mut key = String::new();
        while start < order.len() {
            let next = Uuid::new_v4().simple().to_string();
            let mut end = start + 1;
            let mut current = page(&src, &order[start..end], &next, order.len() - end);
            while end < order.len() {
                let trial = page(&src, &order[start..=end], &next, order.len() - end - 1);
                if !limits.fits(&trial) {
                    break;
                }
                current = trial;
                end += 1;
            }
            if end == start + 1 {
                current = limits.fit_single_page(current);
            }
            pages.push((key, current));
            key = next;
            start = end;
        }
        let (_, first) = pages.remove(0);
        if !pages.is_empty() {
            let mut cache = self.0.lock();
            cache.push_back(pages);
            if cache.len() > 8 {
                cache.pop_front();
            }
        }
        first
    }
}

impl ExecutionService {
    pub(crate) fn read_batch_page(&self, token: &str) -> Result<Value, String> {
        let page = self
            .batch_pages
            .0
            .lock()
            .iter()
            .flatten()
            .find(|(key, _)| key == token)
            .map(|(_, value)| value.clone())
            .ok_or(
                "Unknown or expired result_cursor. Use the original connection. No commands ran.",
            )?;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::present::ShellWireBudget;

    #[test]
    fn single_receipt_keeps_cursor_and_marks_displaced_output() {
        let wire = ShellWireBudget::new(1024, true, false);
        let payload = json!({
            "total": 2, "succeeded": 2, "ok": true,
            "results": [
                {"index": 0, "exit_code": 0, "log_id": "log-0",
                 "stdout": "\"".repeat(180), "truncated": false},
                {"index": 1, "exit_code": 0, "stdout": "ok"},
            ],
        });
        let pages = BatchPages::default();
        let first = pages.first(payload, BatchBudget::for_wire(wire));
        assert!(wire.without_structured().fits(&first, false));
        assert_eq!(first["results"][0]["truncated"], true);
        assert_eq!(first["results"][0]["log_id"], "log-0");
        assert_eq!(first["remaining"], 1);
        let token = &first["cursor"]["arguments"]["result_cursor"];
        let cache = pages.0.lock();
        let (key, next) = &cache[0][0];
        assert_eq!(token, key);
        assert_eq!(next["results"][0]["stdout"], "ok");
    }
}
