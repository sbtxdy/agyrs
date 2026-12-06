//! Concurrent Pass 2 retry for `ProbeResult::Unchecked` runtime candidates.

use super::super::path_stat::{PathKindInfo, is_network_path};
use super::{DetectError, probe_path};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(super) enum ProbeResult {
    Present(PathKindInfo),
    Absent,
    Unchecked,
}

pub(super) fn parent_dir_key(path: &Path) -> String {
    path.parent()
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

pub(super) fn stat_local_sync(path: &Path) -> ProbeResult {
    match std::fs::metadata(path) {
        Ok(meta) => ProbeResult::Present(PathKindInfo::from(&meta)),
        Err(_) => ProbeResult::Absent,
    }
}

struct RetryTaskOutcome {
    group_idx: usize,
    hit: Option<(usize, PathBuf)>,
    confirmed_absent: bool,
    saw_unchecked_before_hit: bool,
    cancelled: bool,
}

struct RetryCollector {
    pending: HashSet<usize>,
    unresolved: HashSet<usize>,
    panicked: bool,
    best_hit: Option<(usize, PathBuf, bool)>,
}

impl RetryCollector {
    fn new(pending: HashSet<usize>) -> Self {
        Self {
            pending,
            unresolved: HashSet::new(),
            panicked: false,
            best_hit: None,
        }
    }

    fn apply_result(
        &mut self,
        res: Result<RetryTaskOutcome, tokio::task::JoinError>,
    ) -> Result<(), DetectError> {
        match res {
            Ok(outcome) => {
                self.pending.remove(&outcome.group_idx);
                if outcome.cancelled {
                    return Err(DetectError::Cancelled);
                }
                if outcome.saw_unchecked_before_hit {
                    self.unresolved.insert(outcome.group_idx);
                }
                if let Some((hit_idx, path)) = outcome.hit {
                    if self
                        .best_hit
                        .as_ref()
                        .is_none_or(|(best_idx, _, _)| hit_idx < *best_idx)
                    {
                        self.best_hit = Some((hit_idx, path, outcome.saw_unchecked_before_hit));
                    }
                } else if !outcome.confirmed_absent {
                    self.unresolved.insert(outcome.group_idx);
                }
                Ok(())
            }
            Err(_) => {
                self.panicked = true;
                Ok(())
            }
        }
    }

    fn take_hit(&mut self) -> Option<(PathBuf, bool)> {
        let (best_idx, best_path, saw_unchecked_before) = self.best_hit.take()?;
        let higher_priority_unresolved = self.panicked
            || saw_unchecked_before
            || self.pending.iter().any(|&idx| idx < best_idx)
            || self.unresolved.iter().any(|&idx| idx < best_idx);
        Some((best_path, higher_priority_unresolved))
    }
}

fn spawn_retry_tasks(
    candidates: &[PathBuf],
    min_len: u64,
    remaining: Duration,
    cancel: &CancellationToken,
    stat_local: impl Fn(&Path) -> ProbeResult + Clone + Send + 'static,
) -> (tokio::task::JoinSet<RetryTaskOutcome>, HashSet<usize>) {
    let mut seen: HashSet<String> = HashSet::with_capacity(candidates.len());
    let mut local_groups: Vec<(usize, Vec<(usize, PathBuf)>)> = Vec::new();
    let mut local_group_map: HashMap<String, usize> = HashMap::new();
    let mut network_items: Vec<(usize, PathBuf)> = Vec::new();
    let mut next_idx: usize = 0;

    for path in candidates {
        let key = path.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let orig_idx = next_idx;
        next_idx += 1;
        if is_network_path(&path.to_string_lossy()) {
            network_items.push((orig_idx, path.clone()));
        } else {
            let dir_key = parent_dir_key(path);
            if !dir_key.is_empty()
                && let Some(&slot) = local_group_map.get(&dir_key)
            {
                local_groups[slot].1.push((orig_idx, path.clone()));
            } else {
                let slot = local_groups.len();
                if !dir_key.is_empty() {
                    local_group_map.insert(dir_key, slot);
                }
                local_groups.push((orig_idx, vec![(orig_idx, path.clone())]));
            }
        }
    }

    let mut join_set = tokio::task::JoinSet::new();
    let mut pending: HashSet<usize> =
        HashSet::with_capacity(local_groups.len() + network_items.len());

    for (group_idx, items) in local_groups {
        pending.insert(group_idx);
        let stat_fn = stat_local.clone();
        join_set.spawn_blocking(move || {
            let mut saw_unchecked = false;
            for (item_idx, p) in items {
                match stat_fn(&p) {
                    ProbeResult::Present(info) if info.is_file && info.len >= min_len => {
                        return RetryTaskOutcome {
                            group_idx,
                            hit: Some((item_idx, p)),
                            confirmed_absent: false,
                            saw_unchecked_before_hit: saw_unchecked,
                            cancelled: false,
                        };
                    }
                    ProbeResult::Unchecked => {
                        saw_unchecked = true;
                    }
                    _ => {}
                }
            }
            RetryTaskOutcome {
                group_idx,
                hit: None,
                confirmed_absent: !saw_unchecked,
                saw_unchecked_before_hit: false,
                cancelled: false,
            }
        });
    }

    for (orig_idx, path) in network_items {
        pending.insert(orig_idx);
        let tok = cancel.clone();
        join_set.spawn(async move {
            let (hit, confirmed_absent, cancelled) = match probe_path(&path, remaining, &tok).await
            {
                Ok(ProbeResult::Present(info)) if info.is_file && info.len >= min_len => {
                    (Some((orig_idx, path)), false, false)
                }
                Err(DetectError::Cancelled) => (None, false, true),
                Ok(ProbeResult::Unchecked) | Err(_) => (None, false, false),
                Ok(_) => (None, true, false),
            };
            RetryTaskOutcome {
                group_idx: orig_idx,
                hit,
                confirmed_absent,
                saw_unchecked_before_hit: false,
                cancelled,
            }
        });
    }

    (join_set, pending)
}

pub(crate) async fn retry_unchecked_candidates(
    candidates: &[PathBuf],
    min_len: u64,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(Option<PathBuf>, bool), DetectError> {
    retry_unchecked_candidates_with(candidates, min_len, deadline, cancel, stat_local_sync).await
}

pub(super) async fn retry_unchecked_candidates_with(
    candidates: &[PathBuf],
    min_len: u64,
    deadline: Instant,
    cancel: &CancellationToken,
    stat_local: impl Fn(&Path) -> ProbeResult + Clone + Send + 'static,
) -> Result<(Option<PathBuf>, bool), DetectError> {
    if cancel.is_cancelled() {
        return Err(DetectError::Cancelled);
    }
    if candidates.is_empty() {
        return Ok((None, false));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok((None, true));
    }

    let (mut join_set, pending) =
        spawn_retry_tasks(candidates, min_len, remaining, cancel, stat_local);
    let mut collector = RetryCollector::new(pending);
    let mut timed_out = false;
    let deadline_sleep = tokio::time::sleep(remaining);
    tokio::pin!(deadline_sleep);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(DetectError::Cancelled),
            res = join_set.join_next() => {
                let Some(res) = res else {
                    break;
                };
                collector.apply_result(res)?;
                while let Some(ready_res) = tokio::select! {
                    biased;
                    r = join_set.join_next() => r,
                    () = std::future::ready(()) => None,
                } {
                    collector.apply_result(ready_res)?;
                }
                if let Some((path, unresolved)) = collector.take_hit() {
                    return Ok((Some(path), unresolved));
                }
            }
            () = &mut deadline_sleep => {
                timed_out = true;
                break;
            }
        }
    }

    if let Some((path, unresolved)) = collector.take_hit() {
        return Ok((Some(path), unresolved));
    }
    Ok((
        None,
        timed_out || collector.panicked || !collector.unresolved.is_empty(),
    ))
}
