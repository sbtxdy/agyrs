//! FIFO bounded-concurrency gate for foreground command execution backed by Tokio's fair semaphore.

use crate::shared::limits::MAX_CONCURRENCY;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Reason a [`FifoSemaphore::acquire`] call returned without granting a permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AcquireError {
    #[error("foreground concurrency gate wait timed out")]
    Timeout,
    #[error("foreground concurrency gate wait cancelled")]
    Cancelled,
    #[error("session closed while waiting for foreground concurrency gate")]
    Closed,
}

/// RAII concurrency permit returned by [`FifoSemaphore::acquire`].
pub struct FifoPermit {
    _permit: OwnedSemaphorePermit,
    queued_ms: u64,
}

impl fmt::Debug for FifoPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FifoPermit")
            .field("queued_ms", &self.queued_ms)
            .finish()
    }
}

impl FifoPermit {
    /// Time spent waiting in the semaphore queue before acquiring this permit, in milliseconds.
    pub fn queued_ms(&self) -> u64 {
        self.queued_ms
    }
}

/// FIFO bounded-concurrency gate (default capacity [`MAX_CONCURRENCY`] = 8).
#[derive(Clone)]
pub struct FifoSemaphore {
    sem: Arc<Semaphore>,
    max: usize,
}

impl fmt::Debug for FifoSemaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FifoSemaphore")
            .field("max", &self.max)
            .field("available", &self.sem.available_permits())
            .finish()
    }
}

impl Default for FifoSemaphore {
    fn default() -> Self {
        Self::new(MAX_CONCURRENCY)
    }
}

impl FifoSemaphore {
    /// Create a new FIFO semaphore allowing at most `limit.max(1)` concurrent permits.
    pub fn new(limit: usize) -> Self {
        let max = limit.max(1);
        Self {
            sem: Arc::new(Semaphore::new(max)),
            max,
        }
    }

    /// After shutdown has cancelled admission, wait for owners of existing permits to finish cleanup.
    pub(super) async fn wait_idle(&self) {
        if let Ok(permits) = self.sem.acquire_many(self.max as u32).await {
            drop(permits);
        }
    }

    /// Number of currently held permits.
    #[cfg(test)]
    pub fn active(&self) -> usize {
        self.max.saturating_sub(self.sem.available_permits())
    }

    /// Acquire a permit in FIFO order before `deadline`, respecting `cancel` and `shutdown`.
    ///
    /// Priority when multiple wake conditions coincide: `Closed` > `Cancelled` > permit / `Timeout`.
    pub async fn acquire(
        &self,
        deadline: Instant,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> Result<FifoPermit, AcquireError> {
        if shutdown.is_cancelled() {
            return Err(AcquireError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(AcquireError::Cancelled);
        }
        let enqueued_at = Instant::now();
        if enqueued_at >= deadline {
            return Err(AcquireError::Timeout);
        }

        if let Ok(permit) = Arc::clone(&self.sem).try_acquire_owned() {
            return Ok(FifoPermit {
                _permit: permit,
                queued_ms: 0,
            });
        }

        let acquire_fut = Arc::clone(&self.sem).acquire_owned();
        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::pin!(acquire_fut);
        tokio::pin!(sleep);

        tokio::select! {
            biased;
            () = shutdown.cancelled() => Err(AcquireError::Closed),
            () = cancel.cancelled() => Err(AcquireError::Cancelled),
            res = &mut acquire_fut => match res {
                Ok(permit) => {
                    if shutdown.is_cancelled() {
                        drop(permit);
                        Err(AcquireError::Closed)
                    } else if cancel.is_cancelled() {
                        drop(permit);
                        Err(AcquireError::Cancelled)
                    } else if Instant::now() >= deadline {
                        drop(permit);
                        Err(AcquireError::Timeout)
                    } else {
                        let waited = enqueued_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                        Ok(FifoPermit {
                            _permit: permit,
                            queued_ms: waited,
                        })
                    }
                }
                Err(_) => Err(AcquireError::Closed),
            },
            () = &mut sleep => Err(AcquireError::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::time::Duration;

    #[tokio::test]
    async fn enforces_strict_fifo_order_and_capacity() {
        let sem = FifoSemaphore::new(2);
        let cancel = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let far = Instant::now() + Duration::from_secs(10);

        let p1 = sem
            .acquire(far, cancel.clone(), shutdown.clone())
            .await
            .unwrap();
        let p2 = sem
            .acquire(far, cancel.clone(), shutdown.clone())
            .await
            .unwrap();
        assert_eq!(sem.active(), 2);
        assert_eq!(p1.queued_ms(), 0);

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for idx in 0..4usize {
            let s = sem.clone();
            let c = cancel.clone();
            let sh = shutdown.clone();
            let ord = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                let permit = s
                    .acquire(Instant::now() + Duration::from_secs(10), c, sh)
                    .await
                    .unwrap();
                ord.lock().push(idx);
                tokio::time::sleep(Duration::from_millis(15)).await;
                drop(permit);
            }));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        drop(p1);
        drop(p2);

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*order.lock(), vec![0, 1, 2, 3]);
        assert_eq!(sem.active(), 0);
    }

    #[tokio::test]
    async fn independent_deadline_cancel_and_shutdown_wake_waiters() {
        let sem = FifoSemaphore::new(1);
        let shutdown = CancellationToken::new();
        let hold = sem
            .acquire(
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
                shutdown.clone(),
            )
            .await
            .unwrap();

        // Short deadline times out independently of holder.
        let t0 = Instant::now();
        let err1 = sem
            .acquire(
                Instant::now() + Duration::from_millis(40),
                CancellationToken::new(),
                shutdown.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err1, AcquireError::Timeout);
        assert!(t0.elapsed() < Duration::from_millis(500));

        // Waiter 2 cancelled mid-queue while Waiter 3 waits behind it.
        let cancel2 = CancellationToken::new();
        let sem2 = sem.clone();
        let sh2 = shutdown.clone();
        let c2 = cancel2.clone();
        let j2 = tokio::spawn(async move {
            sem2.acquire(Instant::now() + Duration::from_secs(10), c2, sh2)
                .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;

        let sem3 = sem.clone();
        let sh3 = shutdown.clone();
        let j3 = tokio::spawn(async move {
            sem3.acquire(
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
                sh3,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;

        cancel2.cancel();
        assert_eq!(j2.await.unwrap().unwrap_err(), AcquireError::Cancelled);

        drop(hold);
        let p3 = j3.await.unwrap().unwrap();
        assert_eq!(sem.active(), 1);

        // Shutdown wakes queued waiters with Closed.
        let sem_w = sem.clone();
        let sh_w = shutdown.clone();
        let waiter = tokio::spawn(async move {
            sem_w
                .acquire(
                    Instant::now() + Duration::from_secs(10),
                    CancellationToken::new(),
                    sh_w,
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        shutdown.cancel();
        assert_eq!(waiter.await.unwrap().unwrap_err(), AcquireError::Closed);

        drop(p3);
        assert_eq!(sem.active(), 0);
    }
}
