use super::*;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind};

fn watched_repo(root: &Path, load: bool) -> RepoHandle {
    let repo = RepoHandle::new(
        canonicalize_best_effort(root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, load);
    repo
}

fn deliver(repo: &RepoHandle, kind: EventKind, path: &str) {
    repo.deliver_notify_event_for_test(Event::new(kind).add_path(repo.root().join(path)));
}

#[test]
fn eviction_and_same_fingerprint_refill_invalidate_previous_candidates() {
    // Exercise both the watcher population path and the watchless full diff.
    for watcher in [true, false] {
        for scoped in [true, false] {
            let root = make_local_test_dir("evict-refill");
            fs::create_dir(root.join("cold")).unwrap();
            fs::create_dir(root.join("kept")).unwrap();
            let path = root.join("cold/a.txt");
            fs::write(&path, "alpha").unwrap();
            fs::write(root.join("kept/b.rs"), "fn stable() {}").unwrap();
            let mtime = fs::metadata(&path).unwrap().modified().unwrap();
            let repo = watched_repo(&root, false);
            repo.state.write().watcher_active = watcher;
            let scopes = [
                SearchContentScope::new("cold", None).unwrap(),
                SearchContentScope::new("kept", None).unwrap(),
            ];
            let populate = || {
                if scoped {
                    repo.sync_search_scopes(&scopes);
                } else {
                    repo.sync_if_needed(true);
                }
            };
            populate();
            let (catalog, content, id, fingerprint) = {
                let state = repo.read_state();
                let file = &state.files[state.path_to_idx["cold/a.txt"]];
                let index = state.trigrams.as_ref().unwrap();
                assert_eq!(
                    index.query_literal("alpha", true),
                    TrigramQueryResult::Candidates(vec![file.id])
                );
                assert_eq!(
                    index.query_literal("bravo", true),
                    TrigramQueryResult::Candidates(vec![])
                );
                (
                    state.catalog_generation,
                    state.content_generation,
                    file.id,
                    file.fingerprint,
                )
            };
            if scoped {
                // Stop at the same intermediate state a concurrent lazy reader can observe
                // after trim_scopes releases the write lock and before population commits.
                let mut state = repo.state.write();
                let used = state.content_bytes + state.trigrams.as_ref().unwrap().approx_bytes();
                let rust = SearchContentScope::new("", Some("rust")).unwrap();
                state.extended_search_scopes(&[rust], used - 1);
                assert!(state.files[state.path_to_idx["kept/b.rs"]].text.is_some());
                assert_eq!(state.trigrams.as_ref().unwrap().file_trigram_count(id), 0);
            } else {
                repo.evict_content();
                assert!(repo.read_state().trigrams.is_none());
            }
            let evicted = repo.read_state().content_generation;
            assert!(evicted > content);
            fs::write(&path, "bravo").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            assert_eq!(FileFingerprint::from_path(&path), Some(fingerprint));
            populate();
            let state = repo.read_state();
            assert_eq!(state.catalog_generation, catalog);
            assert!(state.content_generation > evicted);
            let file = &state.files[state.path_to_idx["cold/a.txt"]];
            assert_eq!(file.id, id);
            assert_eq!(file.fingerprint, fingerprint);
            assert_eq!(file.text.as_deref(), Some("bravo"));
            let index = state.trigrams.as_ref().unwrap();
            assert_eq!(
                index.query_literal("alpha", true),
                TrigramQueryResult::Candidates(vec![])
            );
            assert_eq!(
                index.query_literal("bravo", true),
                TrigramQueryResult::Candidates(vec![id])
            );
            drop(state);
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn incremental_event_cannot_acknowledge_an_unreported_sibling() {
    let root = make_local_test_dir("split-membership");
    fs::create_dir_all(root.join("src/api")).unwrap();
    fs::write(root.join("src/api/index.ts"), "export function run(){}").unwrap();
    let repo = watched_repo(&root, true);
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(root.join("src/notes.txt"), "added first").unwrap();
    fs::write(root.join("src/api.ts"), "export function run(){}").unwrap();
    deliver(&repo, EventKind::Create(CreateKind::File), "src/notes.txt");
    deliver(&repo, EventKind::Modify(ModifyKind::Any), "src");
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), 1);
    assert_eq!(repo.incremental_sync_count(), 1);
    assert!(repo.read_state().path_to_idx.contains_key("src/notes.txt"));
    repo.recheck_catalog_membership();
    assert!(repo.read_state().path_to_idx.contains_key("src/api.ts"));
    let verified = repo.full_sync_count();
    repo.recheck_catalog_membership();
    assert_eq!(repo.full_sync_count(), verified);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_inserts_single_leaf_in_dfs_and_lex_order_with_correct_postings() {
    let root = make_local_test_dir("insert-leaf");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/z.rs"), "fn stable() {}\n").unwrap();
    fs::write(root.join("src-other.rs"), "fn sibling() {}\n").unwrap();
    let repo = watched_repo(&root, true);
    let (stable, catalog, content, manifest) = {
        let state = repo.read_state();
        (
            state.files[state.path_to_idx["src/z.rs"]].clone(),
            state.catalog_generation,
            state.content_generation,
            state.manifest_generation,
        )
    };
    let path = "src/Cargo.toml";
    fs::write(root.join(path), "[package]\nname = \"added_manifest\"\n").unwrap();
    deliver(&repo, EventKind::Create(CreateKind::File), path);
    deliver(&repo, EventKind::Modify(ModifyKind::Any), "src");
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), 1);
    assert_eq!(repo.incremental_sync_count(), 1);
    let state = repo.read_state();
    assert_eq!(state.catalog_generation, catalog + 1);
    assert_eq!(state.content_generation, content + 1);
    assert_eq!(state.manifest_generation, manifest + 1);
    assert_eq!(
        state
            .files
            .iter()
            .map(|f| f.rel_posix.as_str())
            .collect::<Vec<_>>(),
        [path, "src/z.rs", "src-other.rs"]
    );
    assert_eq!(state.lex_order_indices, [2, 0, 1]);
    assert_eq!(state.lex_rank, [1, 2, 0]);
    let inserted = &state.files[state.path_to_idx[path]];
    assert_eq!(state.lookup_abs_idx(&inserted.abs_path), Some(0));
    assert_eq!(state.id_to_idx[&inserted.id], 0);
    assert!(state.disk_cache_exclusions.contains(&inserted.id));
    assert!(inserted.version > stable.version);
    assert_eq!(state.files[1].id, stable.id);
    assert!(Arc::ptr_eq(
        state.files[1].text.as_ref().unwrap(),
        stable.text.as_ref().unwrap()
    ));
    assert_eq!(
        state
            .trigrams
            .as_ref()
            .unwrap()
            .query_literal("added_manifest", true),
        TrigramQueryResult::Candidates(vec![inserted.id])
    );
    drop(state);
    fs::remove_file(root.join(path)).unwrap();
    deliver(&repo, EventKind::Remove(RemoveKind::Any), path);
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), 1);
    assert!(!repo.read_state().path_to_idx.contains_key(path));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_rechecks_ancestor_rules_before_reusing_the_catalog() {
    let parent = make_local_test_dir("external-ignores");
    let root = parent.join("repo");
    fs::create_dir(&root).unwrap();
    fixture_git(&root, &["init", "-q"]);
    fs::write(root.join("a.rs"), "fn alpha() {}").unwrap();
    fs::write(root.join("b.rs"), "fn bravo() {}").unwrap();
    let repo = watched_repo(&root, true);
    let check = |alpha: bool, bravo: bool| {
        let cold = watched_repo(&root, true);
        let state = repo.read_state();
        assert_eq!(state.path_to_idx, cold.read_state().path_to_idx);
        for (path, symbol, present) in [("a.rs", "alpha", alpha), ("b.rs", "bravo", bravo)] {
            assert_eq!(state.path_to_idx.contains_key(path), present, "{path}");
            let ids = state.path_to_idx.get(path).map(|&i| state.files[i].id);
            assert_eq!(
                state.trigrams.as_ref().unwrap().query_literal(symbol, true),
                TrigramQueryResult::Candidates(ids.into_iter().collect())
            );
        }
        drop(state);
        let count = repo.full_sync_count();
        repo.sync_if_needed(true);
        assert_eq!(repo.full_sync_count(), count);
    };
    check(true, true);
    for name in [".ignore", ".antigravityignore"] {
        let rule = parent.join(name);
        fs::write(&rule, "a.rs\n").unwrap();
        repo.sync_if_needed(false);
        check(false, true);

        let mtime = fs::metadata(&rule).unwrap().modified().unwrap();
        fs::write(&rule, "b.rs\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&rule)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        deliver(&repo, EventKind::Modify(ModifyKind::Any), "b.rs");
        repo.sync_if_needed(true);
        check(true, false);

        fs::remove_file(rule).unwrap();
        repo.sync_if_needed(true);
        check(true, true);
    }
    fs::remove_dir_all(parent).unwrap();
}

#[test]
fn watcher_recovers_after_an_exclusive_lock_on_an_ancestor_rule() {
    use std::os::windows::fs::OpenOptionsExt;

    let parent = make_local_test_dir("locked-ignore");
    let root = parent.join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("leaf.rs"), "fn leaf() {}").unwrap();
    let rule = parent.join(".ignore");
    fs::write(&rule, "leaf.rs\n").unwrap();
    let lock = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(rule)
        .unwrap();
    let repo = watched_repo(&root, true);
    assert!(repo.read_state().path_to_idx.contains_key("leaf.rs"));
    drop(lock);
    repo.sync_if_needed(false);
    assert!(!repo.read_state().path_to_idx.contains_key("leaf.rs"));
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), 2);
    fs::remove_dir_all(parent).unwrap();
}

#[test]
fn watcher_checks_git_rules_outside_a_pinned_subtree() {
    let parent = make_local_test_dir("external-git-rules");
    let root = parent.join("subtree");
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(parent.join(".git/info")).unwrap();
    fs::write(root.join("leaf.rs"), "fn leaf() {}").unwrap();
    let repo = watched_repo(&root, false);
    for name in [".gitignore", ".git/info/exclude"] {
        let path = parent.join(name);
        let before = repo.full_sync_count();
        fs::write(&path, "leaf.rs\n").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| repo.sync_if_needed(false));
            scope.spawn(|| repo.sync_if_needed(true));
        });
        assert_eq!(repo.full_sync_count(), before + 1);
        assert!(!repo.read_state().path_to_idx.contains_key("leaf.rs"));
        fs::remove_file(path).unwrap();
        repo.sync_if_needed(false);
        assert!(repo.read_state().path_to_idx.contains_key("leaf.rs"));
    }
    fs::remove_dir_all(parent).unwrap();
}

#[test]
fn watcher_single_leaf_honors_nested_ignore_rules_and_scoped_content() {
    let root = make_local_test_dir("insert-scope");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    fs::write(root.join("src/.ignore"), "private*\n").unwrap();
    fs::write(root.join("src/.antigravityignore"), "!private_ok.rs\n").unwrap();
    let repo = watched_repo(&root, false);
    repo.sync_search_scopes(&[SearchContentScope::new("src", Some("rust")).unwrap()]);
    for path in [
        "src/trace.log",
        "src/private.rs",
        "src/.hidden.rs",
        "src/notes.md",
        "src/private_ok.rs",
    ] {
        fs::write(root.join(path), "fn new_symbol() {}\n").unwrap();
        deliver(&repo, EventKind::Create(CreateKind::Any), path);
        repo.sync_if_needed(false);
    }
    assert_eq!(repo.full_sync_count(), 1);
    let state = repo.read_state();
    let cold = watched_repo(&root, false);
    assert_eq!(state.path_to_idx, cold.read_state().path_to_idx);
    assert_eq!(state.files.len(), 2);
    let loaded = &state.files[state.path_to_idx["src/private_ok.rs"]];
    assert_eq!(loaded.text.as_deref(), Some("fn new_symbol() {}\n"));
    let unloaded = &state.files[state.path_to_idx["src/notes.md"]];
    assert_eq!(unloaded.decode_kind, IndexedDecodeKind::Unloaded);
    assert!(unloaded.text.is_none());
    assert_eq!(
        state
            .trigrams
            .as_ref()
            .unwrap()
            .query_literal("new_symbol", true),
        TrigramQueryResult::Candidates(vec![loaded.id])
    );
    drop(state);
    repo.sync_if_needed(true);
    let state = repo.read_state();
    assert!(state.files.iter().all(|file| file.text.is_some()));
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_never_inserts_a_leaf_over_a_directory_or_under_an_unseen_parent() {
    let root = make_local_test_dir("leaf-topology");
    fs::create_dir(root.join("old")).unwrap();
    fs::write(root.join("old/ghost.rs"), "fn ghost() {}\n").unwrap();
    let repo = watched_repo(&root, false);
    fs::remove_dir_all(root.join("old")).unwrap();
    fs::write(root.join("old"), "plain file").unwrap();
    deliver(&repo, EventKind::Create(CreateKind::File), "old");
    repo.sync_if_needed(false);
    assert_eq!(repo.full_sync_count(), 2);
    assert!(repo.read_state().lookup_dir_idx("old").is_none());
    assert!(!repo.read_state().path_to_idx.contains_key("old/ghost.rs"));
    fs::create_dir(root.join("new")).unwrap();
    fs::write(root.join("new/file.rs"), "fn leaf() {}\n").unwrap();
    deliver(&repo, EventKind::Create(CreateKind::Any), "new/file.rs");
    repo.sync_if_needed(false);
    assert_eq!(repo.full_sync_count(), 3);
    assert!(repo.read_state().lookup_dir_idx("new").is_some());
    assert_eq!(repo.read_state().lookup_dir_idx("NEW"), Some(0));
    assert!(repo.read_state().path_to_idx.contains_key("new/file.rs"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_prunes_directories_but_keeps_regular_files_and_vendor_overrides() {
    let root = make_local_test_dir("watch-pruning");
    // A temporary directory inside another checkout otherwise inherits an unknown index.
    if crate::paths::find_git_root(&root).is_some() {
        fixture_git(&root, &["init", "-q"]);
    }
    fs::create_dir(root.join("vendor")).unwrap();
    fs::write(root.join(".ignore"), "!vendor/\n").unwrap();
    let repo = watched_repo(&root, true);
    for path in ["target", "vendor/build", "vendor/lib.rs"] {
        let before = repo.read_state().worktree_event_generation;
        fs::write(root.join(path), "first").unwrap();
        deliver(&repo, EventKind::Create(CreateKind::File), path);
        repo.sync_if_needed(true);
        assert_eq!(repo.read_state().worktree_event_generation, before + 1);
        fs::write(root.join(path), "other").unwrap();
        deliver(&repo, EventKind::Modify(ModifyKind::Any), path);
        repo.sync_if_needed(true);
        let state = repo.read_state();
        let file = &state.files[state.path_to_idx[path]];
        assert_eq!(file.text.as_deref(), Some("other"));
    }
    let before = repo.read_state().worktree_event_generation;
    for index in 0..300 {
        let path = format!("vendor/node_modules/tmp-{index}.js");
        deliver(&repo, EventKind::Create(CreateKind::File), &path);
    }
    repo.sync_if_needed(true);
    assert_eq!(repo.read_state().worktree_event_generation, before);
    assert_eq!(repo.full_sync_count(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn watcher_child_removal_alone_purges_a_missing_parent_and_its_siblings() {
    let root = make_local_test_dir("watch-missing-parent");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/first.rs"), "fn first() {}").unwrap();
    fs::write(root.join("src/other.rs"), "fn other() {}").unwrap();
    let repo = watched_repo(&root, true);
    fs::remove_dir_all(root.join("src")).unwrap();
    deliver(&repo, EventKind::Remove(RemoveKind::File), "src/first.rs");
    repo.sync_if_needed(true);
    let state = repo.read_state();
    assert!(state.lookup_dir_idx("src").is_none());
    assert!(state.files.is_empty());
    assert!(state.path_to_idx.is_empty());
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

fn fixture_git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(crate::git::HARDENED_GIT_BASE_ARGS)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn watcher_distinguishes_tracked_and_untracked_generated_files_after_index_replacement() {
    let root = make_local_test_dir("watch-git");
    let git = |args: &[&str]| fixture_git(&root, args);
    git(&["init", "-q"]);
    fs::write(
        root.join(".gitignore"),
        "target/\nnode_modules/\ndist/\nvendor/\n**/TaRgEt/\n**/NoDe_Modules/\n",
    )
    .unwrap();
    for path in [
        "target/keep.rs",
        "pkg/node_modules/keep.js",
        "vendor/keep.rs",
        "dist/keep.js",
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), "tracked").unwrap();
    }
    git(&[
        "add",
        "-f",
        "--",
        "vendor/keep.rs",
        "dist/keep.js",
        "pkg/node_modules/keep.js",
    ]);
    let repo = watched_repo(&root, false);
    let check = |path: &str, changed: bool| {
        let before = repo.read_state().worktree_event_generation;
        deliver(&repo, EventKind::Modify(ModifyKind::Any), path);
        repo.sync_if_needed(false);
        assert_eq!(
            repo.read_state().worktree_event_generation,
            before + u64::from(changed),
            "{path}"
        );
    };
    check("target/keep.rs", false);
    check("pkg/node_modules/transient.js", false);
    check("pkg/node_modules/keep.js", true);
    check("vendor/keep.rs", true);
    check("dist/keep.js", true);
    git(&["add", "-f", "--", "target/keep.rs"]);
    deliver(&repo, EventKind::Modify(ModifyKind::Any), ".git/index");
    check("target/keep.rs", true);
    check("target/another.rs", false);
    check("target", true);
    for folder in ["pkg/TaRgEt", "NoDe_Modules"] {
        let path = format!("{folder}/untracked.rs");
        fs::create_dir_all(root.join(folder)).unwrap();
        fs::write(root.join(&path), "first").unwrap();
        let before = repo.read_state().worktree_event_generation;
        deliver(&repo, EventKind::Create(CreateKind::Folder), folder);
        deliver(&repo, EventKind::Create(CreateKind::File), &path);
        repo.sync_if_needed(false);
        assert_eq!(repo.read_state().worktree_event_generation, before);
        fs::write(root.join(&path), "other").unwrap();
        check(&path, false);
        check(folder, false);
        assert!(!repo.read_state().path_to_idx.contains_key(&path));
        assert_eq!(repo.full_sync_count(), 1, "{path}");
    }
    fs::remove_dir_all(root).unwrap();
}
