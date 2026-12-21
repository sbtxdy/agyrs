use super::{InvalidationScope, notify_with_ack};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
use agyrs_edits::MutationSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) fn mutation_paths(mutation: &MutationSet) -> Vec<PathBuf> {
    // A cancelled or partially rolled back write may have reached either side of a move.
    let mut paths = mutation.changed_paths.clone();
    paths.extend(mutation.possible_dirty_paths.iter().cloned());
    for (from, to) in &mutation.renamed_paths {
        paths.push(from.clone());
        paths.push(to.clone());
    }
    paths.sort();
    paths.dedup();
    paths
}

fn collect_mutated_path_groups(
    mutation: &MutationSet,
    base_cwd: &Path,
) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut roots = mutation.affected_roots.clone();
    roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));

    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for path in mutation_paths(mutation) {
        let canon_path = canonicalize_best_effort(&path);
        let root = roots
            .iter()
            .find(|root| {
                rel_posix_under(root, &path).is_some()
                    || rel_posix_under(root, &canon_path).is_some()
            })
            .cloned()
            .unwrap_or_else(|| base_cwd.to_path_buf());
        if let Some((_, group_paths)) = groups
            .iter_mut()
            .find(|(group_root, _)| *group_root == root)
        {
            group_paths.push(path);
        } else {
            groups.push((root, vec![path]));
        }
    }
    groups
}

pub(crate) async fn notify_external_mutation(
    mutation: &MutationSet,
    cwd: &Path,
    runtime_dir_override: Option<&Path>,
) {
    let base = canonicalize_best_effort(cwd);
    for (root, paths) in collect_mutated_path_groups(mutation, &base) {
        // A nested write grant does not replace the caller's explicit workspace.
        // Keep both exact peer roots without inferring any other ancestors.
        let declared = if rel_posix_under(&base, &root).is_some_and(|rel| !rel.is_empty()) {
            std::slice::from_ref(&base)
        } else {
            &[]
        };
        notify_with_ack(
            &root,
            &paths,
            runtime_dir_override,
            InvalidationScope::Both(declared),
            Duration::from_millis(250),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutation_groups_consume_typed_paths_and_conservative_dirty_set() {
        let base =
            std::env::temp_dir().join(format!("agyrs-mutation-groups-{}", std::process::id()));
        let sibling = base.join("sibling");
        let mut mutation = agyrs_edits::MutationSet {
            changed_paths: vec![base.join("src/a.rs")],
            renamed_paths: vec![(base.join("old.rs"), base.join("new.rs"))],
            possible_dirty_paths: vec![sibling.join("maybe.rs")],
            affected_roots: vec![base.clone(), sibling.clone()],
            ..Default::default()
        };
        let groups = collect_mutated_path_groups(&mutation, &base);
        assert_eq!(groups.len(), 2, "paths must be grouped by affected root");
        let base_group = groups
            .iter()
            .find(|(root, _)| root == &base)
            .expect("base group");
        assert!(base_group.1.contains(&base.join("src/a.rs")));
        assert!(base_group.1.contains(&base.join("old.rs")));
        assert!(base_group.1.contains(&base.join("new.rs")));
        let sibling_group = groups
            .iter()
            .find(|(root, _)| root == &sibling)
            .expect("sibling group");
        assert_eq!(sibling_group.1, &[sibling.join("maybe.rs")]);
        mutation.changed_paths.clear();
        mutation.renamed_paths.clear();
        assert!(!collect_mutated_path_groups(&mutation, &base).is_empty());
    }
}
