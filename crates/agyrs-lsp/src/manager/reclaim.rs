use super::{LspClient, LspManager, LspServerState, ManagedSlot};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl LspManager {
    /// The next request may never arrive. A timer for this particular client
    /// holds only weak references between checks and cannot stop its successor.
    pub(super) fn schedule_idle_shutdown(&self, slot: &Arc<ManagedSlot>, client: &Arc<LspClient>) {
        let mut stopped = client.idle_timer_cancelled();
        let slot = Arc::downgrade(slot);
        let client = Arc::downgrade(client);
        let retiring = Arc::downgrade(&self.retiring);
        let idle = self.idle_timeout.max(Duration::from_millis(1));
        tokio::spawn(async move {
            let mut delay = idle;
            loop {
                tokio::select! {
                    _ = &mut stopped => return,
                    () = tokio::time::sleep(delay) => {}
                }
                let (Some(slot), Some(retiring)) = (slot.upgrade(), retiring.upgrade()) else {
                    return;
                };
                let victim = {
                    let mut current = slot.client.lock();
                    let Some(active) = current.as_ref() else {
                        return;
                    };
                    if !client.ptr_eq(&Arc::downgrade(active)) {
                        return;
                    }
                    if slot.in_use.load(Ordering::Acquire) != 0 {
                        delay = idle;
                        continue;
                    }
                    delay = idle.saturating_sub(slot.last_used_at.lock().elapsed());
                    if !delay.is_zero() {
                        continue;
                    }
                    let mut retiring = retiring.lock();
                    retiring.retain(|item| item.strong_count() > 0);
                    retiring.push(client);
                    *slot.state.lock() = LspServerState::Stopped;
                    current.take()
                };
                if let Some(client) = victim {
                    client.shutdown().await;
                }
                return;
            }
        });
    }

    pub(super) async fn evict_idle_clients(&self) {
        let now = Instant::now();
        let victims: Vec<Arc<LspClient>> = {
            let map = self.slots.lock();
            let mut out = Vec::new();
            for slot in map.values() {
                let mut current = slot.client.lock();
                let expired = slot.in_use.load(Ordering::Acquire) == 0
                    && now.saturating_duration_since(*slot.last_used_at.lock())
                        >= self.idle_timeout;
                if expired && let Some(client) = current.take() {
                    *slot.state.lock() = LspServerState::Stopped;
                    out.push(client);
                }
            }
            self.track_retiring(&out);
            out
        };
        for client in victims {
            client.shutdown().await;
        }
    }

    pub(super) fn take_lru_victims(&self) -> Vec<Arc<LspClient>> {
        let map = self.slots.lock();
        if map.len() <= self.max_servers {
            return Vec::new();
        }
        let mut active = 0usize;
        let mut idle = Vec::new();
        for slot in map.values() {
            if slot
                .client
                .lock()
                .as_ref()
                .is_some_and(|client| !client.is_dead())
            {
                active += 1;
                if slot.in_use.load(Ordering::Acquire) == 0 {
                    idle.push(slot);
                }
            }
        }
        idle.sort_by_key(|slot| slot.last_used_tick.load(Ordering::Relaxed));
        let victims: Vec<_> = idle
            .into_iter()
            .filter_map(|slot| {
                let mut current = slot.client.lock();
                // Notifications can lease a candidate after the LRU snapshot.
                if slot.in_use.load(Ordering::Acquire) != 0 {
                    return None;
                }
                let client = current.take()?;
                *slot.state.lock() = LspServerState::Stopped;
                Some(client)
            })
            .take(active.saturating_sub(self.max_servers))
            .collect();
        self.track_retiring(&victims);
        victims
    }

    pub(super) fn track_retiring(&self, victims: &[Arc<LspClient>]) {
        if !victims.is_empty() {
            let mut retiring = self.retiring.lock();
            retiring.retain(|client| client.strong_count() > 0);
            retiring.extend(victims.iter().map(Arc::downgrade));
        }
    }
}
