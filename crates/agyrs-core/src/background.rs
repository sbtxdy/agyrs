//! Panic recovery for independently restartable background services.
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
const STABLE_INTERVAL: Duration = Duration::from_secs(600);

// Pin inside the selected future so a failed attempt releases its resources before backoff.
async fn catch_attempt(attempt: impl Future<Output = ()>) -> std::thread::Result<()> {
    let mut attempt = std::pin::pin!(attempt);
    poll_fn(|cx| catch_unwind(AssertUnwindSafe(|| attempt.as_mut().poll(cx)))?.map(Ok)).await
}

pub struct PanicBackoff(Duration);

impl Default for PanicBackoff {
    fn default() -> Self {
        Self(FIRST_DELAY)
    }
}

impl PanicBackoff {
    pub(crate) fn after_panic(&mut self, name: &str, uptime: Duration) -> Duration {
        if uptime >= STABLE_INTERVAL {
            self.0 = FIRST_DELAY;
        }
        let delay = self.0;
        self.0 = (delay * 2).min(MAX_DELAY);
        eprintln!(
            "Warning: {name} panicked; retrying in {}s.",
            delay.as_secs()
        );
        delay
    }

    /// Run one attempt. True requests another attempt after a panic and a cancellable delay.
    /// The owner retains its pipe and channels throughout and can abort the active attempt.
    pub async fn retry_after_panic(
        &mut self,
        name: &str,
        shutdown: &CancellationToken,
        attempt: impl Future<Output = ()>,
    ) -> bool {
        let started = Instant::now();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return false,
            result = catch_attempt(attempt) => if result.is_ok() { return false; },
        }
        let delay = self.after_panic(name, started.elapsed());
        tokio::select! {
            biased;
            () = shutdown.cancelled() => false,
            () = tokio::time::sleep(delay) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_backoff_grows_to_cap_and_resets_after_stable_run() {
        let mut backoff = PanicBackoff::default();
        for secs in [1, 2, 4, 8, 16, 32, 60, 60] {
            assert_eq!(
                backoff.after_panic("test", Duration::ZERO),
                Duration::from_secs(secs)
            );
        }
        assert_eq!(backoff.after_panic("test", STABLE_INTERVAL), FIRST_DELAY);
    }

    #[tokio::test]
    async fn recovers_after_panic_then_exits_on_normal_return() {
        let mut attempts = 0;
        let mut backoff = PanicBackoff::default();
        while backoff
            .retry_after_panic("test", &CancellationToken::new(), async {
                attempts += 1;
                assert!(attempts > 1, "injected panic");
            })
            .await
        {}
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn catches_panic_after_pending_and_releases_attempt() {
        let guard = std::sync::Arc::new(());
        let held = std::sync::Arc::clone(&guard);
        let result = catch_attempt(async move {
            let _held = held;
            tokio::task::yield_now().await;
            panic!("injected panic after wake");
        })
        .await;
        assert!(result.is_err());
        assert_eq!(std::sync::Arc::strong_count(&guard), 1);
    }

    #[tokio::test]
    async fn cancellation_interrupts_backoff_without_restarting() {
        let attempts = std::cell::Cell::new(0);
        let stop = CancellationToken::new();
        let mut backoff = PanicBackoff::default();
        let mut run = std::pin::pin!(backoff.retry_after_panic("test", &stop, async {
            attempts.set(attempts.get() + 1);
            panic!("injected panic");
        }));
        tokio::select! { biased; _ = &mut run => panic!("backoff should be pending"), () = std::future::ready(()) => {} }
        stop.cancel();
        assert!(
            !tokio::time::timeout(Duration::from_millis(250), run)
                .await
                .expect("prompt cancellation")
        );
        assert_eq!(attempts.get(), 1);
    }
}
