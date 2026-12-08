//! Tier 2 host/WSL environment discovery, child environment construction and POSIX quoting.

mod child_env;
mod detect;
mod path_cache;
mod path_stat;
mod registry_path;
mod windows_tools;
mod wsl;

pub use child_env::{
    BuiltEnv, COMMAND_SCRIPT_ENV, COMMAND_SOURCE_ENV, WSL_FORWARDED_ENV, build_child_env,
    build_child_env_from, merge_extra_env_case_insensitive, merge_wsl_extra_env,
};
pub use detect::{
    BashCandidate, BashDetection, DetectError, GIT_FOR_WINDOWS_URL, MSYS_SUBDIRS,
    PythonAliasStatus, RuntimeKind, detect_bash, detect_pwsh, detect_python, direct_git_bash,
    find_in_path, has_windowsapps_on_path, inspect_windowsapps_python_alias,
    invalidate_runtime_by_path, invalidate_runtime_path, is_git_bin_bash_wrapper,
    is_windowsapps_dir, is_wsl_bash_path,
};
pub use path_cache::{
    DirectResolveMode, clear_direct_exec_cache, invalidate_direct_exec_path,
    resolve_direct_executable,
};
pub use path_stat::{PathKindInfo, StatError, filesystem_root, is_network_path, shared_stat_info};
pub use registry_path::{
    append_path_entries, cached_registry_paths, collect_process_path_entries,
    effective_process_path, missing_registry_path_entries,
    missing_registry_path_entries_for_process,
};
pub use windows_tools::{system_tool, system32_dir, windows_root, wsl_executable};
pub use wsl::{
    CachedWslDistroInfo, WslContext, WslDistroRow, WslDoctorInfo, WslError, WslProbeResult,
    build_wsl_launcher_env, cached_wsl_distro_info, decode_wsl_output, invalidate_wsl_probe_cache,
    list_wsl_distros, parse_guest_probe_json, parse_wsl_distro_list, probe_wsl,
    probe_wsl_for_distro, select_wsl_distro, translate_wsl_cwd_candidate,
};

/// Single-quote a value for safe POSIX `sh` / Bash argv embedding (`'` -> `'\''`).
pub fn bash_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

type FlightTable<K, T, E> = parking_lot::Mutex<
    std::collections::HashMap<K, tokio::sync::watch::Receiver<Option<Result<T, E>>>>,
>;

#[derive(Clone, Copy)]
struct FlightOps<E> {
    cancelled: fn() -> E,
    timeout: fn() -> E,
    retryable: fn(&E) -> bool,
}

struct FlightGuard<K: Eq + std::hash::Hash + 'static, T: 'static, E: 'static> {
    table: &'static FlightTable<K, T, E>,
    key: Option<K>,
}

impl<K: Eq + std::hash::Hash + 'static, T: 'static, E: 'static> Drop for FlightGuard<K, T, E> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.table.lock().remove(&key);
        }
    }
}

/// Coalesce concurrent async calls sharing `key` so only one probe runs in flight at a time.
/// Followers respect their own `timeout` and `cancel`, retrying if the leader fails with a
/// caller-scoped error (`ops.retryable`).
async fn coalesce_in_flight<K, T, E, F, Fut>(
    table: &'static FlightTable<K, T, E>,
    key: K,
    timeout: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
    ops: FlightOps<E>,
    run: F,
) -> Result<T, E>
where
    K: Eq + std::hash::Hash + Clone + 'static,
    T: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
    F: Fn(std::time::Duration, tokio_util::sync::CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err((ops.cancelled)());
        }
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return Err((ops.timeout)());
        }
        let slot = {
            let mut guard = table.lock();
            if let Some(rx) = guard.get(&key) {
                Err(rx.clone())
            } else {
                let (tx, rx) = tokio::sync::watch::channel(None);
                guard.insert(key.clone(), rx);
                Ok(tx)
            }
        };
        match slot {
            Ok(tx) => {
                let _guard = FlightGuard {
                    table,
                    key: Some(key),
                };
                let result = run(rem, cancel.clone()).await;
                drop(_guard);
                let _ = tx.send(Some(result.clone()));
                return result;
            }
            Err(mut rx) => {
                let waited = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err((ops.cancelled)()),
                    () = tokio::time::sleep(rem) => return Err((ops.timeout)()),
                    res = rx.wait_for(Option::is_some) => res.ok().and_then(|v| v.clone()),
                };
                if let Some(res) = waited
                    && !matches!(&res, Err(err) if (ops.retryable)(err))
                {
                    return res;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, LazyLock};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn quotes_plain_empty_and_special_bash_strings() {
        assert_eq!(bash_single_quote(""), "''");
        assert_eq!(bash_single_quote("hello"), "'hello'");
        assert_eq!(bash_single_quote("a b\tc"), "'a b\tc'");
        assert_eq!(bash_single_quote("it's"), "'it'\\''s'");
        assert_eq!(bash_single_quote("'''"), "''\\'''\\'''\\'''");
        assert_eq!(
            bash_single_quote("$HOME `id` \"x\" \\n"),
            "'$HOME `id` \"x\" \\n'"
        );
        assert_eq!(bash_single_quote("中文'路径"), "'中文'\\''路径'");
    }

    #[tokio::test]
    async fn coalesce_in_flight_shares_single_probe_across_concurrent_callers() {
        static TEST_TABLE: LazyLock<FlightTable<String, u32, &'static str>> =
            LazyLock::new(Default::default);
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Notify::new());
        let ops = FlightOps {
            cancelled: || "cancelled",
            timeout: || "timeout",
            retryable: |e| *e == "cancelled" || *e == "timeout",
        };

        let mut handles = Vec::new();
        for _ in 0..4 {
            let calls = Arc::clone(&calls);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                coalesce_in_flight(
                    &TEST_TABLE,
                    "shared-key".to_string(),
                    Duration::from_secs(2),
                    &CancellationToken::new(),
                    ops,
                    |_, _| {
                        let calls = Arc::clone(&calls);
                        let barrier = Arc::clone(&barrier);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            barrier.notified().await;
                            Ok(42)
                        }
                    },
                )
                .await
            }));
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
        barrier.notify_waiters();

        for h in handles {
            assert_eq!(h.await.expect("join"), Ok(42));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
