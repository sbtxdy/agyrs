//! One persistent connection per resident workspace, scoped to explicit stdio tool calls.
//! IPC writes can invalidate an existing broker without launching one for CLI reads.
//! A cancelled exchange drops its stream, so a late response cannot answer another call.
pub(crate) mod index;
mod server;
#[cfg(test)]
mod tests;
mod wire;

use super::{MAX_IPC_FRAME_BYTES, read_bounded_ndjson_line_buf, write_ndjson_value};
use crate::protocol::RESIDENT;
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_lsp::{LspError, LspFileDiagnostics, LspManager, LspStatusSnapshot};
use agyrs_win32::win32::BrokerPipe;
use serde::de::DeserializeOwned;
use serde_json::Value;
pub use server::serve;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::windows::named_pipe::NamedPipeClient;
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};
pub(crate) use wire::Semantic;
use wire::{Frame, Query, Slot, Status};

pub const WORKER_ARG: &str = BrokerPipe::WORKER_ARG;
const MAX_REQUEST: Duration = Duration::from_secs(180);
const MAX_ROOTS: usize = 32;
type Connection = Arc<Mutex<Option<BufReader<NamedPipeClient>>>>;
static CLIENTS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Connection>>> =
    LazyLock::new(Default::default);

pub async fn resident_call<T>(call: impl Future<Output = T>) -> T {
    RESIDENT.scope((), call).await
}

pub(super) async fn ipc_call<T>(tool: &str, call: impl Future<Output = T>) -> T {
    if crate::protocol::is_file_write_tool(tool) || tool == "checkpoint" {
        resident_call(call).await
    } else {
        call.await
    }
}

fn enabled() -> bool {
    agyrs_core::env_flags::env_var_is_truthy("AGYRS_WORKSPACE_BROKER")
        && !agyrs_lsp::is_lsp_disabled()
        && !super::ipc_disabled_by_env()
        && super::client::peer_invalidation_dir(None).is_some()
}

pub(crate) fn eligible(manager: &LspManager) -> bool {
    RESIDENT.try_with(|_| ()).is_ok() && enabled() && std::ptr::eq(manager, LspManager::global())
}

async fn connect(root: &Path, start: bool) -> io::Result<NamedPipeClient> {
    let endpoint = BrokerPipe::new(root)?;
    let mut launched = false;
    loop {
        match endpoint.open() {
            Ok(client) => return Ok(client),
            Err(err) if err.kind() == io::ErrorKind::NotFound && start => {
                if !launched {
                    BrokerPipe::launch(root)?;
                    launched = true;
                }
            }
            Err(err) if err.raw_os_error() == Some(231) => {} // ERROR_PIPE_BUSY
            Err(err) => return Err(err),
        }
        sleep(Duration::from_millis(15)).await;
    }
}

async fn exchange(connection: &Connection, frame: Frame, start: bool) -> Option<Value> {
    let payload = serde_json::to_value(&frame).ok()?;
    let mut guard = connection.lock().await;
    // Only retry a dropped idle connection, and only for idempotent reads.
    for _ in 0..2 {
        let existing = guard.is_some();
        let mut pipe = match guard.take() {
            Some(pipe) => pipe,
            None => BufReader::new(
                timeout(Duration::from_secs(2), connect(&frame.root, start))
                    .await
                    .ok()?
                    .ok()?,
            ),
        };
        if write_ndjson_value(pipe.get_mut(), &payload).await.is_ok()
            && let Ok(Some(line)) =
                read_bounded_ndjson_line_buf(&mut pipe, MAX_IPC_FRAME_BYTES).await
        {
            let reply: Option<Value> = serde_json::from_str(&line).ok()?;
            *guard = Some(pipe);
            return reply;
        }
        if !existing || !start {
            break;
        }
    }
    None
}

async fn request<T: DeserializeOwned>(root: &Path, query: Query, start: bool) -> Option<T> {
    let root = canonicalize_best_effort(root);
    let connection = if start {
        let mut clients = CLIENTS.lock();
        if !clients.contains_key(&root) && clients.len() >= MAX_ROOTS {
            // Bound the number of persistent handles even in a long-lived multi-root host.
            let unused = clients
                .iter()
                .find(|(_, pipe)| Arc::strong_count(pipe) == 1)?
                .0
                .clone();
            clients.remove(&unused);
        }
        Arc::clone(clients.entry(root.clone()).or_default())
    } else {
        // A different host may already own a warm server. Probe it without launching
        // a process or keeping an idle connection just to report status.
        Connection::default()
    };
    let reply = timeout(
        MAX_REQUEST,
        exchange(&connection, Frame { root, query }, start),
    )
    .await
    .ok()??;
    serde_json::from_value(reply).ok()
}

fn resolve_slot(raw_root: &Path, canon_root: &Path, file: &Path) -> Option<Slot> {
    let candidate = if rel_posix_under(raw_root, file).is_some() {
        canonicalize_best_effort(file)
    } else {
        file.to_path_buf()
    };
    Slot::resolve(canon_root, &candidate)
}

pub(crate) async fn semantic<T: DeserializeOwned>(
    manager: &LspManager,
    root: &Path,
    file: &Path,
    query: Semantic,
) -> Option<T> {
    if !eligible(manager) {
        return None;
    }
    let start = !matches!(
        query,
        Semantic::Inspect {
            warm_only: true,
            ..
        }
    );
    let canon_root = canonicalize_best_effort(root);
    let slot = resolve_slot(root, &canon_root, file)?;
    request(
        &canon_root,
        Query::Semantic {
            slot,
            request: query,
        },
        start,
    )
    .await
}

type Diagnostics = Vec<Result<LspFileDiagnostics, LspError>>;

/// The manager groups files by language and nested project. Split only at the
/// workspace boundary, keeping the caller's order when replies are interleaved.
pub(crate) async fn diagnostics(
    manager: &LspManager,
    targets: &[(&Path, &Path)],
    per_file: Duration,
    deadline: std::time::Instant,
) -> Diagnostics {
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    if !eligible(manager) {
        return manager
            .diagnostics_for_files_with_status(targets, per_file, remaining())
            .await;
    }
    let mut groups = HashMap::<PathBuf, Vec<(usize, Slot)>>::new();
    for (i, &(file, root)) in targets.iter().enumerate() {
        let canon_root = canonicalize_best_effort(root);
        if let Some(slot) = resolve_slot(root, &canon_root, file) {
            groups.entry(canon_root).or_default().push((i, slot));
        }
    }
    let mut pending = tokio::task::JoinSet::new();
    for (root, group) in groups {
        let (indices, targets): (Vec<_>, Vec<_>) = group.into_iter().unzip();
        let budget = remaining();
        pending.spawn(async move {
            let query = Query::Diagnostics {
                targets,
                per_file,
                budget,
            };
            let reply = timeout(budget, request::<Diagnostics>(&root, query, true)).await;
            (indices, reply)
        });
    }
    let mut results: Vec<_> = (0..targets.len()).map(|_| None).collect();
    while let Some(done) = pending.join_next().await {
        if let Ok((indices, Ok(Some(reply)))) = done
            && indices.len() == reply.len()
        {
            for (i, diagnostic) in indices.into_iter().zip(reply) {
                results[i] = Some(diagnostic);
            }
        }
    }
    let local: Vec<_> = targets
        .iter()
        .copied()
        .zip(&results)
        .filter_map(|(target, result)| result.is_none().then_some(target))
        .collect();
    let mut fallback = manager
        .diagnostics_for_files_with_status(&local, per_file, remaining())
        .await
        .into_iter();
    results
        .into_iter()
        .map(|result| {
            result.or_else(|| fallback.next()).unwrap_or_else(|| {
                Err(LspError::Protocol {
                    method: "diagnostics".into(),
                    message: "Missing batch diagnostics slot".into(),
                })
            })
        })
        .collect()
}

// A cold workspace is normal. Once a broker is present, a failed or timed
// out probe must not pass for a definitive list of stopped servers.
async fn probe_status(root: &Path, budget: Duration) -> Result<Option<Status>, &'static str> {
    timeout(budget, async {
        let pipe = match connect(root, false).await {
            Ok(pipe) => pipe,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("connection failed"),
        };
        let connection = Arc::new(Mutex::new(Some(BufReader::new(pipe))));
        let frame = Frame {
            root: root.to_owned(),
            query: Query::Status,
        };
        let reply = exchange(&connection, frame, false)
            .await
            .ok_or("missing response")?;
        serde_json::from_value(reply)
            .map(Some)
            .map_err(|_| "invalid response")
    })
    .await
    .map_err(|_| "timed out")?
}

pub(crate) async fn append_status(
    manager: &LspManager,
    roots: &[PathBuf],
    snapshot: &mut LspStatusSnapshot,
) -> Option<&'static str> {
    if !eligible(manager) {
        return None;
    }
    let mut pending = tokio::task::JoinSet::new();
    for root in roots {
        let root = canonicalize_best_effort(root);
        pending.spawn(async move {
            let status = probe_status(&root, Duration::from_secs(2)).await?;
            Ok::<_, &'static str>((root, status))
        });
    }
    let mut warning = None;
    while let Some(reply) = pending.join_next().await {
        let (canon_root, status) = match reply.unwrap_or(Err("probe cancelled")) {
            Ok((root, Some(status))) => (root, status),
            Ok((_, None)) => continue,
            Err(reason) => {
                warning.get_or_insert(reason);
                continue;
            }
        };
        if status.updating {
            warning.get_or_insert("configuration changing");
        }
        for (config, server) in status.servers {
            let project = canonicalize_best_effort(Path::new(&server.project_root));
            if server.pid.is_none()
                || rel_posix_under(&canon_root, &project).is_none()
                || wire::fingerprint(server.language, &project).as_ref() != Some(&config)
            {
                continue;
            }
            snapshot.servers.retain(|s| {
                s.language != server.language
                    || canonicalize_best_effort(Path::new(&s.project_root)) != project
                    || s.pid.is_some()
            });
            snapshot.servers.push(server);
        }
    }
    snapshot.servers.sort_by(|left, right| {
        left.project_root
            .cmp(&right.project_root)
            .then(left.language.cmp(&right.language))
    });
    warning
}

pub(crate) async fn invalidate(
    workspace: &Path,
    declared: &[PathBuf],
    paths: &[PathBuf],
    created: &[PathBuf],
) -> Result<(), &'static str> {
    if !enabled() {
        return Ok(());
    }
    let mut clients = super::invalidation_roots(workspace, declared);
    clients.extend(CLIENTS.lock().keys().cloned());
    let paths = notification_paths(paths);
    let created = notification_paths(created);
    let mut result = Ok(());
    for root in clients {
        let Some(frame) = invalidation_frame(root, &paths, &created) else {
            continue;
        };
        if !matches!(
            timeout(Duration::from_secs(3), invalidate_root(frame)).await,
            Ok(true)
        ) {
            result = Err("Broker invalidation unconfirmed");
        }
    }
    result
}

fn notification_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .map(|path| {
            let canonical = canonicalize_best_effort(path);
            // Both names of a Windows case-only rename resolve to the new name.
            // Keep the resolved parent and only restore an equivalent leaf spelling.
            if let (Some(old), Some(new)) = (path.file_name(), canonical.file_name())
                && old != new
                && old.eq_ignore_ascii_case(new)
            {
                let original = canonical.with_file_name(old);
                if canonicalize_best_effort(&original) == canonical {
                    return original;
                }
            }
            canonical
        })
        .collect()
}

fn invalidation_frame(root: PathBuf, paths: &[PathBuf], created: &[PathBuf]) -> Option<Frame> {
    let mut matching = Vec::new();
    for path in paths {
        if rel_posix_under(&root, path).is_some() {
            matching.push(path.clone());
        } else if rel_posix_under(path, &root).is_some() {
            matching.push(root.clone());
        }
    }
    if matching.is_empty() {
        return None;
    }
    let created = created
        .iter()
        .filter(|path| matching.contains(path))
        .cloned()
        .collect();
    let query = Query::InvalidatePaths {
        paths: matching,
        created,
    };
    Some(Frame { root, query })
}

// Use a short connection so an in-flight query cannot delay the ACK. Retry a
// busy listener within the same deadline, never start a broker or replay a write.
async fn invalidate_root(frame: Frame) -> bool {
    let pipe = match connect(&frame.root, false).await {
        Ok(pipe) => pipe,
        // An expired broker has no derived state left to invalidate.
        Err(error) => return error.kind() == io::ErrorKind::NotFound,
    };
    let connection = Arc::new(Mutex::new(Some(BufReader::new(pipe))));
    matches!(
        exchange(&connection, frame, false).await,
        Some(Value::Bool(true))
    )
}
