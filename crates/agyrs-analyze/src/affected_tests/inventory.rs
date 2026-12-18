//! Cache the unscoped test paths on the repository that owns their catalog.
use crate::dep_graph::MAX_SCAN_FILES;
use crate::workspace_io::{is_posix_path_in_dir, walk_repo_files};
use agyrs_core::lang::is_test_path;
use agyrs_core::workspace::{RepoHandle, SyncedCatalog};
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub(super) struct Inventory {
    pub(super) paths: Vec<String>,
    pub(super) truncated: bool,
    pub(super) catalog: Option<u64>,
}

#[derive(Default)]
struct CachedTests(Mutex<Option<Arc<Inventory>>>);

pub(super) fn load(
    root: &Path,
    dirs: &[String],
    repo: Option<&RepoHandle>,
    deadline: Instant,
    synced_catalog: Option<SyncedCatalog>,
) -> Arc<Inventory> {
    let include = |rel: &str| {
        is_test_path(Path::new(rel)) || dirs.iter().any(|d| is_posix_path_in_dir(rel, d))
    };
    if let Some(repo) = repo {
        // Explicit directories can include non-tests and ignored paths. Only
        // the directory-free inventory is common to all queries in a catalog.
        let cache = dirs
            .is_empty()
            .then(|| repo.dep_graph_extension(CachedTests::default));
        let cached = cache.as_ref().and_then(|cache| cache.0.lock().clone());
        let state = synced_catalog
            .and_then(|catalog| repo.try_read_synced_catalog(catalog))
            .unwrap_or_else(|| {
                repo.sync_if_needed(false);
                repo.read_state()
            });
        if state.has_healthy_catalog()
            && dirs.iter().all(|d| {
                state
                    .files
                    .iter()
                    .any(|f| is_posix_path_in_dir(&f.rel_posix, d))
            })
        {
            let catalog = Some(state.catalog_generation);
            if let Some(hit) = cached.filter(|old| old.catalog == catalog) {
                return hit;
            }
            let mut files = state.files.iter().filter(|f| include(&f.rel_posix));
            let inventory = Arc::new(Inventory {
                paths: files
                    .by_ref()
                    .take(MAX_SCAN_FILES)
                    .map(|f| f.rel_posix.clone())
                    .collect(),
                truncated: files.next().is_some(),
                catalog,
            });
            drop(state);
            if let Some(cache) = cache {
                let mut slot = cache.0.lock();
                if slot.as_ref().is_none_or(|old| old.catalog < catalog) {
                    *slot = Some(Arc::clone(&inventory));
                }
            }
            return inventory;
        }
    }
    let walk = walk_repo_files(root, root, MAX_SCAN_FILES, deadline, |_, rel| include(rel));
    Arc::new(Inventory {
        paths: walk.files.into_iter().map(|f| f.rel_path).collect(),
        truncated: walk.truncated,
        catalog: None,
    })
}
