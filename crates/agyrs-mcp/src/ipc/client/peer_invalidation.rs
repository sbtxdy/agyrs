//! Discovery and path filtering for invalidations between verified residents.

use super::{DiscoveryPurpose, IpcCandidate, live_residents, matching_residents};
use crate::ipc::{self, ENV_IPC_ENDPOINT, ENV_IPC_TOKEN, resolve_ipc_runtime_dir};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// An explicit endpoint is a private route, never a request to search other sessions.
pub(super) fn resident_invalidation_dir() -> Option<PathBuf> {
    if std::env::var_os(ENV_IPC_ENDPOINT).is_some() || std::env::var_os(ENV_IPC_TOKEN).is_some() {
        return None;
    }
    resolve_ipc_runtime_dir()
}

// Broker sharing is confined to the user's default IPC directory.
pub(in crate::ipc) fn uses_default_ipc_dir() -> bool {
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return false;
    };
    let local = Path::new(local.trim());
    let Some(runtime) = resident_invalidation_dir() else {
        return false;
    };
    local.is_absolute()
        && runtime.is_absolute()
        && rel_posix_under(
            &canonicalize_best_effort(local),
            &canonicalize_best_effort(&runtime),
        )
        .is_some_and(|relative| relative.eq_ignore_ascii_case("agyrs/ipc"))
}

fn filter_peer_invalidation_paths<'a>(
    root: &Path,
    paths: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    // Filter to verified in-root paths so cross-root writes still invalidate the matching root
    // without disclosing sibling-root paths to another instance.
    paths
        .into_iter()
        .filter(|path| {
            #[cfg(test)]
            peer_filter_tests::CHECKED_PATHS.set(peer_filter_tests::CHECKED_PATHS.get() + 1);
            ipc::extract_validated_invalidate_paths(root, &[Value::String((*path).clone())]).is_ok()
        })
        .cloned()
        .collect()
}

pub(super) fn peer_invalidation_targets(
    cwd: &Path,
    declared: &[PathBuf],
    dir: &Path,
    paths: &[String],
    exclude_pid: Option<u32>,
) -> Vec<(IpcCandidate, PathBuf, Arc<[String]>)> {
    if !cwd.is_absolute() {
        return Vec::new();
    }
    // One bounded discovery scan for all roots, including endpoints serving multiple roots.
    let purpose = DiscoveryPurpose::PeerInvalidation;
    let mut records = live_residents(dir, Some(&ipc::is_owned_process_record_alive), purpose);
    if let Some(pid) = exclude_pid {
        records.retain(|(_, record)| record.pid != pid);
    }
    if records.is_empty() {
        return Vec::new();
    }
    let mut root_cache = HashMap::new();
    let mut path_cache = HashMap::new();
    let mut targets = Vec::new();
    let roots = ipc::invalidation_roots(cwd, declared);
    let multi_root = roots.len() > 1;
    for root in roots {
        let peers = matching_residents(&root, &records, purpose, &mut root_cache);
        if peers.is_empty() {
            continue;
        }
        // Avoid repeated filesystem checks for unrelated siblings. A junction can
        // match either its lexical or canonical root. Leave traversal to the validator.
        let candidates = paths.iter().filter(|raw| {
            let path = Path::new(*raw);
            if !multi_root
                || !path.is_absolute()
                || rel_posix_under(&root, path).is_some()
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                return true;
            }
            let canonical = path_cache
                .entry(path)
                .or_insert_with(|| canonicalize_best_effort(path));
            canonical.as_path() != path && rel_posix_under(&root, canonical).is_some()
        });
        let valid: Arc<[String]> = filter_peer_invalidation_paths(&root, candidates).into();
        if valid.is_empty() {
            continue;
        }
        for peer in peers {
            targets.push((peer, root.clone(), Arc::clone(&valid)));
        }
    }
    // A CLI can run below an open workspace or write into a nested checkout.
    // Route from the outer declared root, not from an extra writable child:
    // ancestors of that child inside the grant need their own declaration.
    if exclude_pid.is_none() {
        let route_root = declared
            .iter()
            .map(PathBuf::as_path)
            .filter(|root| rel_posix_under(root, cwd).is_some())
            .min_by_key(|root| root.components().count())
            .unwrap_or(cwd);
        let mut add = |root: &Path, paths: &[String], route| {
            let root = canonicalize_best_effort(root);
            let mut peers = matching_residents(&root, &records, route, &mut root_cache);
            peers.retain(|peer| {
                !targets
                    .iter()
                    .any(|(target, _, _)| target.endpoint.eq_ignore_ascii_case(&peer.endpoint))
            });
            if peers.is_empty() {
                return;
            }
            let valid: Arc<[String]> = filter_peer_invalidation_paths(&root, paths).into();
            if !valid.is_empty() {
                for peer in peers {
                    targets.push((peer, root.clone(), Arc::clone(&valid)));
                }
            }
        };
        add(route_root, paths, DiscoveryPurpose::Routing);
        if let Some((nested, resolved)) = super::narrow_subworkspace_dir(cwd, paths) {
            add(&nested, &resolved, purpose);
        }
    }
    targets
}

#[cfg(test)]
mod peer_filter_tests {
    use super::{filter_peer_invalidation_paths, peer_invalidation_targets};
    use crate::ipc::{IPC_PROTOCOL_VERSION, generate_session_token};
    use serde_json::json;
    use std::{cell::Cell, fs};

    thread_local! {
        pub(super) static CHECKED_PATHS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn peer_validation_only_checks_paths_in_their_matching_roots() {
        let dir = std::env::temp_dir().join(format!("agyrs-peer-{}", generate_session_token()));
        fs::create_dir(&dir).unwrap();
        let roots: Vec<_> = (0..32).map(|i| dir.join(format!("repo{i}"))).collect();
        let record = json!({
            "version": IPC_PROTOCOL_VERSION,
            "pid": std::process::id(),
            "endpoint": "test-peer",
            "token": generate_session_token(),
            "roots": roots,
            "roots_verified": true,
        });
        let discovery = dir.join("session-peer.json");
        fs::write(&discovery, record.to_string()).unwrap();
        let paths: Vec<_> = (0..100)
            .map(|i| {
                roots[0]
                    .join(format!("a{i}.ts"))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        // Count validation inputs, independent of the machine's discovery timing.
        CHECKED_PATHS.set(0);
        let targets = peer_invalidation_targets(&roots[0], &roots, &dir, &paths, None);
        fs::remove_file(discovery).unwrap();
        fs::remove_dir(dir).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].2.as_ref(), paths);
        assert_eq!(CHECKED_PATHS.get(), paths.len());
    }

    #[test]
    fn cross_root_write_keeps_in_root_subset_for_peer_invalidation() {
        let base = std::env::temp_dir().join(format!("agyrs-peer-filter-{}", std::process::id()));
        let root_a = base.join("repo-a");
        let root_b = base.join("repo-b");
        let inside = root_a.join("src").join("lib.rs");
        let outside = root_b.join("other.rs");
        let filtered = filter_peer_invalidation_paths(
            &root_a,
            &[
                inside.to_string_lossy().into_owned(),
                outside.to_string_lossy().into_owned(),
            ],
        );
        assert_eq!(filtered, vec![inside.to_string_lossy().into_owned()]);
    }
}
