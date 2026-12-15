use crate::types::LspLanguage;
use std::time::Duration;

const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(35);
const RUST_START_TIMEOUT: Duration = Duration::from_secs(60);
const RUST_PROGRESS_LIMIT: Duration = Duration::from_secs(90);
const RECENT_PROGRESS: Duration = Duration::from_secs(15);
const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

fn configured_timeout(value: Option<&str>, limit: Option<Duration>, default: Duration) -> Duration {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&seconds| seconds > 0)
        .map(|seconds| Duration::from_secs(seconds.min(120)))
        .unwrap_or(default)
        .min(limit.unwrap_or(Duration::MAX))
}

pub(crate) fn query_timeout(limit: Option<Duration>) -> Duration {
    configured_timeout(
        std::env::var("AGYRS_LSP_QUERY_TIMEOUT_SECS")
            .ok()
            .as_deref(),
        limit,
        DEFAULT_QUERY_TIMEOUT,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StartTimeout {
    pub(crate) initial: Duration,
    pub(crate) maximum: Duration,
}

impl StartTimeout {
    pub(crate) fn for_language(language: LspLanguage) -> Self {
        let configured = std::env::var("AGYRS_LSP_START_TIMEOUT_SECS").ok();
        Self::from_setting(language, configured.as_deref())
    }

    fn from_setting(language: LspLanguage, setting: Option<&str>) -> Self {
        let (initial, maximum) = if language == LspLanguage::Rust {
            (RUST_START_TIMEOUT, RUST_PROGRESS_LIMIT)
        } else {
            (DEFAULT_START_TIMEOUT, DEFAULT_START_TIMEOUT)
        };
        let bounded = |default| configured_timeout(setting, None, default);
        Self {
            initial: bounded(initial),
            maximum: bounded(maximum),
        }
    }

    pub(crate) fn can_extend(self, last_activity: Option<tokio::time::Instant>) -> bool {
        self.maximum > self.initial
            && last_activity.is_some_and(|at| at.elapsed() <= RECENT_PROGRESS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_timeouts_preserve_caller_caps_and_invalid_defaults() {
        let cap = Duration::from_secs(40);
        let parse = |value, limit| configured_timeout(value, limit, DEFAULT_QUERY_TIMEOUT);
        for value in [None, Some("0"), Some("bad")] {
            assert_eq!(parse(value, None), DEFAULT_QUERY_TIMEOUT);
            assert_eq!(parse(value, Some(cap)), DEFAULT_QUERY_TIMEOUT);
            assert_eq!(
                parse(value, Some(Duration::from_secs(2))),
                Duration::from_secs(2)
            );
        }
        assert_eq!(parse(Some("999"), None), Duration::from_secs(120));
        assert_eq!(parse(Some(" 30 "), Some(cap)), Duration::from_secs(30));
        assert_eq!(parse(Some("75"), Some(cap)), cap);
    }

    #[test]
    fn rust_startup_renews_only_on_recent_progress_and_honors_caps() {
        let rust = |value| StartTimeout::from_setting(LspLanguage::Rust, value);
        let budget = rust(None);
        assert_eq!(budget.initial, Duration::from_secs(60));
        assert_eq!(budget.maximum, Duration::from_secs(90));
        let now = tokio::time::Instant::now();
        assert!(!budget.can_extend(None));
        assert!(!budget.can_extend(Some(now - Duration::from_secs(16))));
        assert!(budget.can_extend(Some(now)));
        assert_eq!(rust(Some("bad")), budget);
        let shorter = rust(Some("5"));
        assert_eq!(shorter.initial, Duration::from_secs(5));
        assert!(!shorter.can_extend(Some(now)));
        let ts = StartTimeout::from_setting(LspLanguage::TypeScript, None);
        assert_eq!(ts.maximum, Duration::from_secs(35));
        assert!(!ts.can_extend(Some(now)));
    }
}
