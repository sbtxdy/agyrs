//! Register ordered operations on the receive path, before spawning concurrent
//! handlers. Waiting, timeouts and effects stay in the handler, off the reader.
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Pending {
    queues: HashMap<String, VecDeque<Arc<CancellationToken>>>,
    calls: usize,
    bytes: usize,
}

/// A bounded set of independent FIFO queues owned by one session.
pub struct CallQueue {
    pending: Arc<Mutex<Pending>>,
    max_calls: usize,
    max_bytes: usize,
}

impl CallQueue {
    pub fn new(max_calls: usize, max_bytes: usize) -> Self {
        Self {
            pending: Default::default(),
            max_calls,
            max_bytes,
        }
    }

    /// Reserve in arrival order. Excess calls are rejected without waiting or
    /// retaining the payload in the queue.
    pub fn reserve(&self, key: &str, bytes: usize) -> CallTurn {
        let mut pending = self.pending.lock();
        if pending.calls >= self.max_calls || bytes > self.max_bytes - pending.bytes {
            return CallTurn::Full;
        }
        pending.calls += 1;
        pending.bytes += bytes;
        let queue = pending.queues.entry(key.to_owned()).or_default();
        let ready = Arc::new(CancellationToken::new());
        if queue.is_empty() {
            ready.cancel();
        }
        queue.push_back(Arc::clone(&ready));
        CallTurn::Reserved(Arc::new(Reservation {
            pending: Arc::clone(&self.pending),
            key: key.to_owned(),
            bytes,
            ready,
        }))
    }
}

#[derive(Clone)]
pub enum CallTurn {
    Full,
    Reserved(Arc<Reservation>),
}

/// Retain the reservation through the effect. Dropping a cancelled or expired
/// waiter removes just its own slot, even if it never polled `wait`.
pub struct Reservation {
    pending: Arc<Mutex<Pending>>,
    key: String,
    bytes: usize,
    ready: Arc<CancellationToken>,
}

impl Reservation {
    pub async fn wait(&self) {
        self.ready.cancelled().await;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut pending = self.pending.lock();
        pending.calls -= 1;
        pending.bytes -= self.bytes;
        let Some(queue) = pending.queues.get_mut(&self.key) else {
            return;
        };
        let was_front = queue
            .front()
            .is_some_and(|token| Arc::ptr_eq(token, &self.ready));
        queue.retain(|token| !Arc::ptr_eq(token, &self.ready));
        if queue.is_empty() {
            pending.queues.remove(&self.key);
        } else if was_front {
            let next = Arc::clone(&queue[0]);
            drop(pending);
            next.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn independent_keys_limits_and_removing_middle_preserve_order() {
        let jobs = CallQueue::new(4, 10);
        let first = jobs.reserve("one", 5);
        let cancelled = jobs.reserve("one", 2);
        let CallTurn::Reserved(next) = jobs.reserve("one", 2) else {
            panic!()
        };
        assert!(matches!(jobs.reserve("one", 2), CallTurn::Full));
        let CallTurn::Reserved(other) = jobs.reserve("two", 1) else {
            panic!()
        };
        assert!(matches!(jobs.reserve("two", 0), CallTurn::Full));
        assert!(other.ready.is_cancelled());
        drop(cancelled);
        assert!(!next.ready.is_cancelled());
        let held = first.clone();
        drop(first);
        assert!(!next.ready.is_cancelled());
        drop(held);
        assert!(next.ready.is_cancelled());
        next.wait().await;
        drop((other, next));
        let pending = jobs.pending.lock();
        assert!(pending.queues.is_empty());
        assert_eq!((pending.calls, pending.bytes), (0, 0));
    }
}
