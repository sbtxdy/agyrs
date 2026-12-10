//! MCP workspace `roots/list` resolver with adaptive TTL caching (3s base, 60s with
//! `capabilities.roots.listChanged`), local-first stat submission, generation invalidation,
//! and fallback warning deduplication.

use super::workspace_roots::collect_roots;
use super::workspace_select::{
    SessionDefaultRootState, WorkspaceOutcome, WorkspaceSelectInput, root_dedup_key,
    select_workspace_with,
};
use crate::env::shared_stat_info;
use crate::session::{WorkspaceDefault, WorkspaceError, WorkspaceFuture, WorkspaceProvider};
use crate::shared::limits::{
    ROOTS_CACHE_TTL_MS, ROOTS_LIST_CHANGED_CACHE_TTL_MS, ROOTS_TIMEOUT_MS,
};
use crate::shared::settings::{configured_default_cwd, is_cwd_required};
use crate::shared::win_path::is_network_path;
use agyrs_core::paths::file_uri_to_path;
use parking_lot::{Mutex, RwLock};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// Boxed future returning raw URI strings from a client `roots/list` call.
pub type RootsFetcherFuture = Pin<Box<dyn Future<Output = Result<Vec<String>, String>> + Send>>;

/// Async callback fetching workspace root URIs from the connected MCP client.
pub type RootsFetcher =
    Arc<dyn Fn(Duration, CancellationToken) -> RootsFetcherFuture + Send + Sync>;

#[derive(Debug, Clone)]
enum LookupSignal {
    Pending,
    Completed(WorkspaceOutcome),
    Superseded,
    Closed,
}

struct CachedEntry {
    outcome: WorkspaceOutcome,
    cached_at: Instant,
    ttl_override: Option<Duration>,
}

struct InFlightLookup {
    generation: u64,
    cancel: CancellationToken,
    done_tx: watch::Sender<LookupSignal>,
    done_rx: watch::Receiver<LookupSignal>,
}

#[derive(Debug, Clone, Default)]
struct FallbackEnvOverrides {
    default_cwd: Option<String>,
    require_cwd: Option<bool>,
}

struct ResolverState {
    closed: bool,
    generation: u64,
    cached: Option<CachedEntry>,
    inflight: Option<Arc<InFlightLookup>>,
    warned_fallback: Option<String>,
    env_overrides: FallbackEnvOverrides,
}

struct ResolverInner {
    published_roots: watch::Sender<Vec<PathBuf>>,
    fetcher: RootsFetcher,
    explicit_workspace: Option<PathBuf>,
    plugin_root: Option<PathBuf>,
    session_default_root: RwLock<SessionDefaultRootState>,
    supports_roots: AtomicBool,
    roots_list_changed: AtomicBool,
    ttl: Duration,
    list_changed_ttl: Duration,
    roots_timeout: Duration,
    state: Mutex<ResolverState>,
}

impl ResolverInner {
    fn read_fallback_env(&self) -> (String, bool) {
        let ov = self.state.lock().env_overrides.clone();
        let default_cwd = ov.default_cwd.unwrap_or_else(configured_default_cwd);
        let require_cwd = ov.require_cwd.unwrap_or_else(is_cwd_required);
        (default_cwd, require_cwd)
    }

    fn select_workspace_outcome(
        &self,
        available: Option<PathBuf>,
        fallback_reason: &str,
    ) -> WorkspaceOutcome {
        let (configured_default, require_cwd) = self.read_fallback_env();
        let (session_default_root, ambiguous_session_roots) =
            match &*self.session_default_root.read() {
                SessionDefaultRootState::Unset => (None, Vec::new()),
                SessionDefaultRootState::Single(path) => (Some(path.clone()), Vec::new()),
                SessionDefaultRootState::Ambiguous(roots) => (None, roots.clone()),
            };
        select_workspace_with(WorkspaceSelectInput {
            available,
            explicit_workspace: self.explicit_workspace.as_deref(),
            session_default_root: session_default_root.as_deref(),
            ambiguous_session_roots: &ambiguous_session_roots,
            plugin_root: self.plugin_root.as_deref(),
            fallback_reason,
            configured_default: &configured_default,
            require_cwd,
        })
    }
}

/// Session-scoped MCP workspace resolver implementing [`WorkspaceProvider`].
#[derive(Clone)]
pub struct McpWorkspaceResolver {
    inner: Arc<ResolverInner>,
}

impl McpWorkspaceResolver {
    /// Construct a resolver backed by `fetcher` with standard 3s/60s TTLs and 2.5s lookup deadline.
    pub fn new(fetcher: RootsFetcher, supports_roots: bool) -> Self {
        Self::with_ttls(
            fetcher,
            supports_roots,
            Duration::from_millis(ROOTS_CACHE_TTL_MS),
            Duration::from_millis(ROOTS_LIST_CHANGED_CACHE_TTL_MS),
            Duration::from_millis(ROOTS_TIMEOUT_MS),
        )
    }

    /// Construct a resolver with explicit base TTL, `roots.listChanged` TTL, and lookup timeout.
    pub fn with_ttls(
        fetcher: RootsFetcher,
        supports_roots: bool,
        ttl: Duration,
        list_changed_ttl: Duration,
        roots_timeout: Duration,
    ) -> Self {
        Self::with_ttls_and_workspace(
            fetcher,
            supports_roots,
            ttl,
            list_changed_ttl,
            roots_timeout,
            None,
        )
    }

    /// Construct a resolver with explicit TTLs, lookup timeout, and optional static `--workspace`.
    pub fn with_ttls_and_workspace(
        fetcher: RootsFetcher,
        supports_roots: bool,
        ttl: Duration,
        list_changed_ttl: Duration,
        roots_timeout: Duration,
        explicit_workspace: Option<PathBuf>,
    ) -> Self {
        Self::with_ttls_workspace_and_plugin(
            fetcher,
            supports_roots,
            ttl,
            list_changed_ttl,
            roots_timeout,
            explicit_workspace,
            None,
        )
    }

    /// Construct a resolver with explicit TTLs, lookup timeout, optional `--workspace`, and `plugin_root`.
    pub fn with_ttls_workspace_and_plugin(
        fetcher: RootsFetcher,
        supports_roots: bool,
        ttl: Duration,
        list_changed_ttl: Duration,
        roots_timeout: Duration,
        explicit_workspace: Option<PathBuf>,
        plugin_root: Option<PathBuf>,
    ) -> Self {
        Self {
            inner: Arc::new(ResolverInner {
                published_roots: watch::channel(explicit_workspace.iter().cloned().collect()).0,
                fetcher,
                explicit_workspace,
                plugin_root,
                session_default_root: RwLock::new(SessionDefaultRootState::Unset),
                supports_roots: AtomicBool::new(supports_roots),
                roots_list_changed: AtomicBool::new(false),
                ttl,
                list_changed_ttl,
                roots_timeout,
                state: Mutex::new(ResolverState {
                    closed: false,
                    generation: 0,
                    cached: None,
                    inflight: None,
                    warned_fallback: None,
                    env_overrides: FallbackEnvOverrides::default(),
                }),
            }),
        }
    }

    fn clear_cached_selection(&self) {
        let mut st = self.inner.state.lock();
        st.cached = None;
        st.warned_fallback = None;
    }

    /// Set or clear the session-inferred single default root fallback.
    pub fn set_session_default_root(&self, root: Option<PathBuf>) {
        let changed = self
            .inner
            .session_default_root
            .write()
            .set_single_or_unset(root);
        if changed {
            self.clear_cached_selection();
        }
    }

    /// Read the currently pinned session-inferred default root fallback, if any.
    pub fn session_default_root(&self) -> Option<PathBuf> {
        self.inner.session_default_root.read().single()
    }

    /// Register session-discovered roots on a shared MCP worker. Single roots pin `Single(r)`;
    /// multiple distinct safe roots transition the fallback state to `Ambiguous(...)`.
    pub fn register_session_roots(&self, roots: &[PathBuf]) {
        let changed = self
            .inner
            .session_default_root
            .write()
            .register_roots(roots, self.inner.plugin_root.as_deref());
        if changed {
            self.clear_cached_selection();
        }
    }

    /// Force the session fallback state to `Ambiguous` for the validated non-empty roots.
    pub fn mark_session_default_root_ambiguous(&self, roots: Vec<PathBuf>) {
        let changed = self
            .inner
            .session_default_root
            .write()
            .mark_ambiguous(roots, self.inner.plugin_root.as_deref());
        if changed {
            self.clear_cached_selection();
        }
    }

    /// Return conflicting session roots when in ambiguous state, or empty otherwise.
    pub fn ambiguous_session_roots(&self) -> Vec<PathBuf> {
        self.inner.session_default_root.read().ambiguous()
    }

    /// Update client MCP `capabilities.roots` support and `listChanged` notification support.
    pub fn set_roots_capabilities(&self, supported: bool, list_changed: bool) {
        self.inner
            .roots_list_changed
            .store(supported && list_changed, Ordering::Release);
        let prev = self.inner.supports_roots.swap(supported, Ordering::AcqRel);
        if prev != supported {
            self.invalidate();
        }
    }

    /// Returns `true` when the connected client declared `capabilities.roots.listChanged: true`.
    pub fn roots_list_changed(&self) -> bool {
        self.inner.roots_list_changed.load(Ordering::Acquire)
    }

    fn cache_ttl_for(&self, outcome: &WorkspaceOutcome) -> Duration {
        if outcome.fallback_reason.is_none() && self.roots_list_changed() {
            self.inner.list_changed_ttl
        } else {
            self.inner.ttl
        }
    }

    pub fn subscribe_roots(&self) -> watch::Receiver<Vec<PathBuf>> {
        self.inner.published_roots.subscribe()
    }

    /// Pre-populate published roots and warm the workspace cache using `self.inner.ttl` when no
    /// explicit `--workspace` is pinned, avoiding a cold-start `roots/list` round-trip.
    pub fn seed_published_roots(&self, roots: Vec<PathBuf>) {
        if self.inner.explicit_workspace.is_some() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut valid_roots = Vec::new();
        for root in roots {
            if !root.is_dir() {
                continue;
            }
            if seen.insert(root_dedup_key(&root)) {
                valid_roots.push(root);
            }
        }
        if valid_roots.is_empty() {
            return;
        }
        let outcome = self
            .inner
            .select_workspace_outcome(Some(valid_roots[0].clone()), "");
        let mut st = self.inner.state.lock();
        if st.closed {
            return;
        }
        st.warned_fallback = None;
        self.inner.published_roots.send_replace(valid_roots);
        st.cached = Some(CachedEntry {
            outcome,
            cached_at: Instant::now(),
            ttl_override: Some(self.inner.ttl),
        });
    }

    /// Configured shared deadline for `roots/list` and root directory verification.
    pub fn roots_timeout(&self) -> Duration {
        self.inner.roots_timeout
    }

    /// Deduplicate session-level fallback warnings by `(path, fallback_reason, configured)`.
    pub fn should_warn_fallback(
        &self,
        path: &Path,
        fallback_reason: &str,
        configured: bool,
    ) -> bool {
        let key = format!("{}|{}|{}", path.display(), fallback_reason, configured);
        let mut st = self.inner.state.lock();
        if st.warned_fallback.as_deref() == Some(key.as_str()) {
            return false;
        }
        st.warned_fallback = Some(key);
        true
    }

    fn reset_state(&self, mark_closed: bool, signal: LookupSignal) {
        let old = {
            let mut st = self.inner.state.lock();
            if mark_closed {
                st.closed = true;
            }
            st.generation = st.generation.wrapping_add(1);
            st.cached = None;
            self.inner.published_roots.send_if_modified(|roots| {
                let current: Vec<_> = self.inner.explicit_workspace.iter().cloned().collect();
                if *roots == current {
                    return false;
                }
                *roots = current;
                true
            });
            st.warned_fallback = None;
            st.inflight.take()
        };
        if let Some(inflight) = old {
            inflight.cancel.cancel();
            let _ = inflight.done_tx.send(signal);
        }
    }

    /// Invalidate cached workspace roots, increment the lookup generation, abort any in-flight
    /// query, and reset fallback warning deduplication.
    pub fn invalidate(&self) {
        self.reset_state(false, LookupSignal::Superseded);
    }

    /// Permanently close this resolver and immediately abort any in-flight lookup.
    pub fn close(&self) {
        self.reset_state(true, LookupSignal::Closed);
    }

    fn resolve_local_outcome(
        &self,
        cancel: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> Result<WorkspaceOutcome, WorkspaceError> {
        if shutdown.is_cancelled() {
            return Err(WorkspaceError::Closed);
        }
        if cancel.is_cancelled() {
            return Err(WorkspaceError::Cancelled);
        }
        let is_closed = self.inner.state.lock().closed;
        if is_closed {
            return Err(WorkspaceError::Closed);
        }
        Ok(self
            .inner
            .select_workspace_outcome(None, "The client supplied no workspace roots."))
    }

    fn finish_resolve_default(
        &self,
        outcome: WorkspaceOutcome,
        from_fresh_lookup: bool,
    ) -> WorkspaceDefault {
        let freshly_verified = from_fresh_lookup
            && outcome.fallback_reason.is_none()
            && !is_network_path(&outcome.path.to_string_lossy());
        let warn_fallback = if !outcome.cwd_required
            && let Some(ref reason) = outcome.fallback_reason
        {
            self.should_warn_fallback(&outcome.path, reason, outcome.configured)
        } else {
            false
        };
        outcome.into_default(warn_fallback, freshly_verified)
    }

    /// Resolve the default workspace directory for diagnostics without consuming the session's
    /// first-fallback execution warning.
    pub async fn resolve_for_diagnostic(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> Result<WorkspaceDefault, WorkspaceError> {
        let (outcome, _) = self.resolve_raw(timeout, cancel, shutdown).await?;
        Ok(outcome.into_default(false, false))
    }

    /// Resolve the local fallback workspace for diagnostics without issuing `roots/list` or
    /// consuming the session's first-fallback execution warning.
    pub async fn resolve_for_diagnostic_no_roots(
        &self,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> Result<WorkspaceDefault, WorkspaceError> {
        let outcome = self.resolve_local_outcome(&cancel, &shutdown)?;
        Ok(outcome.into_default(false, false))
    }

    /// Resolve the diagnostic workspace directory, querying `roots/list` with the standard
    /// `roots_timeout + 500ms` budget only when `allow_roots` is `true`.
    pub async fn resolve_for_diagnostic_with_roots(
        &self,
        allow_roots: bool,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> Result<WorkspaceDefault, WorkspaceError> {
        if allow_roots {
            let timeout = self
                .roots_timeout()
                .saturating_add(Duration::from_millis(500));
            self.resolve_for_diagnostic(timeout, cancel, shutdown).await
        } else {
            self.resolve_for_diagnostic_no_roots(cancel, shutdown).await
        }
    }

    async fn resolve_raw(
        &self,
        caller_timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> Result<(WorkspaceOutcome, bool), WorkspaceError> {
        let caller_deadline = Instant::now() + caller_timeout;

        loop {
            if shutdown.is_cancelled() {
                return Err(WorkspaceError::Closed);
            }
            if cancel.is_cancelled() {
                return Err(WorkspaceError::Cancelled);
            }
            if !self.inner.supports_roots.load(Ordering::Acquire) {
                return Ok((self.resolve_local_outcome(&cancel, &shutdown)?, false));
            }

            let mut rx = {
                let mut st = self.inner.state.lock();
                if st.closed {
                    return Err(WorkspaceError::Closed);
                }
                if let Some(ref entry) = st.cached
                    && entry.cached_at.elapsed()
                        < entry
                            .ttl_override
                            .unwrap_or_else(|| self.cache_ttl_for(&entry.outcome))
                {
                    return Ok((entry.outcome.clone(), false));
                }
                if let Some(ref inflight) = st.inflight {
                    inflight.done_rx.clone()
                } else {
                    let (done_tx, done_rx) = watch::channel(LookupSignal::Pending);
                    let lookup = Arc::new(InFlightLookup {
                        generation: st.generation,
                        cancel: CancellationToken::new(),
                        done_tx,
                        done_rx: done_rx.clone(),
                    });
                    st.inflight = Some(Arc::clone(&lookup));
                    let inner = Arc::clone(&self.inner);
                    tokio::spawn(async move {
                        run_lookup(inner, lookup).await;
                    });
                    done_rx
                }
            };

            let remaining = caller_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WorkspaceError::Timeout);
            }

            let signal = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Err(WorkspaceError::Closed),
                () = cancel.cancelled() => return Err(WorkspaceError::Cancelled),
                () = tokio::time::sleep(remaining) => return Err(WorkspaceError::Timeout),
                res = rx.wait_for(|sig| !matches!(sig, LookupSignal::Pending)) => {
                    match res {
                        Ok(guard) => guard.clone(),
                        Err(_) => LookupSignal::Superseded,
                    }
                }
            };

            match signal {
                LookupSignal::Completed(outcome) => return Ok((outcome, true)),
                LookupSignal::Closed => return Err(WorkspaceError::Closed),
                LookupSignal::Superseded | LookupSignal::Pending => continue,
            }
        }
    }
}

impl WorkspaceProvider for McpWorkspaceResolver {
    fn resolve_default(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> WorkspaceFuture<'_> {
        Box::pin(async move {
            let (outcome, from_fresh_lookup) = self.resolve_raw(timeout, cancel, shutdown).await?;
            Ok(self.finish_resolve_default(outcome, from_fresh_lookup))
        })
    }

    fn resolve_default_no_roots(
        &self,
        _timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> WorkspaceFuture<'_> {
        Box::pin(async move {
            let outcome = self.resolve_local_outcome(&cancel, &shutdown)?;
            Ok(self.finish_resolve_default(outcome, false))
        })
    }
}

async fn run_lookup(inner: Arc<ResolverInner>, lookup: Arc<InFlightLookup>) {
    let deadline = Instant::now() + inner.roots_timeout;
    let mut fallback_reason = "The client workspace lookup did not complete.".to_string();
    let mut verified_roots = Vec::new();

    let remaining_for_rpc = deadline.saturating_duration_since(Instant::now());
    let rpc_res = tokio::select! {
        biased;
        () = lookup.cancel.cancelled() => None,
        () = tokio::time::sleep(remaining_for_rpc) => None,
        res = (inner.fetcher)(remaining_for_rpc, lookup.cancel.clone()) => Some(res),
    };

    if let Some(Ok(uris)) = rpc_res
        && !lookup.cancel.is_cancelled()
    {
        fallback_reason = if uris.is_empty() {
            "The client supplied no workspace roots.".to_string()
        } else {
            "No client workspace root could be verified as a directory.".to_string()
        };

        let stat_budget = deadline.saturating_duration_since(Instant::now());
        if !stat_budget.is_zero() {
            let receivers: Vec<oneshot::Receiver<Option<PathBuf>>> = uris
                .iter()
                .filter_map(|uri| file_uri_to_path(uri))
                .map(|path| {
                    let (tx, rx) = oneshot::channel();
                    let check_cancel = lookup.cancel.clone();
                    tokio::spawn(async move {
                        let verified =
                            match shared_stat_info(path.clone(), stat_budget, check_cancel).await {
                                Ok(Some(info)) if info.is_dir => Some(path),
                                _ => None,
                            };
                        let _ = tx.send(verified);
                    });
                    rx
                })
                .collect();

            verified_roots = collect_roots(
                receivers,
                deadline,
                &lookup.cancel,
                inner.published_roots.receiver_count() != 0,
            )
            .await;
        }
    }

    lookup.cancel.cancel();
    let outcome = inner.select_workspace_outcome(verified_roots.first().cloned(), &fallback_reason);

    let signal = {
        let mut st = inner.state.lock();
        if st.closed {
            LookupSignal::Closed
        } else if st.generation != lookup.generation {
            LookupSignal::Superseded
        } else {
            if st
                .inflight
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &lookup))
            {
                st.inflight = None;
            }
            if outcome.fallback_reason.is_none() {
                st.warned_fallback = None;
            }
            inner.published_roots.send_if_modified(|roots| {
                if *roots == verified_roots {
                    return false;
                }
                *roots = verified_roots;
                true
            });
            st.cached = Some(CachedEntry {
                outcome: outcome.clone(),
                cached_at: Instant::now(),
                ttl_override: None,
            });
            LookupSignal::Completed(outcome)
        }
    };

    let _ = lookup.done_tx.send(signal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    impl McpWorkspaceResolver {
        pub(crate) fn set_fallback_env_for_test(
            &self,
            default_cwd: Option<String>,
            require_cwd: Option<bool>,
        ) {
            let mut st = self.inner.state.lock();
            st.env_overrides = FallbackEnvOverrides {
                default_cwd,
                require_cwd,
            };
        }
    }

    fn select_workspace(
        available: Option<PathBuf>,
        explicit_workspace: Option<&Path>,
        fallback_reason: &str,
    ) -> WorkspaceOutcome {
        select_workspace_with(WorkspaceSelectInput {
            available,
            explicit_workspace,
            session_default_root: None,
            ambiguous_session_roots: &[],
            plugin_root: None,
            fallback_reason,
            configured_default: &configured_default_cwd(),
            require_cwd: is_cwd_required(),
        })
    }

    #[test]
    fn decodes_file_uris_across_drive_localhost_unc_and_utf8() {
        assert_eq!(
            file_uri_to_path("file:///D:/repo"),
            Some(PathBuf::from(r"D:\repo"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/D:/repo/sub"),
            Some(PathBuf::from(r"D:\repo\sub"))
        );
        assert_eq!(
            file_uri_to_path("file:///d%3A/my%20repo/%E4%B8%AD%E6%96%87"),
            Some(PathBuf::from(r"d:\my repo\中文"))
        );
        assert_eq!(file_uri_to_path("file:///D:"), Some(PathBuf::from(r"D:\")));
        assert_eq!(
            file_uri_to_path("file://server/share/dir"),
            Some(PathBuf::from(r"\\server\share\dir"))
        );
        assert_eq!(file_uri_to_path("file:///unix/no/drive"), None);
        assert_eq!(file_uri_to_path("https://example.com/repo"), None);
        assert_eq!(file_uri_to_path("file:///D:/bad%2"), None);
        assert_eq!(file_uri_to_path("file:///D:/bad%FF"), None);
        assert_eq!(file_uri_to_path("file:///D:/bad%2Fsep"), None);
        assert_eq!(file_uri_to_path("file:///D:/bad%00nul"), None);
    }

    #[tokio::test]
    async fn caches_within_ttl_invalidates_and_short_circuits_when_unsupported() {
        let dir_a = std::env::temp_dir().join(format!("gbm-ws-a-{}", uuid::Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("gbm-ws-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let uri_a = format!("file:///{}", dir_a.to_string_lossy().replace('\\', "/"));
        let uri_b = format!("file:///{}", dir_b.to_string_lossy().replace('\\', "/"));

        let calls = Arc::new(AtomicUsize::new(0));
        let active_uri = Arc::new(Mutex::new(uri_a));
        let calls_ref = Arc::clone(&calls);
        let uri_ref = Arc::clone(&active_uri);
        let fetcher: RootsFetcher = Arc::new(move |_timeout, _cancel| {
            let c = calls_ref.fetch_add(1, Ordering::SeqCst);
            let uri = uri_ref.lock().clone();
            Box::pin(async move {
                let _ = c;
                Ok(vec![uri])
            })
        });

        let resolver = McpWorkspaceResolver::with_ttls(
            fetcher,
            true,
            Duration::from_secs(3),
            Duration::from_secs(60),
            Duration::from_secs(2),
        );

        let first = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first.path, dir_a);
        assert!(first.fallback_reason.is_none());
        assert!(first.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Cached hit does not invoke fetcher again and is not marked freshly_verified.
        let second = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(second.path, dir_a);
        assert!(!second.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Invalidation switches immediately to dir_b.
        *active_uri.lock() = uri_b;
        resolver.invalidate();
        let third = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(third.path, dir_b);
        assert!(third.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Disabling roots capability permanently short-circuits without calling fetcher.
        resolver.set_roots_capabilities(false, false);
        let fallback = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(fallback.fallback_reason.is_some());
        assert!(fallback.warn_fallback);
        assert!(!fallback.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Second fallback call with identical reason/path deduplicates the warning.
        let fallback2 = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!fallback2.warn_fallback);

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[tokio::test]
    async fn collects_ready_later_root_when_earlier_root_stalls_past_deadline() {
        let (_tx_stall, rx_stall) = oneshot::channel::<Option<PathBuf>>();
        let (tx_ready, rx_ready) = oneshot::channel::<Option<PathBuf>>();
        let expected = PathBuf::from(r"D:\valid-local-root");
        tx_ready.send(Some(expected.clone())).unwrap();

        let available = collect_roots(
            vec![rx_stall, rx_ready],
            Instant::now() + Duration::from_millis(40),
            &CancellationToken::new(),
            false,
        )
        .await
        .into_iter()
        .next();

        assert_eq!(available, Some(expected.clone()));
        let outcome = select_workspace(available, None, "fallback");
        assert_eq!(outcome.path, expected);
        assert!(outcome.fallback_reason.is_none());

        let explicit = PathBuf::from(r"D:\explicit-workspace");
        let fallback_explicit = select_workspace(None, Some(&explicit), "fallback");
        assert_eq!(fallback_explicit.path, explicit);
        assert!(fallback_explicit.configured);
        assert!(fallback_explicit.fallback_reason.is_none());
    }

    #[tokio::test]
    async fn list_changed_extends_verified_ttl_invalidates_immediately_and_keeps_short_fallback_ttl()
     {
        let dir_a = std::env::temp_dir().join(format!("gbm-ws-lc-a-{}", uuid::Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("gbm-ws-lc-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let uri_a = format!("file:///{}", dir_a.to_string_lossy().replace('\\', "/"));
        let uri_b = format!("file:///{}", dir_b.to_string_lossy().replace('\\', "/"));

        let calls = Arc::new(AtomicUsize::new(0));
        let active_uris = Arc::new(Mutex::new(vec![uri_a.clone()]));
        let calls_ref = Arc::clone(&calls);
        let uris_ref = Arc::clone(&active_uris);
        let fetcher: RootsFetcher = Arc::new(move |_timeout, _cancel| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let uris = uris_ref.lock().clone();
            Box::pin(async move { Ok(uris) })
        });

        let resolver = McpWorkspaceResolver::with_ttls(
            fetcher,
            true,
            Duration::from_millis(30),
            Duration::from_secs(5),
            Duration::from_secs(2),
        );
        assert!(!resolver.roots_list_changed());

        // Without `listChanged`, base 30ms TTL expires and re-fetches.
        let first = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first.path, dir_a);
        assert!(first.fallback_reason.is_none());
        assert!(first.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(55)).await;
        let expired = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(expired.path, dir_a);
        assert!(expired.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // With `listChanged: true`, verified roots stay cached past base TTL.
        resolver.set_roots_capabilities(true, true);
        assert!(resolver.roots_list_changed());
        tokio::time::sleep(Duration::from_millis(55)).await;
        let cached = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(cached.path, dir_a);
        assert!(!cached.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Explicit invalidation still forces immediate re-fetch despite extended TTL.
        *active_uris.lock() = vec![uri_b];
        resolver.invalidate();
        let after_inv = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(after_inv.path, dir_b);
        assert!(after_inv.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Fallback outcome (empty roots) must keep the short 30ms TTL so recovery is fast.
        *active_uris.lock() = Vec::new();
        resolver.invalidate();
        let fallback = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(fallback.fallback_reason.is_some());
        assert!(!fallback.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        *active_uris.lock() = vec![uri_a];
        tokio::time::sleep(Duration::from_millis(55)).await;
        let recovered = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(recovered.path, dir_a);
        assert!(recovered.fallback_reason.is_none());
        assert!(recovered.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 5);

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[tokio::test]
    async fn no_roots_resolution_enforces_cwd_required_and_deduplicates_fallback_warning() {
        let dir_root = std::env::temp_dir().join(format!("gbm-ws-nr-r-{}", uuid::Uuid::new_v4()));
        let dir_def = std::env::temp_dir().join(format!("gbm-ws-nr-d-{}", uuid::Uuid::new_v4()));
        let dir_exp = std::env::temp_dir().join(format!("gbm-ws-nr-e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir_root).unwrap();
        std::fs::create_dir_all(&dir_def).unwrap();
        std::fs::create_dir_all(&dir_exp).unwrap();

        let uri_root = format!("file:///{}", dir_root.to_string_lossy().replace('\\', "/"));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let fetcher: RootsFetcher = Arc::new(move |_timeout, _cancel| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let u = uri_root.clone();
            Box::pin(async move { Ok(vec![u]) })
        });

        let resolver = McpWorkspaceResolver::with_ttls(
            Arc::clone(&fetcher),
            true,
            Duration::from_secs(5),
            Duration::from_secs(60),
            Duration::from_secs(2),
        );

        // Prime the 2025 roots cache with `dir_root`.
        let cached_2025 = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(cached_2025.path, dir_root);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 1. With AGYRS_SHELL_REQUIRE_CWD=1 and no default/explicit workspace, `resolve_default_no_roots`
        //    must enforce cwd_required, never call roots/list, and never leak cached 2025 roots.
        resolver.set_fallback_env_for_test(Some(String::new()), Some(true));
        let req_cwd = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(req_cwd.cwd_required);
        assert!(!req_cwd.warn_fallback);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Diagnostic local resolution never triggers roots/list and never consumes the warning.
        resolver
            .set_fallback_env_for_test(Some(dir_def.to_string_lossy().into_owned()), Some(true));
        let diag = resolver
            .resolve_for_diagnostic_no_roots(CancellationToken::new(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(diag.path, dir_def);
        assert!(!diag.warn_fallback);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. AGYRS_SHELL_DEFAULT_CWD resolves locally with first-call fallback warning deduplicated.
        let first_def = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(first_def.path, dir_def);
        assert!(first_def.configured);
        assert!(!first_def.cwd_required);
        assert!(first_def.warn_fallback);
        assert!(first_def.fallback_reason.is_some());

        let second_def = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(second_def.path, dir_def);
        assert!(!second_def.warn_fallback);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 4. Explicit `--workspace` overrides env and needs no fallback warning.
        let exp_resolver = McpWorkspaceResolver::with_ttls_and_workspace(
            fetcher,
            true,
            Duration::from_secs(5),
            Duration::from_secs(60),
            Duration::from_secs(2),
            Some(dir_exp.clone()),
        );
        exp_resolver.set_fallback_env_for_test(Some(String::new()), Some(true));
        let exp_ws = exp_resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(exp_ws.path, dir_exp);
        assert!(exp_ws.configured);
        assert!(!exp_ws.cwd_required);
        assert!(exp_ws.fallback_reason.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir_root);
        let _ = std::fs::remove_dir_all(&dir_def);
        let _ = std::fs::remove_dir_all(&dir_exp);
    }

    #[tokio::test]
    async fn seed_published_roots_warms_cache_dedups_respects_explicit_and_refreshes_after_ttl() {
        let root_a = std::env::temp_dir().join(format!("gbm-ws-seed-a-{}", uuid::Uuid::new_v4()));
        let root_b = std::env::temp_dir().join(format!("gbm-ws-seed-b-{}", uuid::Uuid::new_v4()));
        let root_exp =
            std::env::temp_dir().join(format!("gbm-ws-seed-exp-{}", uuid::Uuid::new_v4()));
        let missing =
            std::env::temp_dir().join(format!("gbm-ws-seed-missing-{}", uuid::Uuid::new_v4()));
        let file_entry =
            std::env::temp_dir().join(format!("gbm-ws-seed-file-{}.txt", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&root_exp).unwrap();
        std::fs::write(&file_entry, b"not-a-dir").unwrap();

        let uri_b = format!("file:///{}", root_b.to_string_lossy().replace('\\', "/"));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let fetcher: RootsFetcher = Arc::new(move |_timeout, _cancel| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let uri = uri_b.clone();
            Box::pin(async move { Ok(vec![uri]) })
        });

        let resolver = McpWorkspaceResolver::with_ttls(
            Arc::clone(&fetcher),
            true,
            Duration::from_millis(45),
            Duration::from_secs(60),
            Duration::from_secs(2),
        );
        resolver.set_roots_capabilities(true, true);
        let rx = resolver.subscribe_roots();

        // 1. Explicit workspace makes seed_published_roots a no-op.
        let exp_resolver = McpWorkspaceResolver::with_ttls_and_workspace(
            Arc::clone(&fetcher),
            true,
            Duration::from_millis(45),
            Duration::from_secs(60),
            Duration::from_secs(2),
            Some(root_exp.clone()),
        );
        let exp_rx = exp_resolver.subscribe_roots();
        exp_resolver.seed_published_roots(vec![root_a.clone()]);
        assert_eq!(*exp_rx.borrow(), vec![root_exp.clone()]);

        // 2. Non-existent paths and regular files alone are a no-op.
        resolver.seed_published_roots(vec![missing.clone(), file_entry.clone()]);
        assert!(rx.borrow().is_empty());

        // 3. Valid roots filter invalid items, deduplicate case/slash variants, publish, and warm cache.
        let dup_a = PathBuf::from(format!(
            "{}/",
            root_a.to_string_lossy().replace('\\', "/").to_uppercase()
        ));
        resolver.seed_published_roots(vec![
            missing,
            file_entry.clone(),
            root_a.clone(),
            dup_a,
            root_b.clone(),
        ]);
        assert_eq!(*rx.borrow(), vec![root_a.clone(), root_b.clone()]);

        let warm = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(warm.path, root_a);
        assert!(warm.fallback_reason.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 4. Even with listChanged=true, seeded cache uses normal `ttl` (45ms) and refreshes via fetcher after expiry.
        tokio::time::sleep(Duration::from_millis(70)).await;
        let refreshed = resolver
            .resolve_default(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(refreshed.path, root_b);
        assert!(refreshed.freshly_verified);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_file(&file_entry);
        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
        let _ = std::fs::remove_dir_all(&root_exp);
    }

    #[tokio::test]
    async fn session_default_root_sets_priority_and_invalidates_cached_fallback() {
        let base = std::env::temp_dir().join(format!("gbm-ws-sdef-{}", uuid::Uuid::new_v4()));
        let dir_sdef = base.join("session_def");
        let dir_def = base.join("env_def");
        std::fs::create_dir_all(&dir_sdef).unwrap();
        std::fs::create_dir_all(&dir_def).unwrap();

        let fetcher: RootsFetcher = Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) }));
        let resolver = McpWorkspaceResolver::with_ttls_workspace_and_plugin(
            fetcher,
            false,
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(2),
            None,
            None,
        );
        resolver
            .set_fallback_env_for_test(Some(dir_def.to_string_lossy().into_owned()), Some(true));
        assert!(resolver.session_default_root().is_none());

        // First resolution uses AGYRS_SHELL_DEFAULT_CWD and caches it.
        let before = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(before.path, dir_def);
        assert!(before.fallback_reason.is_some());

        // Setting session_default_root invalidates cached fallback and takes priority over env default.
        resolver.set_session_default_root(Some(dir_sdef.clone()));
        assert_eq!(resolver.session_default_root().as_ref(), Some(&dir_sdef));
        let after = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(after.path, dir_sdef);
        assert!(after.configured);
        assert!(!after.cwd_required);
        assert!(after.fallback_reason.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn register_session_roots_reuses_single_and_marks_cross_root_ambiguous() {
        let base = std::env::temp_dir().join(format!("gbm-ws-reg-{}", uuid::Uuid::new_v4()));
        let plugin_dir = base.join("plugin");
        let missing = base.join("missing");
        let file_entry = base.join("not_dir.txt");
        let mut roots = Vec::new();
        for idx in 0..10 {
            let dir = base.join(format!("repo-{idx}"));
            std::fs::create_dir_all(&dir).unwrap();
            roots.push(dir);
        }
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(&file_entry, b"x").unwrap();

        let fetcher: RootsFetcher = Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) }));
        let resolver = McpWorkspaceResolver::with_ttls_workspace_and_plugin(
            fetcher,
            false,
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(2),
            None,
            Some(plugin_dir.clone()),
        );
        resolver
            .set_fallback_env_for_test(Some(roots[9].to_string_lossy().into_owned()), Some(false));

        // Unsafe/missing/non-dir inputs are ignored.
        resolver.register_session_roots(&[plugin_dir, missing, file_entry, PathBuf::from(r"C:\")]);
        assert!(resolver.session_default_root().is_none());
        assert!(resolver.ambiguous_session_roots().is_empty());

        // Single safe root pins `Single`, and case/slash variant reuses `Single`.
        resolver.register_session_roots(std::slice::from_ref(&roots[0]));
        assert_eq!(resolver.session_default_root().as_ref(), Some(&roots[0]));
        assert!(resolver.ambiguous_session_roots().is_empty());

        let dup_0 = PathBuf::from(format!(
            "{}/",
            roots[0].to_string_lossy().replace('\\', "/").to_uppercase()
        ));
        resolver.register_session_roots(std::slice::from_ref(&dup_0));
        assert_eq!(resolver.session_default_root().as_ref(), Some(&roots[0]));
        assert!(resolver.ambiguous_session_roots().is_empty());

        let single_out = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(single_out.path, roots[0]);
        assert!(!single_out.cwd_required);

        // Distinct second root transitions to `Ambiguous`, invalidates cached Single, and requires explicit cwd.
        resolver.register_session_roots(std::slice::from_ref(&roots[1]));
        assert!(resolver.session_default_root().is_none());
        assert_eq!(
            resolver.ambiguous_session_roots(),
            vec![roots[0].clone(), roots[1].clone()]
        );

        let amb_out = resolver
            .resolve_default_no_roots(
                Duration::from_secs(2),
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(amb_out.cwd_required);
        assert!(
            amb_out
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("Multiple workspaces are active")),
            "{amb_out:?}"
        );

        // Merging more roots deduplicates and caps at 8.
        resolver.register_session_roots(&roots);
        let capped = resolver.ambiguous_session_roots();
        assert_eq!(capped.len(), 8);

        // Explicit `mark_session_default_root_ambiguous` replaces state (even with 1 remaining valid dir).
        resolver.set_session_default_root(Some(roots[0].clone()));
        assert!(resolver.ambiguous_session_roots().is_empty());
        resolver.mark_session_default_root_ambiguous(vec![
            dup_0,
            roots[2].clone(),
            roots[2].clone(),
        ]);
        assert_eq!(resolver.ambiguous_session_roots().len(), 2);
        resolver.mark_session_default_root_ambiguous(vec![roots[3].clone()]);
        assert_eq!(resolver.ambiguous_session_roots(), vec![roots[3].clone()]);
        assert!(resolver.session_default_root().is_none());

        let _ = std::fs::remove_dir_all(&base);
    }
}
