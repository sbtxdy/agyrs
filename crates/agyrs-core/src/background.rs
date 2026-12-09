//! Panic recovery for independently restartable background services.
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
const STABLE_INTERVAL: Duration = Duration::from_secs(600);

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
            result = AssertUnwindSafe(attempt).catch_unwind() => if result.is_ok() { return false; },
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
