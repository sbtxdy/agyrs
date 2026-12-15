use super::{LspError, LspServerState, ManagedSlot};
use std::time::{Duration, Instant};

const STABLE_UPTIME: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct StartFailures {
    attempts: u32,
    retry_at: Option<Instant>,
}

impl StartFailures {
    fn record(&mut self, failed_at: Instant, uptime: Duration) {
        // A server that completes initialize and immediately exits still belongs
        // to the same failure streak. Only a stable run resets the delay.
        if uptime >= STABLE_UPTIME {
            self.attempts = 0;
        }
        let delay = Duration::from_secs((1u64 << self.attempts.min(6)).min(60));
        self.retry_at = Some(failed_at + delay);
        self.attempts = self.attempts.saturating_add(1);
    }
}

impl ManagedSlot {
    pub(super) fn start_failed(&self, err: &LspError) {
        self.failures.lock().record(Instant::now(), Duration::ZERO);
        *self.state.lock() = LspServerState::Failed;
        *self.last_error.lock() = Some(err.to_string());
    }

    /// Called under init_lock. Remove a crashed instance once, even when many
    /// requests were queued for the same project and language.
    pub(super) fn check_backoff(&self) -> Result<(), LspError> {
        let previous = self.client.lock().take();
        if let Some(client) = previous
            && let Some((died_at, uptime)) = client.crash_time()
        {
            self.failures.lock().record(died_at, uptime);
            *self.state.lock() = LspServerState::Failed;
            *self.last_error.lock() = Some("server exited unexpectedly".into());
        }
        let retry_at = self.failures.lock().retry_at;
        if let Some(remaining) = retry_at.and_then(|at| at.checked_duration_since(Instant::now())) {
            let reason = self.last_error.lock().clone().unwrap_or_default();
            return Err(LspError::SpawnFailed {
                server: self.server_name.lock().clone(),
                reason: format!(
                    "restart backoff (retry in {}ms): {reason}",
                    remaining.as_millis()
                ),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_streak_backs_off_to_sixty_seconds_and_recovers_after_stable_run() {
        let mut failures = StartFailures::default();
        let now = Instant::now();
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            failures.record(now, Duration::from_secs(1));
            assert_eq!(failures.retry_at, Some(now + Duration::from_secs(seconds)));
        }
        failures.record(now, STABLE_UPTIME);
        assert_eq!(failures.retry_at, Some(now + Duration::from_secs(1)));
    }
}
