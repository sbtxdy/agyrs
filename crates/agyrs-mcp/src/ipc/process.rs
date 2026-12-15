//! Shared process identity checks for CLI routing, hooks and supervisor discovery.
use agyrs_win32::win32::{is_owned_pid_alive, is_same_process_alive, process_start_ms};

/// Prefer the exact Windows creation time. Older records have only the publisher's
/// wall clock, which may predate the observed process start slightly due to skew.
pub fn is_owned_process_record_alive(
    pid: u32,
    created_at_ms: u64,
    creation_100ns: Option<u64>,
) -> bool {
    is_owned_process_record_alive_with(
        pid,
        created_at_ms,
        creation_100ns,
        is_owned_pid_alive,
        is_same_process_alive,
        process_start_ms,
    )
}

fn is_owned_process_record_alive_with(
    pid: u32,
    created_at_ms: u64,
    creation_100ns: Option<u64>,
    owned_alive: impl FnOnce(u32) -> bool,
    same_alive: impl FnOnce(u32, u64) -> bool,
    start_ms_fn: impl FnOnce(u32) -> Option<u64>,
) -> bool {
    const PID_REUSE_CLOCK_SKEW_MS: u64 = 2_000;
    if let Some(expected) = creation_100ns.filter(|&v| v != 0) {
        return same_alive(pid, expected);
    }
    if !owned_alive(pid) {
        return false;
    }
    if created_at_ms == 0 {
        return true;
    }
    !start_ms_fn(pid)
        .is_some_and(|start_ms| start_ms > created_at_ms.saturating_add(PID_REUSE_CLOCK_SKEW_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_record_reclaimed_when_owned_pid_returns_false_on_elevated_reuse() {
        assert!(!is_owned_process_record_alive_with(
            10348,
            10_000,
            None,
            |_| false,
            |_, _| unreachable!("legacy path uses owned_alive"),
            |_| None,
        ));
    }

    #[test]
    fn legacy_record_detects_same_user_pid_reuse_via_start_ms() {
        let legacy = |created, owned, start| {
            is_owned_process_record_alive_with(
                42,
                created,
                None,
                |_| owned,
                |_, _| unreachable!("legacy path"),
                |_| start,
            )
        };
        assert!(!legacy(10_000, true, Some(12_500)));
        assert!(legacy(10_000, true, Some(11_000)));
        assert!(legacy(0, true, Some(1_700_000_000_000)));
        assert!(!legacy(0, false, None));
    }

    #[test]
    fn creation_100ns_record_uses_exact_process_identity() {
        for expected in [true, false] {
            let alive = is_owned_process_record_alive_with(
                42,
                10_000,
                Some(999_111),
                |_| unreachable!("creation_100ns skips owned_alive"),
                |pid, ts| {
                    assert_eq!((pid, ts), (42, 999_111));
                    expected
                },
                |_| unreachable!("creation_100ns skips start_ms"),
            );
            assert_eq!(alive, expected);
        }
    }
}
