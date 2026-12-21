//! Snapshot the filtered handles, never the jobs or their output channels.

use crate::shared::present::ShellWireBudget;
use agyrs_core::continuation;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use uuid::Uuid;

type Snapshot = Vec<(String, Value)>;

// As for exec_batch, keep the last eight paginated snapshots on this connection only.
#[derive(Default)]
pub(super) struct JobPages(Mutex<VecDeque<Snapshot>>);

impl JobPages {
    pub(super) fn read(&self, token: &str) -> Result<Value, String> {
        self.0
            .lock()
            .iter()
            .flatten()
            .find(|(key, _)| key == token)
            .map(|(_, page)| page.clone())
            .ok_or_else(|| "Unknown or expired job_list result_cursor. List jobs again.".into())
    }

    pub(super) fn first(&self, mut base: Value, wire: ShellWireBudget) -> Value {
        if wire.fits(&base, false) {
            return base;
        }
        let mut handles = Vec::new();
        for key in ["jobs", "logs"] {
            if let Some(rows) = base.get_mut(key).and_then(Value::as_array_mut) {
                handles.extend(rows.drain(..).map(|row| (key, row)));
            }
        }
        if handles.is_empty() {
            return base;
        }
        let mut pages = Vec::new();
        let mut start = 0;
        let mut token = String::new();
        while start < handles.len() {
            let next = Uuid::new_v4().simple().to_string();
            let page = |end: usize| {
                let mut page = if end == handles.len() {
                    continuation::end(true)
                } else {
                    continuation::page(
                        "job_list",
                        json!({"result_cursor": next}),
                        (handles.len() - end) as u64,
                    )
                };
                for (key, value) in base.as_object().expect("job list") {
                    page[key] = value.clone();
                }
                for &(key, ref row) in &handles[start..end] {
                    page[key]
                        .as_array_mut()
                        .expect("handle array")
                        .push(row.clone());
                }
                page
            };
            // One ID and the paging envelope always fit the minimum 1 KiB limit.
            let mut end = start + 1;
            let mut current = page(end);
            while end < handles.len() {
                let trial = page(end + 1);
                if !wire.fits(&trial, false) {
                    break;
                }
                current = trial;
                end += 1;
            }
            pages.push((token, current));
            token = next;
            start = end;
        }
        let (_, first) = pages.remove(0);
        let mut cache = self.0.lock();
        cache.push_back(pages);
        if cache.len() > 8 {
            cache.pop_front();
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paged_job_and_log_ids_are_stable_local_and_bounded() {
        let wire = ShellWireBudget::new(1024, false, false);
        let pages = JobPages::default();
        let jobs: Vec<_> = (0..30)
            .map(|i| json!({"job_id": format!("job-{i:019}")}))
            .collect();
        let logs: Vec<_> = (0..30)
            .map(|i| json!({"log_id": format!("log-{i:019}")}))
            .collect();
        let snapshot = json!({"jobs":jobs, "logs":logs, "summary_truncated":true});
        let mut page = pages.first(snapshot.clone(), wire);
        let token = page["cursor"]["arguments"]["result_cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(JobPages::default().read(&token).is_err());
        let mut collected = [Vec::new(), Vec::new()];
        let mut remaining = jobs.len() + logs.len();
        loop {
            assert!(wire.fits(&page, false));
            for (rows, key) in collected.iter_mut().zip(["jobs", "logs"]) {
                rows.extend_from_slice(page[key].as_array().unwrap());
            }
            let left = page["remaining"].as_u64().unwrap() as usize;
            assert!(left < remaining);
            remaining = left;
            if page["complete"] == true {
                assert_eq!(remaining, 0);
                break;
            }
            page = pages
                .read(
                    page["cursor"]["arguments"]["result_cursor"]
                        .as_str()
                        .unwrap(),
                )
                .unwrap();
        }
        assert_eq!(collected, [jobs, logs]);
        for _ in 1..8 {
            pages.first(snapshot.clone(), wire);
        }
        assert!(pages.read(&token).is_ok());
        pages.first(snapshot, wire);
        assert!(pages.read(&token).is_err());
    }
}
