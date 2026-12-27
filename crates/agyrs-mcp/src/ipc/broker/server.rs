//! One process per canonical workspace. Connections share the engine and manager,
//! with a per-project/language barrier when its launch configuration changes.
use super::wire::{Frame, Query, Semantic, Slot, Status, checked};
use super::{
    MAX_IPC_FRAME_BYTES, MAX_REQUEST, enabled, read_bounded_ndjson_line_buf, write_ndjson_value,
};
use crate::ipc::MAX_CONCURRENT_IPC_CONNS;
use agyrs_core::AstAnalyzer;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_lsp::{LspLanguage, LspManager};
use agyrs_outline::TreeSitterAstAnalyzer;
use agyrs_win32::win32::{BrokerPipe, ServerJob};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::task::JoinSet;
use tokio::time::timeout;

// Persistent readers must not block invalidation ACKs or ready-only probes.
const SHORT_CONNECTIONS: usize = 4;
type ProjectKey = (PathBuf, LspLanguage);
type Configs = BTreeMap<ProjectKey, Arc<RwLock<String>>>;

struct Workspace {
    root: PathBuf,
    configs: parking_lot::Mutex<Configs>,
    index: Arc<RwLock<()>>,
    lookups: AtomicU64,
}

pub async fn serve(args: &[String]) -> io::Result<()> {
    let [_, raw] = args else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let root = PathBuf::from(raw);
    if !enabled()
        || !root.is_absolute()
        || !root.is_dir()
        || canonicalize_best_effort(&root) != root
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    ServerJob::ensure_attached().map_err(io::Error::other)?;
    let endpoint = BrokerPipe::new(&root)?;
    let mut listener = endpoint.listen(true)?;
    WorkspaceEngine::global().register_snapshot_parser(Arc::new(TreeSitterAstAnalyzer));
    LspManager::global().enable_external_changes();
    let workspace = Arc::new(Workspace {
        root,
        configs: parking_lot::Mutex::default(),
        index: Arc::default(),
        lookups: AtomicU64::default(),
    });
    let mut clients = JoinSet::new();
    let ttl = Duration::from_secs(LspManager::global().status_snapshot(&[]).idle_timeout_secs);
    // A launcher can disappear before it reaches the first connect.
    let startup = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(startup);
    loop {
        tokio::select! {
            result = listener.connect() => {
                result?;
                let connected = std::mem::replace(&mut listener, endpoint.listen(false)?);
                if clients.len() < MAX_CONCURRENT_IPC_CONNS + SHORT_CONNECTIONS
                    && endpoint.verify_client(&connected).is_ok()
                {
                    let short = clients.len() >= MAX_CONCURRENT_IPC_CONNS;
                    clients.spawn(serve_client(connected, Arc::clone(&workspace), ttl, short));
                }
            }
            _ = clients.join_next(), if !clients.is_empty() => {
                if clients.is_empty() { break; }
            }
            _ = &mut startup, if clients.is_empty() => break,
        }
    }
    drop(listener);
    LspManager::global().shutdown_all().await;
    Ok(())
}

async fn serve_client(
    pipe: NamedPipeServer,
    workspace: Arc<Workspace>,
    ttl: Duration,
    short: bool,
) {
    let mut reader = BufReader::new(pipe);
    let ttl = if short {
        ttl.min(Duration::from_secs(3))
    } else {
        ttl
    };
    while let Ok(Ok(Some(line))) = timeout(
        ttl,
        read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES),
    )
    .await
    {
        let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
            return;
        };
        if frame.root != workspace.root || canonicalize_best_effort(&frame.root) != workspace.root {
            return;
        }
        let flush = matches!(frame.query, Query::InvalidatePaths { .. });
        if short && !flush && !matches!(frame.query, Query::Status) {
            // Reject overflow promptly so the caller can use its local engine.
            return;
        }
        let reply = tokio::select! {
            // Only one outstanding request is allowed on a connection. Cancel reads
            // promptly on disconnect, but finish a write notification even after EOF.
            _ = reader.fill_buf(), if !flush => return,
            result = timeout(MAX_REQUEST, workspace.dispatch(frame.query)) => match result {
                Ok(reply) => reply,
                Err(_) => return,
            },
        };
        if !matches!(
            timeout(
                Duration::from_secs(3),
                write_ndjson_value(reader.get_mut(), &reply.unwrap_or(Value::Null))
            )
            .await,
            Ok(Ok(()))
        ) || short
        {
            return;
        }
    }
}

impl Workspace {
    async fn dispatch(&self, query: Query) -> Option<Value> {
        match query {
            Query::Status => {
                // Never wait behind a shutdown or report a PID under another config.
                let configs = self.configs.lock().clone();
                let mut active = Vec::new();
                let mut updating = false;
                for ((project, lang), config) in configs {
                    let Ok(guard) = config.try_read() else {
                        updating = true;
                        continue;
                    };
                    if let Some(server) = LspManager::global().running_server(&project, lang) {
                        active.push((guard.clone(), server));
                    }
                }
                let content_generation = WorkspaceEngine::global()
                    .get_tracked_repo(&self.root)
                    .map(|repo| repo.read_state().content_generation);
                serde_json::to_value(Status {
                    pid: std::process::id(),
                    lookups: self.lookups.load(Ordering::Relaxed),
                    content_generation,
                    servers: active,
                    updating,
                })
                .ok()
            }
            Query::InvalidatePaths { paths, created } => {
                if paths.is_empty()
                    || paths.len() > 4096
                    || created.len() > paths.len()
                    || created.iter().any(|p| !paths.contains(p))
                {
                    return None;
                }
                // Validate both spellings. The index uses resolved keys, while LSP
                // needs the original names to distinguish a case-only rename.
                let canonical: Vec<_> = paths
                    .iter()
                    .map(|p| checked(&self.root, p))
                    .collect::<Option<_>>()?;
                // Existing semantic reads may be waiting on LSP. Deliver the change
                // immediately so the manager can invalidate their source versions.
                let guard = Arc::clone(&self.index).write_owned().await;
                let _guard = tokio::task::spawn_blocking(move || {
                    WorkspaceEngine::global().invalidate_paths(&canonical);
                    guard
                })
                .await
                .ok()?;
                LspManager::global()
                    .flush_paths_changed(&paths, &created)
                    .await
                    .ok()?;
                Some(Value::Bool(true))
            }
            Query::Index {
                parser_abi,
                lookup,
                budget,
            } => {
                // A client must never mistake an incompatible broker grammar
                // for a definitive empty result. A null reply selects local analysis.
                if TreeSitterAstAnalyzer.snapshot_abi() != Some(parser_abi.as_str()) {
                    return None;
                }
                // A cancelled async task cannot stop spawn_blocking. Keep the barrier
                // with the actual lookup so a later invalidation cannot overtake it.
                let guard = Arc::clone(&self.index).read_owned().await;
                let root = self.root.clone();
                let value = tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    super::index::lookup(&root, lookup, budget)
                })
                .await
                .ok()??;
                self.lookups.fetch_add(1, Ordering::Relaxed);
                Some(value)
            }
            Query::Diagnostics {
                targets,
                per_file,
                budget,
            } => {
                if targets.is_empty() || targets.len() > 128 {
                    return None;
                }
                let _guard = self.configs_for(&targets).await?;
                let files: Vec<_> = targets
                    .iter()
                    .map(|slot| (slot.file.as_path(), self.root.as_path()))
                    .collect();
                serde_json::to_value(
                    LspManager::global()
                        .diagnostics_for_files_with_status(
                            &files,
                            per_file.min(MAX_REQUEST),
                            budget.min(MAX_REQUEST),
                        )
                        .await,
                )
                .ok()
            }
            Query::Semantic { slot, request } => self.semantic(slot, request).await,
        }
    }

    async fn configs_for(&self, slots: &[Slot]) -> Option<Vec<OwnedRwLockReadGuard<String>>> {
        // Batch requests must acquire distinct keys in a stable order, even if
        // two hosts submit the same files in opposite orders.
        let mut requested = BTreeMap::new();
        for slot in slots {
            if Slot::resolve(&self.root, &slot.file)? != *slot {
                return None;
            }
            let key = (slot.project.clone(), slot.language);
            if requested
                .insert(key, slot.config.clone())
                .is_some_and(|old| old != slot.config)
            {
                return None;
            }
        }
        let mut guards = Vec::with_capacity(requested.len());
        for (key, config) in requested {
            let entry = {
                let mut configs = self.configs.lock();
                let lock = configs
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(RwLock::new(config.clone())));
                Arc::clone(lock)
            };
            let read = Arc::clone(&entry).read_owned().await;
            if *read == config {
                guards.push(read);
                continue;
            }
            drop(read);
            let mut write = entry.write_owned().await;
            if *write != config {
                // An earlier query may have kept this project busy while its
                // launch target changed. Revalidate before stopping anything.
                for slot in slots
                    .iter()
                    .filter(|s| s.project == key.0 && s.language == key.1)
                {
                    if Slot::resolve(&self.root, &slot.file)? != *slot {
                        return None;
                    }
                }
                LspManager::global().stop_at(&key.0, &key.0, key.1).await;
                *write = config;
            }
            guards.push(OwnedRwLockWriteGuard::downgrade(write));
        }
        Some(guards)
    }

    async fn semantic(&self, slot: Slot, request: Semantic) -> Option<Value> {
        let _guard = self.configs_for(std::slice::from_ref(&slot)).await?;
        let manager = LspManager::global();
        let root = &self.root;
        let file = &slot.file;
        let reply = match request {
            Semantic::Warmup => {
                serde_json::to_value(manager.warmup_at(file, root, slot.language).await)
            }
            Semantic::Inspect {
                position,
                revision,
                budget,
                warm_only,
                hint_lines,
            } => serde_json::to_value(
                manager
                    .inspect_with_options(
                        file,
                        (position, &revision),
                        root,
                        Some(budget.min(MAX_REQUEST)),
                        warm_only,
                        hint_lines,
                    )
                    .await,
            ),
            Semantic::References {
                position,
                revision,
                include_declaration,
                budget,
            } => serde_json::to_value(
                manager
                    .references_at_checked(
                        file,
                        (position, Some(&revision)),
                        include_declaration,
                        root,
                        Some(budget.min(MAX_REQUEST)),
                    )
                    .await,
            ),
            Semantic::Hierarchy {
                position,
                revision,
                incoming,
                budget,
            } => serde_json::to_value(
                manager
                    .call_hierarchy_at(
                        file,
                        (position, &revision),
                        root,
                        incoming,
                        budget.min(MAX_REQUEST),
                    )
                    .await,
            ),
        };
        reply.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_does_not_wait_for_a_project_being_reconfigured() {
        let root = std::env::temp_dir().join(crate::ipc::generate_session_token());
        let changing = Arc::new(RwLock::new(String::from("previous")));
        let workspace = Workspace {
            configs: parking_lot::Mutex::new(BTreeMap::from([(
                (root.clone(), LspLanguage::TypeScript),
                Arc::clone(&changing),
            )])),
            root,
            index: Arc::default(),
            lookups: AtomicU64::default(),
        };
        let _guard = changing.write().await;
        let reply = timeout(Duration::from_secs(1), workspace.dispatch(Query::Status))
            .await
            .expect("status waited for a shutdown")
            .unwrap();
        let status: Status = serde_json::from_value(reply).unwrap();
        assert!(status.updating);
        assert!(status.servers.is_empty());
    }
}
