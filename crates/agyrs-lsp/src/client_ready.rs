use crate::timeouts::StartTimeout;
use crate::transport::{LspTransport, PublishedUriDiagnostics};
use crate::types::{LspDetectedServer, LspError, LspLanguage};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const CONTENT_MODIFIED_ERR: i64 = -32801;
pub(crate) const CROSS_FILE_GRACE: Duration = Duration::from_millis(350);

#[derive(Clone, Default)]
pub(crate) struct StartCancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl StartCancelToken {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) fn ensure_alive(
    transport: &LspTransport,
    server_name: &str,
    method: &str,
    detail: &str,
) -> Result<(), LspError> {
    if transport.is_dead() {
        return Err(LspError::Protocol {
            method: method.into(),
            message: format!("LSP server {server_name} {detail}"),
        });
    }
    Ok(())
}

pub(crate) async fn initialize(
    transport: &LspTransport,
    detected: &LspDetectedServer,
    root_uri: &str,
    timeout: StartTimeout,
    initial_ready_settled: &AtomicBool,
) -> Result<Value, LspError> {
    let started = tokio::time::Instant::now();
    let hard_deadline = started + timeout.maximum;
    let handshake = async {
        let params = build_initialize_params(detected, root_uri);
        let result = transport
            .request("initialize", params, timeout.maximum)
            .await?;
        transport.notify("initialized", json!({})).await?;
        // rust-analyzer acknowledges initialize before loading the workspace.
        // Charge that cold index to startup, leaving the query its own budget.
        if detected.language == LspLanguage::Rust
            && !wait_for_initial_ready(
                transport,
                &detected.server_name,
                detected.language,
                initial_ready_settled,
                hard_deadline,
            )
            .await?
        {
            return Err(indexing_timeout("initialize", timeout.maximum));
        }
        Ok(result)
    };
    tokio::pin!(handshake);
    match tokio::time::timeout_at(started + timeout.initial, &mut handshake).await {
        Ok(result) => result,
        Err(_) if timeout.can_extend(transport.last_progress_at()) => {
            // Keep the original request and its id. Reissuing initialize is invalid.
            tokio::time::timeout_at(hard_deadline, handshake)
                .await
                .map_err(|_| indexing_timeout("initialize", timeout.maximum))?
        }
        Err(_) => Err(LspError::Timeout {
            method: "initialize".into(),
            timeout_ms: timeout_ms(timeout.initial),
        }),
    }
}

pub(crate) async fn wait_for_initial_ready(
    transport: &LspTransport,
    server_name: &str,
    language: LspLanguage,
    initial_ready_settled: &AtomicBool,
    deadline: tokio::time::Instant,
) -> Result<bool, LspError> {
    ensure_alive(transport, server_name, "wait_for_ready", "has exited")?;
    if initial_ready_settled.load(Ordering::Acquire) {
        return Ok(true);
    }

    let progress_notify = transport.progress_notify();
    {
        let notified = progress_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        ensure_alive(transport, server_name, "wait_for_ready", "has exited")?;

        if transport.active_progress_count() == 0 && !transport.saw_progress() {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let max_grace = if language == LspLanguage::Rust {
                Duration::from_millis(400)
            } else {
                Duration::from_millis(150)
            };
            let grace = (rem / 4).min(max_grace);
            if !grace.is_zero() {
                let _ = tokio::time::timeout(grace, notified).await;
            }
            ensure_alive(transport, server_name, "wait_for_ready", "has exited")?;
            if transport.active_progress_count() == 0 && !transport.saw_progress() {
                initial_ready_settled.store(true, Ordering::Release);
                return Ok(true);
            }
        }
    }

    let settled = wait_for_progress_quiet(transport, server_name, deadline).await?;
    if settled {
        initial_ready_settled.store(true, Ordering::Release);
    }
    Ok(settled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressSettle {
    Settled,
    IdleNoActivity,
    TimedOut,
}

pub(crate) async fn wait_for_progress_settle(
    transport: &LspTransport,
    server_name: &str,
    deadline: tokio::time::Instant,
    idle_probe: Duration,
) -> Result<ProgressSettle, LspError> {
    let progress_notify = transport.progress_notify();
    let mut saw_activity = false;
    {
        let notified = progress_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        ensure_alive(
            transport,
            server_name,
            "wait_for_progress",
            "exited while settling progress",
        )?;

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(if transport.active_progress_count() > 0 {
                ProgressSettle::TimedOut
            } else {
                ProgressSettle::IdleNoActivity
            });
        }
        if transport.active_progress_count() > 0 {
            saw_activity = true;
        } else {
            let probe = idle_probe.min(remaining);
            if !probe.is_zero() && tokio::time::timeout(probe, notified).await.is_ok() {
                saw_activity = true;
            }
            ensure_alive(
                transport,
                server_name,
                "wait_for_progress",
                "exited while settling progress",
            )?;
            if transport.active_progress_count() > 0 {
                saw_activity = true;
            }
        }
    }

    if !saw_activity {
        return Ok(ProgressSettle::IdleNoActivity);
    }
    let quiet = wait_for_progress_quiet(transport, server_name, deadline).await?;
    Ok(if quiet {
        ProgressSettle::Settled
    } else {
        ProgressSettle::TimedOut
    })
}

async fn wait_for_progress_quiet(
    transport: &LspTransport,
    server_name: &str,
    deadline: tokio::time::Instant,
) -> Result<bool, LspError> {
    let progress_notify = transport.progress_notify();
    let mut quiet_since: Option<tokio::time::Instant> = None;

    loop {
        let notified = progress_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        ensure_alive(
            transport,
            server_name,
            "wait_for_progress",
            "exited while indexing",
        )?;

        let now = tokio::time::Instant::now();
        if transport.active_progress_count() > 0 {
            quiet_since = None;
            if now >= deadline {
                return Ok(false);
            }
            let _ = tokio::time::timeout(deadline.saturating_duration_since(now), notified).await;
            continue;
        }

        let since = *quiet_since.get_or_insert(now);
        let quiet_target = since + Duration::from_millis(250);
        if now >= quiet_target {
            return Ok(true);
        }
        if now >= deadline {
            return Ok(false);
        }
        let wait_dur = quiet_target.min(deadline).saturating_duration_since(now);
        if tokio::time::timeout(wait_dur, notified).await.is_ok() {
            quiet_since = None;
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RetryBudget {
    pub(crate) started_at: Instant,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) total_timeout: Duration,
}

pub(crate) async fn request_with_cold_invalid_params_retry(
    transport: &LspTransport,
    server_name: &str,
    method: &str,
    params: Value,
    budget: RetryBudget,
    settled_retry_used: &mut bool,
) -> Result<Value, LspError> {
    match request_with_retry(
        transport,
        method,
        params.clone(),
        budget.deadline,
        budget.total_timeout,
    )
    .await
    {
        Err(orig_err @ LspError::Rpc { code: -32602, .. })
            if !*settled_retry_used
                && (transport.active_progress_count() > 0
                    || budget.started_at.elapsed() < Duration::from_secs(5)) =>
        {
            *settled_retry_used = true;
            match wait_for_progress_settle(
                transport,
                server_name,
                budget.deadline,
                Duration::from_millis(300),
            )
            .await?
            {
                ProgressSettle::TimedOut => {
                    return Err(indexing_timeout(method, budget.total_timeout));
                }
                ProgressSettle::IdleNoActivity => {
                    if tokio::time::Instant::now() >= budget.deadline {
                        return Err(orig_err);
                    }
                }
                ProgressSettle::Settled => {
                    if tokio::time::Instant::now() >= budget.deadline {
                        return Err(indexing_timeout(method, budget.total_timeout));
                    }
                }
            }
            request_with_retry(
                transport,
                method,
                params,
                budget.deadline,
                budget.total_timeout,
            )
            .await
        }
        other => other,
    }
}

pub(crate) async fn request_with_retry(
    transport: &LspTransport,
    method: &str,
    params: Value,
    deadline: tokio::time::Instant,
    total_timeout: Duration,
) -> Result<Value, LspError> {
    let mut backoff_ms = 50u64;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(LspError::Timeout {
                method: method.to_string(),
                timeout_ms: timeout_ms(total_timeout),
            });
        }
        match transport.request(method, params.clone(), remaining).await {
            Ok(v) => return Ok(v),
            Err(LspError::Rpc {
                code: CONTENT_MODIFIED_ERR,
                ..
            }) => {
                let rem_after = deadline.saturating_duration_since(tokio::time::Instant::now());
                let sleep_for = Duration::from_millis(backoff_ms).min(rem_after);
                if sleep_for.is_zero() {
                    return Err(LspError::Timeout {
                        method: method.to_string(),
                        timeout_ms: timeout_ms(total_timeout),
                    });
                }
                tokio::time::sleep(sleep_for).await;
                backoff_ms = (backoff_ms * 2).min(400);
            }
            Err(err) => return Err(err),
        }
    }
}

pub(crate) struct PublishedDiagWait<'a> {
    pub(crate) uri: &'a str,
    pub(crate) version: i64,
    pub(crate) before_seq: u64,
    pub(crate) recent_ws_change_seq: Option<u64>,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) timeout: Duration,
}

pub(crate) async fn wait_for_published_diagnostics(
    transport: &LspTransport,
    server_name: &str,
    wait: PublishedDiagWait<'_>,
) -> Result<PublishedUriDiagnostics, LspError> {
    const POST_PROGRESS_GRACE: Duration = Duration::from_millis(250);

    let notify = transport.diag_notify();
    let mut cross_file_grace = wait
        .recent_ws_change_seq
        .map(|_| (tokio::time::Instant::now() + CROSS_FILE_GRACE).min(wait.deadline));
    let mut post_progress_extended = false;

    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if transport.active_progress_count() > 0 {
            match wait_for_progress_settle(
                transport,
                server_name,
                wait.deadline,
                Duration::from_millis(250),
            )
            .await?
            {
                ProgressSettle::TimedOut => {
                    return Err(indexing_timeout("publishDiagnostics", wait.timeout));
                }
                ProgressSettle::Settled => {
                    if wait.recent_ws_change_seq.is_some() && !post_progress_extended {
                        post_progress_extended = true;
                        cross_file_grace = Some(
                            (tokio::time::Instant::now() + POST_PROGRESS_GRACE).min(wait.deadline),
                        );
                    }
                }
                ProgressSettle::IdleNoActivity => {}
            }
            continue;
        }

        if let Some(published) = transport.get_published_diagnostics(wait.uri)
            && published.sequence > wait.before_seq
            && published.version.is_none_or(|v| v >= wait.version)
        {
            let waiting_for_cross_file_refresh = wait
                .recent_ws_change_seq
                .is_some_and(|ws_seq| published.sequence <= ws_seq);
            if !waiting_for_cross_file_refresh
                || cross_file_grace.is_none_or(|grace| tokio::time::Instant::now() >= grace)
            {
                return Ok(published);
            }
        }

        ensure_alive(
            transport,
            server_name,
            "publishDiagnostics",
            "exited before publishing diagnostics",
        )?;

        let now = tokio::time::Instant::now();
        if now >= wait.deadline {
            break;
        }
        let next_wake = match cross_file_grace {
            Some(grace) if grace > now => grace.min(wait.deadline),
            _ => wait.deadline,
        };
        let wait_dur = next_wake
            .saturating_duration_since(now)
            .min(Duration::from_millis(250));
        if !wait_dur.is_zero() {
            let _ = tokio::time::timeout(wait_dur, notified).await;
        }
    }

    Err(LspError::Timeout {
        method: "publishDiagnostics".into(),
        timeout_ms: timeout_ms(wait.timeout),
    })
}

pub(crate) fn build_initialize_params(detected: &LspDetectedServer, root_uri: &str) -> Value {
    let folder_name = detected
        .project_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace");
    let mut init_params = json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "agyrs-lsp", "version": env!("CARGO_PKG_VERSION") },
        "rootUri": root_uri,
        "workspaceFolders": [{ "uri": root_uri, "name": folder_name }],
        "capabilities": {
            "general": {
                "positionEncodings": ["utf-8", "utf-16"]
            },
            "window": {
                "workDoneProgress": true
            },
            "workspace": {
                "workspaceFolders": true,
                "configuration": true,
                "applyEdit": false,
                "didChangeWatchedFiles": { "dynamicRegistration": false }
            },
            "textDocument": {
                "callHierarchy": { "dynamicRegistration": false },
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": true
                },
                "publishDiagnostics": {
                    "versionSupport": true,
                    "relatedInformation": true
                },
                "diagnostic": {
                    "dynamicRegistration": false
                },
                "definition": { "linkSupport": true },
                "implementation": { "linkSupport": true },
                "hover": { "contentFormat": ["plaintext", "markdown"] },
                "inlayHint": { "dynamicRegistration": false },
                "references": {
                    "dynamicRegistration": false
                },
                "codeAction": {
                    "dataSupport": true,
                    "resolveSupport": { "properties": ["edit"] },
                    "codeActionLiteralSupport": {
                        "codeActionKind": { "valueSet": ["quickfix", "source.addMissingImports"] }
                    }
                },
                "rename": {
                    "dynamicRegistration": false,
                    "prepareSupport": true,
                    "prepareSupportDefaultBehavior": 1
                }
            }
        }
    });
    if let Some(options) = crate::configuration::initialization_options(detected) {
        init_params["initializationOptions"] = options;
    }
    init_params
}

pub(crate) fn timeout_ms(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn indexing_timeout(method: &str, timeout: Duration) -> LspError {
    LspError::Timeout {
        method: format!("{method} (server still indexing)"),
        timeout_ms: timeout_ms(timeout),
    }
}
