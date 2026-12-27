use super::*;
use std::fs;

fn make_local_test_dir(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "agyrs-ws-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&base).expect("create temp test dir");
    base
}

mod watcher;

#[test]
fn catalog_respects_nested_ignores_negation_and_directory_stamps() {
    let root = make_local_test_dir("catalog-rules");
    for dir in [
        ".git/info",
        "vendor",
        "target",
        "src/内层",
        "src/obj",
        "empty",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (file, body) in [
        (".git/info/exclude", "private.rs\n"),
        (".gitignore", "*.tmp\n"),
        (".ignore", "!vendor/\n!.allowed\n"),
        (".antigravityignore", "secret.rs\n"),
        ("src/.gitignore", "skip.txt\n!save.tmp\n"),
        (".allowed", "kept"),
        (".hidden", "hidden"),
        ("src/内层/ok.txt", "内容"),
        ("src/skip.txt", "ignored"),
        ("src/save.tmp", "kept"),
        ("vendor/license", "kept"),
        ("target/no", "ignored"),
        ("src/obj/log", "ignored"),
        ("private.rs", "ignored"),
        ("src/secret.rs", "ignored"),
    ] {
        fs::write(root.join(file), body).unwrap();
    }
    let overrides = Arc::new(crate::ignore_rules::RootIgnore::directory_overrides(&root));
    let catalog = catalog::walk_workspace_catalog(&root, true, overrides, 4, None);
    let files: std::collections::BTreeSet<_> =
        catalog.files.iter().map(|f| f.rel_posix.as_str()).collect();
    assert_eq!(
        files,
        [
            ".allowed",
            "src/内层/ok.txt",
            "src/save.tmp",
            "vendor/license"
        ]
        .into()
    );
    assert!(!catalog.truncated);
    assert!(catalog.dirs.iter().any(|d| d.rel_posix == "empty"));
    for dir in catalog.dirs {
        assert_eq!(Some(dir.mtime_ns), catalog::directory_mtime(&dir.abs_path));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn truncated_catalog_keeps_directory_stamps_but_cannot_serve_fast_paths() {
    let root = make_local_test_dir("catalog-limit");
    for sub in ["first", "second"] {
        let dir = root.join(sub);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("item.rs"), "").unwrap();
    }
    let overrides = Arc::new(crate::ignore_rules::RootIgnore::directory_overrides(&root));
    let catalog = catalog::walk_workspace_catalog(&root, false, overrides, 1, None);
    assert!(catalog.truncated);
    assert_eq!(catalog.files.len(), 1);
    assert!(!catalog.dirs.is_empty());
    for dir in catalog.dirs {
        assert_eq!(Some(dir.mtime_ns), catalog::directory_mtime(&dir.abs_path));
    }
    let repo = WorkspaceEngine::new_default().get_or_create_repo(&root);
    let mut state = repo.state.write();
    state.initialized = true;
    assert!(state.has_healthy_catalog());
    state.catalog_truncated = catalog.truncated;
    assert!(!state.has_healthy_catalog());
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn snapshot_read_requires_a_complete_regular_file_within_root_and_budget() {
    let root = canonicalize_best_effort(&make_local_test_dir("snapshot"));
    let sub = root.join("src");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("raw.bin");
    let bytes = [0, 0xff, b'\r', b'\n'];
    fs::write(&file, bytes).unwrap();
    assert_eq!(
        read_snapshot_file(&root, &file, bytes.len()),
        Some(("src/raw.bin".into(), bytes.to_vec()))
    );
    assert!(read_snapshot_file(&root, &file, bytes.len() - 1).is_none());
    assert!(read_snapshot_file(&root, &sub, 1024).is_none());
    assert!(read_snapshot_file(&root.join("other"), &file, 1024).is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn read_stamped_text_checked_propagates_io_errors_and_skips_non_text() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = make_local_test_dir("stamped-text-checked");
    let ok = root.join("ok.json");
    let big = root.join("big.txt");
    let bin = root.join("bin.dat");
    let locked = root.join("locked.json");
    fs::write(&ok, "{\"ok\":true}").unwrap();
    fs::write(&big, "0123456789").unwrap();
    fs::write(&bin, [0u8, 1, 2, 3]).unwrap();
    fs::write(&locked, "{}").unwrap();

    let (text, fp, _stamp) = read_stamped_text_checked(&ok, 1024).unwrap().unwrap();
    assert_eq!(text, "{\"ok\":true}");
    assert_eq!(fp.len, 11);

    assert!(matches!(
        read_stamped_text_checked(&root.join("missing.json"), 1024),
        Err(crate::encoding::TextEncodingError::Io { .. })
    ));
    let lock = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();
    assert!(matches!(
        read_stamped_text_checked(&locked, 1024),
        Err(crate::encoding::TextEncodingError::Io { .. })
    ));
    drop(lock);

    assert!(read_stamped_text_checked(&big, 4).unwrap().is_none());
    assert!(read_stamped_text_checked(&bin, 1024).unwrap().is_none());
    assert!(read_stamped_text_checked(&root, 1024).unwrap().is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn makefile_scope_covers_its_alias_without_loading_other_languages() {
    let scope = SearchContentScope::new("", Some("MAKE")).unwrap();
    assert!(scope.covers("src", Some("makefile")));
    assert!(scope.covers("src", Some("mk")));
    assert!(scope.covers("src", Some("mak")));
    assert!(
        !SearchContentScope::new("", Some("mk"))
            .unwrap()
            .covers("", Some("make"))
    );
    assert!(!scope.covers("", None));
    assert!(!scope.covers("src", Some("rs")));
    for file in [
        "Makefile",
        "src/GNUMakefile",
        "src/Makefile.rs",
        "rules.MK",
        "rules.mak",
    ] {
        assert!(scope.matches(file), "{file}");
    }
    assert!(!scope.matches("src/lib.rs"));
    assert!(!scope.matches("Makefile/src.txt"));
}

#[test]
fn unwatched_replacement_with_same_length_and_modified_time_matches_cold_read() {
    let root = make_local_test_dir("unwatched-replacement");
    let file = root.join("api.rs");
    fs::write(&file, "fn old_name() {}\n").unwrap();
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let scopes = [SearchContentScope::new("", Some("rust")).unwrap()];
    repo.sync_search_scopes(&scopes);
    let old = file.metadata().unwrap();
    let replacement = root.join("next.rs");
    fs::write(&replacement, "fn new_name() {}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(old.modified().unwrap())
        .unwrap();
    fs::rename(replacement, &file).unwrap();
    assert_eq!(
        file.metadata().unwrap().modified().unwrap(),
        old.modified().unwrap()
    );
    assert_eq!(file.metadata().unwrap().len(), old.len());
    repo.sync_search_scopes(&scopes);
    let state = repo.read_state();
    assert_eq!(
        state.files[state.path_to_idx["api.rs"]].text.as_deref(),
        Some("fn new_name() {}\n")
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sixty_fifth_scope_evicts_cold_postings_and_retains_recent_hits() {
    for watcher in [false, true] {
        let root = make_local_test_dir("scope-limit");
        for i in 0..66 {
            let sub = root.join(format!("sub{i}"));
            fs::create_dir(&sub).unwrap();
            fs::write(sub.join("a.rs"), format!("fn f{i}() {{}}\n")).unwrap();
        }
        let repo = RepoHandle::new(
            canonicalize_best_effort(&root),
            1024 * 1024,
            Arc::new(FileAstCache::new(1024)),
            1,
            None,
        );
        repo.full_catalog_sync(watcher, false);
        let load = |i| {
            repo.sync_search_scopes(&[SearchContentScope::new(&format!("sub{i}"), None).unwrap()])
        };
        for i in 0..64 {
            load(i);
        }
        load(0);
        load(64);
        {
            let state = repo.read_state();
            assert!(!state.content_loaded);
            assert_eq!(state.search_scopes.len(), 64);
            assert!(state.covers_search_content("sub0", None));
            assert!(!state.covers_search_content("sub1", None));
            assert!(state.covers_search_content("sub64", None));
            for index in [1, 65] {
                let file = &state.files[state.path_to_idx[&format!("sub{index}/a.rs")]];
                assert!(file.text.is_none());
                assert_eq!(
                    state.trigrams.as_ref().unwrap().file_trigram_count(file.id),
                    0
                );
            }
        }
        fs::write(root.join("sub1/a.rs"), "fn fX() {}\n").unwrap();
        load(1);
        let state = repo.read_state();
        assert_eq!(
            state.files[state.path_to_idx["sub1/a.rs"]].text.as_deref(),
            Some("fn fX() {}\n")
        );
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn trimming_overlapping_scopes_only_credits_files_that_will_be_unloaded() {
    let root = make_local_test_dir("scope-overlap");
    for path in ["shared/a.rs", "cold/b.txt"] {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "some text to index").unwrap();
    }
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    repo.sync_search_scopes(&[
        SearchContentScope::new("shared", None).unwrap(),
        SearchContentScope::new("cold", None).unwrap(),
    ]);
    let mut state = repo.state.write();
    let used = state.content_bytes + state.trigrams.as_ref().unwrap().approx_bytes();
    let rust = SearchContentScope::new("", Some("rust")).unwrap();
    let retained = state.extended_search_scopes(&[rust], used - 1);
    assert_eq!(retained.len(), 1);
    assert!(retained[0].covers("", Some("rust")));
    assert!(state.files[state.path_to_idx["shared/a.rs"]].text.is_some());
    let cold = &state.files[state.path_to_idx["cold/b.txt"]];
    assert!(cold.text.is_none());
    assert_eq!(
        state.trigrams.as_ref().unwrap().file_trigram_count(cold.id),
        0
    );
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scoped_population_preserves_sparse_file_ids_and_retries_the_failed_path() {
    let root = make_local_test_dir("sparse-populate");
    let retry = root.join("c.rs");
    fs::write(root.join("b.md"), "retained").unwrap();
    fs::write(&retry, "original").unwrap();
    fs::write(root.join("d.txt"), "outside").unwrap();
    fs::write(root.join("e.rs"), "omega").unwrap();
    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        1024 * 1024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, false);
    // Insert an earlier path so DFS positions and stable IDs differ.
    fs::write(root.join("a.rs"), "alpha").unwrap();
    repo.full_catalog_sync(true, false);
    repo.sync_search_scopes(&[SearchContentScope::new("", Some("md")).unwrap()]);
    assert_eq!(repo.content_read_count(), 1);

    // Keep the path present for retry scheduling while making the file unreadable.
    fs::remove_file(&retry).unwrap();
    fs::create_dir(&retry).unwrap();
    let rust = [SearchContentScope::new("", Some("rs")).unwrap()];
    repo.sync_search_scopes(&rust);
    assert_eq!(repo.content_read_count(), 4);
    assert_eq!(repo.pending_unreadable_count(), 1);
    {
        let state = repo.read_state();
        let failed = &state.files[state.path_to_idx["c.rs"]];
        assert_eq!(failed.decode_kind, IndexedDecodeKind::Unreadable);
        assert_eq!(failed.fingerprint, FileFingerprint::INVALID);
        assert!(state.files[state.path_to_idx["d.txt"]].text.is_none());
    }

    fs::remove_dir(&retry).unwrap();
    fs::write(&retry, "recovered").unwrap();
    repo.sync_search_scopes(&rust);
    assert_eq!(repo.pending_unreadable_count(), 0);
    let state = repo.read_state();
    let index = state.trigrams.as_ref().unwrap();
    for (name, text) in [
        ("a.rs", "alpha"),
        ("b.md", "retained"),
        ("c.rs", "recovered"),
        ("e.rs", "omega"),
    ] {
        let file = &state.files[state.path_to_idx[name]];
        assert_eq!(file.text.as_deref(), Some(text));
        assert_eq!(
            index.query_literal(text, true),
            TrigramQueryResult::Candidates(vec![file.id])
        );
    }
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scoped_index_updates_only_selected_files_and_obeys_budget_when_widened() {
    let root = make_local_test_dir("scoped-write-through");
    let files = ["a.rs", "b.md", "c.rs", "d.txt"];
    for name in files {
        fs::write(root.join(name), format!("original {name}")).unwrap();
    }
    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        128 * 1024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    // Use the watcher-backed path deterministically; every mutation below is
    // explicitly delivered through the same write-through queue as apply_edits.
    repo.full_catalog_sync(true, false);
    let scopes = [SearchContentScope::new("", Some("rs")).unwrap()];
    repo.sync_search_scopes(&scopes);
    let mut changed = Vec::new();
    for name in files {
        let path = root.join(name);
        fs::write(&path, format!("replacement {name}")).unwrap();
        changed.push(path);
    }
    repo.apply_write_through(&changed);
    repo.sync_if_needed(false);
    {
        let state = repo.read_state();
        for name in files {
            let file = &state.files[state.path_to_idx[name]];
            if name.ends_with(".rs") {
                assert_eq!(
                    file.text.as_deref(),
                    Some(format!("replacement {name}").as_str())
                );
            } else {
                assert_eq!(file.decode_kind, IndexedDecodeKind::Unloaded);
            }
        }
        assert!(state.covers_search_content("", Some("rs")));
        assert!(!state.content_loaded);
    }
    let large = root.join("d.txt");
    fs::write(&large, vec![b'x'; 160 * 1024]).unwrap();
    repo.apply_write_through(&[large]);
    repo.sync_if_needed(true);
    let state = repo.read_state();
    assert!(state.content_partial);
    assert!(!state.covers_search_content("", Some("rs")));
    assert!(state.trigrams.is_none() && state.files.iter().all(|f| f.text.is_none()));
    drop(state);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_engine_tracks_incremental_write_through_and_deletions() {
    let root = make_local_test_dir("inc");
    let file_a = root.join("alpha.rs");
    let file_b = root.join("beta.rs");
    fs::write(&file_a, "pub fn alpha_unique_sym() -> usize { 1 }\n").unwrap();
    fs::write(&file_b, "pub fn beta_unique_sym() -> usize { 2 }\n").unwrap();

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert_eq!(st.files.len(), 2);
        let tri = st.trigrams.as_ref().expect("trigrams built");
        assert!(matches!(
            tri.query_literal("alpha_unique_sym", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // Mutate alpha.rs and notify write-through synchronously.
    std::thread::sleep(std::time::Duration::from_millis(15));
    fs::write(&file_a, "pub fn gamma_replaced_sym() -> usize { 42 }\n").unwrap();
    engine.put_diff_cache("before-hook".into(), "cached".into());
    engine.invalidate_paths(std::slice::from_ref(&file_a));
    assert!(engine.get_diff_cache("before-hook").is_none());
    {
        let st = repo.read_state();
        let tri = st.trigrams.as_ref().expect("trigrams updated");
        assert_eq!(
            tri.query_literal("alpha_unique_sym", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("gamma_replaced_sym", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // Delete beta.rs and verify removal.
    fs::remove_file(&file_b).unwrap();
    engine.notify_paths_mutated(std::slice::from_ref(&file_b));
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert_eq!(st.files.len(), 1);
        let tri = st.trigrams.as_ref().expect("trigrams still present");
        assert_eq!(
            tri.query_literal("beta_unique_sym", true),
            TrigramQueryResult::Candidates(vec![])
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn diff_cache_enforces_lru_cap() {
    let engine = WorkspaceEngine::new_default();
    for i in 0..40 {
        engine.put_diff_cache(format!("k{i}"), format!("v{i}"));
    }
    assert_eq!(engine.get_diff_cache("k39").as_deref(), Some("v39"));
    assert!(engine.get_diff_cache("k0").is_none());
}

#[test]
fn unwatched_catalog_reuse_rechecks_membership_and_queued_writes() {
    let root = make_local_test_dir("reuse-catalog");
    fs::create_dir(root.join("tests")).unwrap();
    let source = root.join("lib.rs");
    fs::write(&source, "fn original() {}").unwrap();
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    let snapshot = || repo.sync_for_catalog_reuse().1.unwrap();
    let first = snapshot();
    assert!(repo.try_read_synced_catalog(snapshot()).is_some());
    assert!(repo.try_read_synced_catalog(first).is_none());

    let before_write = snapshot();
    repo.apply_write_through(&[source]);
    assert!(repo.try_read_synced_catalog(before_write).is_none());

    for name in ["root_test.rs", "tests/new.rs"] {
        let path = root.join(name);
        let before_add = snapshot();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "#[test] fn added() {}").unwrap();
        assert!(repo.try_read_synced_catalog(before_add).is_none());
        repo.sync_if_needed(false);
        assert!(repo.read_state().path_to_idx.contains_key(name));
        let before_delete = snapshot();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::remove_file(path).unwrap();
        assert!(repo.try_read_synced_catalog(before_delete).is_none());
        repo.sync_if_needed(false);
        assert!(!repo.read_state().path_to_idx.contains_key(name));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unwatched_catalog_reuse_detects_ignore_edits_with_restored_mtime() {
    for rule in [
        ".ignore",
        "tests/.gitignore",
        ".antigravityignore",
        ".git/info/exclude",
    ] {
        let root = make_local_test_dir("reuse-ignores");
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::create_dir(root.join("tests")).unwrap();
        fs::write(root.join("tests/a.rs"), "").unwrap();
        fs::write(root.join("tests/b.rs"), "").unwrap();
        let path = root.join(rule);
        fs::write(&path, "a.rs\n").unwrap();
        let repo = WorkspaceEngine::new_default().get_or_create_repo(&root);
        repo.sync_if_needed(true);
        let catalog = repo.sync_for_catalog_reuse().1.unwrap();
        assert!(!repo.read_state().path_to_idx.contains_key("tests/a.rs"));
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, "b.rs\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(repo.try_read_synced_catalog(catalog).is_none(), "{rule}");
        repo.sync_if_needed(false);
        assert!(repo.read_state().path_to_idx.contains_key("tests/a.rs"));
        assert!(!repo.read_state().path_to_idx.contains_key("tests/b.rs"));
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn catalog_membership_detects_additions_before_watcher_delivery() {
    let root = make_local_test_dir("delayed-membership");
    fs::create_dir(root.join("api")).unwrap();
    // Windows enumeration may return the time when the directory itself was
    // created. Make the later write to its contents a distinct timestamp.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(root.join("api/index.ts"), "export function run(){}").unwrap();
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&root);
    // Force watcher mode without an actual event source. No dirty notifications
    // can arrive between creating a file and validating the old snapshot.
    repo.full_catalog_sync(true, true);
    let cold = repo.full_sync_count();
    repo.recheck_catalog_membership();
    assert_eq!(repo.full_sync_count(), cold);

    for (i, name) in ["api.ts", "api/new.ts"].into_iter().enumerate() {
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(root.join(name), "export function run(){}").unwrap();
        repo.recheck_catalog_membership();
        assert!(repo.read_state().path_to_idx.contains_key(name), "{name}");
        repo.recheck_catalog_membership();
        assert_eq!(repo.full_sync_count(), cold + i as u64 + 1);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn incremental_dirty_paths_with_unknown_new_file_preserves_generations() {
    let root = make_local_test_dir("dirty-gen");
    let manifest = root.join("Cargo.toml");
    let gitignore = root.join(".gitignore");
    let ignored_new = root.join("ignored.log");
    fs::write(&gitignore, "*.log\n").unwrap();
    fs::write(&manifest, "[package]\nname = \"a\"\n").unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    let (cgen0, mgen0) = {
        let st = repo.read_state();
        (st.content_generation, st.manifest_generation)
    };

    // Mutate Cargo.toml AND create a brand-new gitignored file in the SAME dirty batch.
    std::thread::sleep(std::time::Duration::from_millis(15));
    fs::write(&manifest, "[package]\nname = \"b\"\nversion = \"0.2.0\"\n").unwrap();
    fs::write(&ignored_new, "transient log\n").unwrap();

    let mut dirty = std::collections::HashSet::new();
    dirty.insert(canonicalize_best_effort(&manifest));
    dirty.insert(canonicalize_best_effort(&ignored_new));

    // Pass 1 must return `true` WITHOUT overwriting Cargo.toml's fingerprint in place.
    assert!(repo.apply_incremental_dirty_paths(&dirty));
    repo.full_catalog_sync(true, true);

    let st = repo.read_state();
    assert!(
        st.content_generation > cgen0,
        "content_generation must advance after sibling manifest edit + ignored new file"
    );
    assert!(
        st.manifest_generation > mgen0,
        "manifest_generation must advance after sibling Cargo.toml edit + ignored new file"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tsconfig_extended_manifest_and_dir_dirty_events_invalidate_cleanly() {
    assert!(repo::is_manifest_rel_path("tsconfig.base.json"));
    assert!(repo::is_manifest_rel_path("packages/app/tsconfig.app.json"));
    assert!(repo::is_manifest_rel_path("jsconfig.shared.json"));
    assert!(!repo::is_manifest_rel_path("src/tsconfig_helper.ts"));

    let root = make_local_test_dir("dir-any");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("a.ts"), "export const x = 1;\n").unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    assert!(repo.read_state().dirs.iter().any(|d| d.rel_posix == "sub"));

    // Creating a new directory delivered via `dirty_paths` (e.g. `CreateKind::Any`) must trigger full sync.
    let new_dir = root.join("fresh_dir");
    fs::create_dir_all(&new_dir).unwrap();
    let mut add_dirty = std::collections::HashSet::new();
    add_dirty.insert(canonicalize_best_effort(&new_dir));
    assert!(repo.apply_incremental_dirty_paths(&add_dirty));
    repo.full_catalog_sync(true, true);
    assert!(
        repo.read_state()
            .dirs
            .iter()
            .any(|d| d.rel_posix == "fresh_dir")
    );

    // Removing a directory delivered via `dirty_paths` (e.g. `RemoveKind::Any`) must trigger full sync.
    let removed_norm = canonicalize_best_effort(&new_dir);
    fs::remove_dir_all(&new_dir).unwrap();
    let mut del_dirty = std::collections::HashSet::new();
    del_dirty.insert(removed_norm);
    assert!(repo.apply_incremental_dirty_paths(&del_dirty));
    repo.full_catalog_sync(true, true);
    assert!(
        !repo
            .read_state()
            .dirs
            .iter()
            .any(|d| d.rel_posix == "fresh_dir")
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn partial_content_cap_does_not_retrigger_populate_on_warm_sync() {
    let root = make_local_test_dir("partial-cap");
    fs::write(root.join("big.rs"), "a".repeat(256)).unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        32, // Tiny content cap forces `content_partial = true`.
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    {
        let st = repo.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert!(st.trigrams.is_none());
    }
    // Repeated warm `sync_if_needed(true)` must take fast path without mutating state or thrashing disk.
    let cgen_before = repo.read_state().content_generation;
    for _ in 0..5 {
        repo.sync_if_needed(true);
    }
    let st = repo.read_state();
    assert!(st.content_partial);
    assert!(!st.content_loaded);
    assert_eq!(st.content_generation, cgen_before);

    // Write-through on a hidden/vendor path must still bump `worktree_event_generation`.
    let wgen_before = st.worktree_event_generation;
    drop(st);
    repo.apply_write_through(&[root.join("vendor/lib.go")]);
    repo.sync_if_needed(false);
    assert!(repo.read_state().worktree_event_generation > wgen_before);
    assert!(repo.read_state().content_partial);

    // Metadata-only full rescan (`load_content = false`) must preserve `content_partial = true`
    // so subsequent warm `sync_if_needed(true)` calls do not re-trigger `populate_content_and_trigrams`.
    repo.mark_full_rescan_for_test();
    repo.sync_if_needed(false);
    assert!(repo.read_state().content_partial);
    let full_syncs_before_warm = repo.full_sync_count();
    repo.sync_if_needed(true);
    assert_eq!(repo.full_sync_count(), full_syncs_before_warm);
    assert!(repo.read_state().content_partial);
    assert!(!repo.read_state().content_loaded);
    assert!(repo.read_state().trigrams.is_none());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn content_partial_repo_skips_content_reload_on_full_rescan() {
    let root = make_local_test_dir("partial-rescan-skip");
    for i in 0..600 {
        fs::write(
            root.join(format!("file_{i:03}.rs")),
            format!("pub fn partial_sym_{i:03}() -> usize {{ {i} }}\n"),
        )
        .unwrap();
    }

    // 1) Initial `sync_if_needed(true)` exceeds the tiny 1 KiB cap during the first 512-file
    //    batch and stops immediately without reading the remaining 88 files.
    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        1_024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert!(st.trigrams.is_none());
        assert_eq!(st.files.len(), 600);
        assert!(
            st.files
                .iter()
                .all(|f| f.decode_kind == IndexedDecodeKind::Unloaded && f.text.is_none()),
            "unread and evicted files must remain Unloaded with no retained text"
        );
    }
    assert_eq!(
        repo.content_read_count(),
        512,
        "chunked loading must stop after the first 512-file batch once content_partial is set"
    );
    let syncs_after_init = repo.full_sync_count();

    // 2) Full catalog rescan (`mark_full_rescan_for_test` + `sync_if_needed(true)`) updates the
    //    catalog for newly added files while skipping content reload completely.
    fs::write(
        root.join("file_600.rs"),
        "pub fn partial_sym_600() -> usize { 600 }\n",
    )
    .unwrap();
    repo.mark_full_rescan_for_test();
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert!(st.trigrams.is_none());
        assert_eq!(st.files.len(), 601);
        assert!(st.path_to_idx.contains_key("file_600.rs"));
        assert!(
            st.files
                .iter()
                .all(|f| f.decode_kind == IndexedDecodeKind::Unloaded && f.text.is_none())
        );
    }
    assert_eq!(repo.full_sync_count(), syncs_after_init + 1);
    assert_eq!(
        repo.content_read_count(),
        512,
        "full rescan on content_partial repo must not reload file contents"
    );

    // 3) Watched full rescan (`watcher_active = true`) also skips content reload and preserves
    //    `content_partial = true` across both `sync_if_needed(true)` and `sync_if_needed(false)`.
    let watched_repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        1_024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    watched_repo.full_catalog_sync(true, true);
    assert!(watched_repo.read_state().watcher_active);
    assert!(watched_repo.read_state().content_partial);
    assert_eq!(watched_repo.content_read_count(), 512);

    watched_repo.mark_full_rescan_for_test();
    watched_repo.sync_if_needed(true);
    assert!(watched_repo.read_state().content_partial);
    assert!(!watched_repo.read_state().content_loaded);
    assert!(watched_repo.read_state().trigrams.is_none());
    assert_eq!(watched_repo.content_read_count(), 512);

    watched_repo.mark_full_rescan_for_test();
    watched_repo.sync_if_needed(false);
    watched_repo.sync_if_needed(true);
    assert!(watched_repo.read_state().content_partial);
    assert!(!watched_repo.read_state().content_loaded);
    assert!(watched_repo.read_state().trigrams.is_none());
    assert_eq!(watched_repo.content_read_count(), 512);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_sync_if_needed_inside_global_rayon_pool_never_deadlocks() {
    use rayon::prelude::*;
    let root = make_local_test_dir("rayon-sync");
    for i in 0..24 {
        fs::write(
            root.join(format!("mod_{i}.rs")),
            format!("pub fn func_{i}() -> usize {{ {i} }}\n"),
        )
        .unwrap();
    }
    let engine = Arc::new(WorkspaceEngine::new_default());
    let repo = engine.get_or_create_repo(&root);
    // Launch 8 concurrent `sync_if_needed(true)` tasks directly inside global Rayon pool.
    (0..8).into_par_iter().for_each(|_| {
        repo.sync_if_needed(true);
    });
    assert_eq!(repo.read_state().files.len(), 24);

    // Also stress a narrow 2-thread Rayon pool with 16 queued tasks so even high-core dev
    // machines reliably catch cross-pool work-stealing self-deadlocks (e.g. 2-4 core CI).
    let narrow_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .expect("build narrow test rayon pool");
    let engine2 = Arc::new(WorkspaceEngine::new_default());
    let repo2 = engine2.get_or_create_repo(&root);
    narrow_pool.install(|| {
        (0..16).into_par_iter().for_each(|_| {
            repo2.sync_if_needed(true);
        });
    });
    assert_eq!(repo2.read_state().files.len(), 24);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_full_sync_and_populate_never_expose_empty_or_inconsistent_state() {
    use std::sync::atomic::AtomicBool;

    let root = make_local_test_dir("concurrent-atomic-state");
    for i in 0..12 {
        fs::write(
            root.join(format!("file_{i}.rs")),
            format!("pub fn atomic_sym_{i}(x: usize) -> usize {{ x + {i} }}\n"),
        )
        .unwrap();
    }
    let repo = Arc::new(RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    ));
    repo.sync_if_needed(true);

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for reader_id in 0..4 {
        let repo_c = Arc::clone(&repo);
        let done_c = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            let mut checks = 0usize;
            while !done_c.load(Ordering::Acquire) || checks < 60 {
                if (checks + reader_id).is_multiple_of(3) {
                    repo_c.sync_if_needed(true);
                }
                let st = repo_c.read_state();
                assert!(st.initialized, "initialized must never regress");
                assert!(
                    !st.files.is_empty(),
                    "concurrent reader observed drained empty files"
                );
                assert_eq!(st.path_to_idx.len(), st.files.len());
                assert_eq!(st.abs_to_idx.len(), st.files.len());
                assert_eq!(st.id_to_idx.len(), st.files.len());
                for &idx in st
                    .path_to_idx
                    .values()
                    .chain(st.abs_to_idx.values())
                    .chain(st.id_to_idx.values())
                {
                    assert!(idx < st.files.len(), "lookup index {idx} out of bounds");
                }
                if st.content_loaded {
                    assert!(
                        st.trigrams.is_some(),
                        "content_loaded == true must always have trigrams present"
                    );
                }
                if st.content_partial {
                    assert!(!st.content_loaded);
                    assert_eq!(st.content_bytes, 0);
                    assert!(st.trigrams.is_none());
                }
                checks += 1;
            }
        }));
    }

    // Alternately trigger full catalog syncs AND evict + populate_content_and_trigrams.
    for round in 0..24 {
        fs::write(
            root.join("file_0.rs"),
            format!("pub fn atomic_sym_0_r{round}(x: usize) -> usize {{ x + {round} }}\n"),
        )
        .unwrap();
        repo.mark_full_rescan_for_test();
        repo.sync_if_needed(true);

        repo.evict_content();
        repo.populate_content_under_sync_lock_for_test();
    }
    done.store(true, Ordering::Release);
    for h in readers {
        h.join().expect("reader thread panicked");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn content_partial_releases_all_loaded_content_and_trigram_budget_is_enforced() {
    assert_eq!(repo::MAX_INDEXED_FILE_BYTES, 8 * 1024 * 1024);

    let root = make_local_test_dir("partial-release");
    // High-diversity ~320 B file: raw text fits in 1,024 B, but text + trigrams exceeds 1,024 B.
    let mut diverse = String::new();
    for i in 0..24 {
        diverse.push_str(&format!("fn s{i:02}_x{i:02}() {{}}\n"));
    }
    let file_a = root.join("a.rs");
    let file_b = root.join("b.rs");
    fs::write(&file_a, &diverse).unwrap();
    fs::write(&file_b, "pub fn small_ok() {}\n").unwrap();

    // 1) Exceeding budget during `full_catalog_sync` must release ALL files (including `b.rs`).
    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        1_024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    {
        let st = repo.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert_eq!(st.content_bytes, 0);
        assert!(st.trigrams.is_none());
        assert!(
            st.files
                .iter()
                .all(|f| f.text.is_none() && f.decode_kind == IndexedDecodeKind::Unloaded),
            "content_partial must release every loaded file text"
        );
    }
    // `evict_content` must clear `content_partial` even when `content_loaded` is false.
    repo.evict_content();
    assert!(!repo.read_state().content_partial);

    // 2) Exceeding budget during `populate_content_and_trigrams` also releases all files.
    repo.full_catalog_sync(true, false);
    repo.populate_content_under_sync_lock_for_test();
    {
        let st = repo.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert_eq!(st.content_bytes, 0);
        assert!(st.trigrams.is_none());
        assert!(st.files.iter().all(|f| f.text.is_none()));
    }

    // 3) Exceeding budget during `apply_incremental_dirty_paths` releases all loaded files.
    let root2 = make_local_test_dir("partial-inc");
    let small = root2.join("small.rs");
    let grow = root2.join("grow.rs");
    fs::write(&small, "fn s() {}\n").unwrap();
    fs::write(&grow, "fn g() {}\n").unwrap();
    let repo2 = RepoHandle::new(
        canonicalize_best_effort(&root2),
        8 * 1024,
        Arc::new(FileAstCache::new(1024)),
        1,
        None,
    );
    repo2.full_catalog_sync(true, true);
    assert!(repo2.read_state().content_loaded);

    std::thread::sleep(std::time::Duration::from_millis(15));
    fs::write(&grow, "x".repeat(12 * 1024)).unwrap();
    let mut dirty = std::collections::HashSet::new();
    dirty.insert(canonicalize_best_effort(&grow));
    assert!(!repo2.apply_incremental_dirty_paths(&dirty));
    {
        let st = repo2.read_state();
        assert!(st.content_partial);
        assert!(!st.content_loaded);
        assert_eq!(st.content_bytes, 0);
        assert!(st.trigrams.is_none());
        assert!(st.files.iter().all(|f| f.text.is_none()));
    }

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&root2);
}

#[test]
fn cross_repo_lru_eviction_triggers_on_content_load() {
    let root_a = make_local_test_dir("lru-a");
    let root_b = make_local_test_dir("lru-b");
    let root_c = make_local_test_dir("lru-c");

    let make_body = |tag: &str| {
        let mut s = format!("pub fn repo_marker_{tag}() -> usize {{ 1 }}\n");
        for _ in 0..400 {
            s.push_str("// repeated padding line for predictable memory footprint 0123456789\n");
        }
        s
    };
    fs::write(root_a.join("lib.rs"), make_body("alpha")).unwrap();
    fs::write(root_b.join("lib.rs"), make_body("beta")).unwrap();
    fs::write(root_c.join("lib.rs"), make_body("gamma")).unwrap();

    // Each repo uses ~30 KiB (text + trigrams + meta); 72 KiB fits 2 repos, overflows on 3rd.
    let budget = 72 * 1024;
    let engine = WorkspaceEngine::with_exact_repo_budget_for_test(budget);
    let repo_a = engine.get_or_create_repo(&root_a);
    repo_a.sync_if_needed(true);
    assert!(repo_a.read_state().content_loaded);
    assert!(repo_a.approx_memory_bytes() < budget / 2);

    let repo_b = engine.get_or_create_repo(&root_b);
    repo_b.sync_if_needed(true);
    assert!(repo_a.read_state().content_loaded);
    assert!(repo_b.read_state().content_loaded);

    let repo_c = engine.get_or_create_repo(&root_c);
    repo_c.sync_if_needed(true);

    assert!(
        !repo_a.read_state().content_loaded,
        "oldest repo A must be evicted automatically after C loads content"
    );
    assert_eq!(repo_a.read_state().content_bytes, 0);
    assert!(repo_a.read_state().trigrams.is_none());
    assert!(
        repo_c.read_state().content_loaded,
        "newest repo C must stay loaded"
    );

    let total_mem =
        repo_a.approx_memory_bytes() + repo_b.approx_memory_bytes() + repo_c.approx_memory_bytes();
    assert!(
        total_mem <= budget,
        "total repo memory {total_mem} must stay within budget {budget}"
    );

    let _ = fs::remove_dir_all(&root_a);
    let _ = fs::remove_dir_all(&root_b);
    let _ = fs::remove_dir_all(&root_c);
}

#[test]
fn write_through_before_init_notify_flags_and_case_insensitive_delete_work_cleanly() {
    let root = make_local_test_dir("wt-and-notify");
    let file_a = root.join("Alpha.rs");
    let file_b = root.join("Beta.rs");
    fs::write(&file_a, "pub fn a() {}\n").unwrap();
    fs::write(&file_b, "pub fn b() {}\n").unwrap();

    // 1) Write-through on uninitialized repo must NOT be dropped.
    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.apply_write_through(std::slice::from_ref(&file_a));
    repo.sync_if_needed(true);
    assert!(
        repo.read_state().worktree_event_generation >= 1,
        "write-through queued before init must advance worktree_event_generation"
    );

    // 2) `handle_notify_event` error sets `worktree_event_dirty`, and rename does NOT force `full_rescan`.
    let dirty = Arc::new(Mutex::new(repo::DirtyState::default()));
    let canon_root = canonicalize_best_effort(&root);
    repo::handle_notify_event(
        Err(notify::Error::generic("simulated watcher overflow")),
        &canon_root,
        &dirty,
    );
    {
        let d = dirty.lock();
        assert!(d.full_rescan);
        assert!(d.git_meta_dirty);
        assert!(d.worktree_event_dirty);
    }

    let dirty2 = Arc::new(Mutex::new(repo::DirtyState::default()));
    let rename_target = PathBuf::from(
        canonicalize_best_effort(&file_a)
            .to_string_lossy()
            .to_ascii_lowercase(),
    );
    let rename_event = notify::Event {
        kind: notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::To,
        )),
        paths: vec![rename_target],
        attrs: Default::default(),
    };
    repo::handle_notify_event(Ok(rename_event), &canon_root, &dirty2);
    {
        let d = dirty2.lock();
        assert!(
            !d.full_rescan,
            "Modify(Name(_)) must route to dirty_paths instead of forcing full_rescan"
        );
        assert_eq!(d.dirty_paths.len(), 1);
        assert!(d.worktree_event_dirty);
    }

    // 3) Deleting a file via case-mismatched path removes it cleanly.
    let canon_b = canonicalize_best_effort(&file_b);
    fs::remove_file(&file_b).unwrap();
    let delete_arg = PathBuf::from(canon_b.to_string_lossy().to_ascii_uppercase());
    let mut del_dirty = std::collections::HashSet::new();
    del_dirty.insert(delete_arg);
    assert!(!repo.apply_incremental_dirty_paths(&del_dirty));
    assert_eq!(repo.read_state().files.len(), 1);

    // 4) On Windows, exclusively locked file returns Unreadable without clobbering fingerprint to `new_fp`.
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked_handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&file_a)
            .expect("acquire exclusive lock on alpha.rs");
        let real_fp = FileFingerprint::from_path(&file_a).expect("stat locked file");
        let mut lock_dirty = std::collections::HashSet::new();
        lock_dirty.insert(canonicalize_best_effort(&file_a));
        assert!(!repo.apply_incremental_dirty_paths(&lock_dirty));
        {
            let st = repo.read_state();
            let entry = &st.files[0];
            assert_eq!(entry.decode_kind, IndexedDecodeKind::Unreadable);
            assert_ne!(
                entry.fingerprint, real_fp,
                "unreadable file must not commit new_fp"
            );
            assert_eq!(entry.fingerprint, FileFingerprint::INVALID);
        }
        drop(locked_handle);

        // Once unlocked, subsequent catalog sync sees fingerprint mismatch and reloads cleanly.
        repo.full_catalog_sync(false, true);
        let st = repo.read_state();
        assert_eq!(st.files[0].decode_kind, IndexedDecodeKind::Utf8);
        assert_eq!(st.files[0].text.as_deref(), Some("pub fn a() {}\n"));
    }

    let _ = fs::remove_dir_all(&root);
}

struct WatcherTestGuard {
    path: PathBuf,
    repo: Option<Arc<RepoHandle>>,
}
impl Drop for WatcherTestGuard {
    fn drop(&mut self) {
        if let Some(ref repo) = self.repo {
            repo.stop_watcher();
        }
        for _ in 0..20 {
            if !self.path.exists() || fs::remove_dir_all(&self.path).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

fn watcher_fixture() -> WatcherTestGuard {
    // Create a temporary directory strictly OUTSIDE `std::env::temp_dir()` so the real OS
    // directory watcher is activated (`ephemeral_temp == false`).
    let workspace_target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .join("target");
    let base_dir = workspace_target.join(format!(
        "agy-ws-watcher-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&base_dir).expect("create watcher test dir");
    // Marker `.git` isolates `find_git_root` so the test repo tracks `base_dir` rather than
    // walking up to the enclosing workspace `.git` (where `target/` would be ignored).
    fs::create_dir(base_dir.join(".git")).expect("create marker .git dir");
    WatcherTestGuard {
        path: base_dir,
        repo: None,
    }
}

#[test]
fn real_os_watcher_handles_external_write_and_atomic_rename_incrementally() {
    let mut guard = watcher_fixture();
    let base_dir = guard.path.clone();
    let alpha = base_dir.join("alpha.rs");
    let beta = base_dir.join("beta.rs");
    fs::write(&alpha, "pub fn watcher_initial_alpha() -> u32 { 1 }\n").unwrap();
    fs::write(&beta, "pub fn watcher_initial_beta() -> u32 { 2 }\n").unwrap();

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&base_dir);
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    assert!(
        repo.read_state().watcher_active,
        "real OS watcher must be active outside std::env::temp_dir()"
    );
    assert_eq!(repo.full_sync_count(), 1);

    // Give OS watcher a brief settle window before external edits.
    std::thread::sleep(std::time::Duration::from_millis(60));

    // 1) External direct write to alpha.rs without calling `notify_paths_mutated`.
    fs::write(&alpha, "pub fn watcher_external_write_v2() -> u32 { 22 }\n").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut alpha_updated = false;
    while std::time::Instant::now() < deadline {
        repo.sync_if_needed(true);
        let st = repo.read_state();
        if let Some(&idx) = st.path_to_idx.get("alpha.rs")
            && st.files[idx]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("watcher_external_write_v2"))
        {
            let tri = st.trigrams.as_ref().expect("trigrams present");
            assert_eq!(
                tri.query_literal("watcher_initial_alpha", true),
                TrigramQueryResult::Candidates(vec![])
            );
            assert!(matches!(
                tri.query_literal("watcher_external_write_v2", true),
                TrigramQueryResult::Candidates(ref v) if v.len() == 1
            ));
            alpha_updated = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        alpha_updated,
        "OS watcher did not observe external write to alpha.rs within 3s"
    );
    assert_eq!(
        repo.full_sync_count(),
        1,
        "external write to known file must refresh incrementally without full catalog rescan"
    );
    let inc_after_alpha = repo.incremental_sync_count();
    assert!(inc_after_alpha >= 1);

    // 2) Atomic rename overwrite of beta.rs via transient temp file (matching `apply_edits`).
    std::thread::sleep(std::time::Duration::from_millis(30));
    let tmp_beta = base_dir.join(".beta.rs.agy-tmp-watcher-test");
    fs::write(
        &tmp_beta,
        "pub fn watcher_atomic_rename_v3() -> u32 { 333 }\n",
    )
    .unwrap();
    fs::rename(&tmp_beta, &beta).unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut beta_updated = false;
    while std::time::Instant::now() < deadline {
        repo.sync_if_needed(true);
        let st = repo.read_state();
        if let Some(&idx) = st.path_to_idx.get("beta.rs")
            && st.files[idx]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("watcher_atomic_rename_v3"))
        {
            let tri = st.trigrams.as_ref().expect("trigrams present");
            assert_eq!(
                tri.query_literal("watcher_initial_beta", true),
                TrigramQueryResult::Candidates(vec![])
            );
            assert!(matches!(
                tri.query_literal("watcher_atomic_rename_v3", true),
                TrigramQueryResult::Candidates(ref v) if v.len() == 1
            ));
            beta_updated = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        beta_updated,
        "OS watcher did not observe atomic rename overwrite of beta.rs within 3s"
    );
    assert_eq!(
        repo.full_sync_count(),
        1,
        "atomic rename overwrite of known file must NOT trigger full catalog rescan"
    );
    assert!(repo.incremental_sync_count() > inc_after_alpha);
}

#[test]
fn antigravityignore_filters_catalog_and_reloads_on_edit() {
    let root = canonicalize_best_effort(&make_local_test_dir("agignore-catalog"));
    let keep_dir = root.join("src");
    let ignored_dir = root.join("archive");
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&ignored_dir).unwrap();
    fs::write(keep_dir.join("main.rs"), "pub fn keep() {}\n").unwrap();
    fs::write(ignored_dir.join("old.rs"), "pub fn hidden() {}\n").unwrap();
    let agignore = root.join(crate::ignore_rules::ANTIGRAVITY_IGNORE_FILENAME);
    fs::create_dir_all(root.join("vendor")).unwrap();
    let vendor = root.join("vendor/tool.rs");
    fs::write(&vendor, "fn initial() {}\n").unwrap();
    fs::write(&agignore, "archive/\n!vendor/\n").unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    {
        let st = repo.read_state();
        assert!(st.path_to_idx.contains_key("src/main.rs"));
        assert!(!st.path_to_idx.contains_key("archive/old.rs"));
        assert!(st.path_to_idx.contains_key("vendor/tool.rs"));
    }
    repo.deliver_notify_event_for_test(
        notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(vendor.clone()),
    );
    assert!(repo.dirty.lock().dirty_paths.contains(&vendor));

    // Modifying `.antigravityignore` triggers full rescan via write-through/watcher hook.
    fs::write(&agignore, "# allow archive now\n").unwrap();
    repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&agignore)]);
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(st.path_to_idx.contains_key("archive/old.rs"));
        assert!(!st.path_to_idx.contains_key("vendor/tool.rs"));
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_multi_file_trigram_updates_and_readers_inside_rayon_never_deadlock() {
    use rayon::prelude::*;
    use std::collections::HashSet;

    let root = make_local_test_dir("rayon-trigram-batch");
    let files: Vec<PathBuf> = (0..24)
        .map(|i| {
            let p = root.join(format!("mod_{i:02}.rs"));
            fs::write(&p, format!("pub fn initial_sym_{i}() -> usize {{ {i} }}\n")).unwrap();
            p
        })
        .collect();

    let repo = Arc::new(RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    ));
    repo.sync_if_needed(true);
    assert_eq!(repo.read_state().files.len(), 24);

    // 1) Multi-file (>= 8) update via `sync_if_needed(true)` (`full_catalog_sync` incremental
    //    trigram plan) interleaved with concurrent readers inside the global Rayon pool.
    std::thread::sleep(std::time::Duration::from_millis(15));
    for (i, p) in files.iter().enumerate().take(10) {
        fs::write(
            p,
            format!("pub fn updated_v1_sym_{i}() -> usize {{ {} }}\n", 100 + i),
        )
        .unwrap();
    }
    repo.mark_full_rescan_for_test();
    (0..16).into_par_iter().for_each(|k| {
        if k % 2 == 0 {
            repo.sync_if_needed(true);
        } else {
            let st = repo.read_state();
            if let Some(ref tri) = st.trigrams {
                let _ = tri.query_literal("updated_v1_sym_0", true);
            }
        }
    });
    {
        let st = repo.read_state();
        let tri = st.trigrams.as_ref().expect("trigrams present after v1");
        assert_eq!(
            tri.query_literal("initial_sym_0", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("updated_v1_sym_9", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
        assert!(matches!(
            tri.query_literal("initial_sym_15", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // 2) Multi-file (>= 8) incremental dirty update (`dirty.rs` `batch_update_files`) inside
    //    a narrow 2-thread Rayon pool alongside concurrent `sync_if_needed` and readers.
    std::thread::sleep(std::time::Duration::from_millis(15));
    let mut dirty_v2: HashSet<PathBuf> = HashSet::new();
    for (i, p) in files.iter().enumerate().take(10) {
        fs::write(
            p,
            format!("pub fn updated_v2_dirty_{i}() -> usize {{ {} }}\n", 200 + i),
        )
        .unwrap();
        dirty_v2.insert(canonicalize_best_effort(p));
    }
    let narrow_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .expect("build narrow test rayon pool");
    narrow_pool.install(|| {
        (0..16).into_par_iter().for_each(|k| match k % 3 {
            0 => {
                assert!(!repo.apply_incremental_dirty_under_sync_lock_for_test(&dirty_v2));
            }
            1 => {
                repo.sync_if_needed(true);
            }
            _ => {
                let st = repo.read_state();
                if let Some(ref tri) = st.trigrams {
                    let _ = tri.query_literal("updated_v2_dirty_0", true);
                }
            }
        });
    });
    {
        let st = repo.read_state();
        let tri = st.trigrams.as_ref().expect("trigrams present after v2");
        assert_eq!(
            tri.query_literal("updated_v1_sym_0", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("updated_v2_dirty_9", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
        assert!(matches!(
            tri.query_literal("initial_sym_20", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // 3) Same multi-file dirty update + readers directly on the global Rayon pool.
    std::thread::sleep(std::time::Duration::from_millis(15));
    let mut dirty_v3: HashSet<PathBuf> = HashSet::new();
    for (i, p) in files.iter().enumerate().skip(10).take(10) {
        fs::write(
            p,
            format!(
                "pub fn updated_v3_global_{i}() -> usize {{ {} }}\n",
                300 + i
            ),
        )
        .unwrap();
        dirty_v3.insert(canonicalize_best_effort(p));
    }
    (0..16).into_par_iter().for_each(|k| match k % 3 {
        0 => {
            assert!(!repo.apply_incremental_dirty_under_sync_lock_for_test(&dirty_v3));
        }
        1 => {
            repo.sync_if_needed(true);
        }
        _ => {
            let st = repo.read_state();
            if let Some(ref tri) = st.trigrams {
                let _ = tri.query_literal("updated_v3_global_10", true);
            }
        }
    });
    {
        let st = repo.read_state();
        let tri = st.trigrams.as_ref().expect("trigrams present after v3");
        assert_eq!(
            tri.query_literal("initial_sym_10", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("updated_v3_global_19", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    repo.stop_watcher();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn populate_content_and_trigrams_refreshes_decode_skip_indices() {
    use crate::encoding::{DetectedEncoding, encode_text_buffer};

    let root = make_local_test_dir("lazy-decode-skip");
    let utf8_path = root.join("a_utf8.rs");
    let gb_path = root.join("b_gb18030.c");
    let huge_path = root.join("c_huge.txt");
    let grew_path = root.join("d_grew_after_walk.txt");
    let unreadable_path = root.join("e_unreadable.txt");

    let oversized_len = (repo::MAX_INDEXED_FILE_BYTES as usize) + 16;
    fs::write(&utf8_path, "pub fn utf8_ok() {}\n").unwrap();
    let gb_bytes = encode_text_buffer(
        "/* 中文注释 */\nint gb_fn(void) { return 1; }\n",
        DetectedEncoding::Gb18030,
        false,
    );
    fs::write(&gb_path, gb_bytes).unwrap();
    fs::write(&huge_path, vec![b'x'; oversized_len]).unwrap();
    fs::write(&grew_path, "small initially\n").unwrap();
    fs::write(&unreadable_path, "removed before lazy content load\n").unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );

    // Catalog-only initial load leaves `non_utf8_auto_indices` empty and misses files that
    // later fail to read or grow past `MAX_INDEXED_FILE_BYTES` before lazy population.
    repo.full_catalog_sync(true, false);
    let (idx_utf8, idx_gb, idx_huge, idx_grew, idx_unreadable) = {
        let st = repo.read_state();
        assert!(!st.content_loaded);
        let idx_utf8 = st.path_to_idx["a_utf8.rs"];
        let idx_gb = st.path_to_idx["b_gb18030.c"];
        let idx_huge = st.path_to_idx["c_huge.txt"];
        let idx_grew = st.path_to_idx["d_grew_after_walk.txt"];
        let idx_unreadable = st.path_to_idx["e_unreadable.txt"];
        assert!(st.non_utf8_auto_indices.is_empty());
        assert_eq!(st.special_skip_indices, vec![idx_huge]);
        (idx_utf8, idx_gb, idx_huge, idx_grew, idx_unreadable)
    };

    let updated_text = "pub fn changed_between_catalog_and_load() {}\n";
    fs::write(&utf8_path, updated_text).unwrap();
    fs::write(&grew_path, vec![b'y'; oversized_len]).unwrap();
    fs::remove_file(&unreadable_path).unwrap();

    repo.populate_content_under_sync_lock_for_test();
    {
        let st = repo.read_state();
        assert!(st.content_loaded);
        assert!(!st.content_partial);
        assert_eq!(st.files[idx_utf8].text.as_deref(), Some(updated_text));
        assert_eq!(
            Some(st.files[idx_utf8].fingerprint),
            FileFingerprint::from_path(&utf8_path)
        );
        assert_eq!(st.files[idx_utf8].decode_kind, IndexedDecodeKind::Utf8);
        assert_eq!(st.files[idx_gb].decode_kind, IndexedDecodeKind::NonUtf8Auto);
        assert_eq!(st.files[idx_huge].decode_kind, IndexedDecodeKind::TooLarge);
        assert_eq!(st.files[idx_grew].decode_kind, IndexedDecodeKind::TooLarge);
        assert_eq!(
            st.files[idx_unreadable].decode_kind,
            IndexedDecodeKind::Unreadable
        );
        assert_eq!(
            st.files[idx_unreadable].fingerprint,
            FileFingerprint::INVALID
        );
        assert_eq!(st.non_utf8_auto_indices, vec![idx_gb]);
        let mut expected_special = vec![idx_huge, idx_grew, idx_unreadable];
        expected_special.sort_unstable();
        assert_eq!(st.special_skip_indices, expected_special);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn transient_locked_unreadable_file_self_heals_under_active_watcher_and_caps_permanent_failures() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = make_local_test_dir("unreadable-self-heal");
    let file_a = root.join("alpha_heal.rs");
    let file_b = root.join("beta_perm_lock.rs");
    fs::write(&file_a, "pub fn transient_heal_target() -> u32 { 42 }\n").unwrap();
    fs::write(&file_b, "pub fn permanent_lock_target() -> u32 { 99 }\n").unwrap();

    let repo = RepoHandle::new(
        canonicalize_best_effort(&root),
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    assert!(repo.read_state().watcher_active);

    // 1) Transient exclusive lock marks Unreadable under active watcher, then heals on the
    //    very next `sync_if_needed(true)` once unlocked WITHOUT any new filesystem event.
    {
        let locked = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&file_a)
            .expect("exclusively lock alpha_heal.rs");
        repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&file_a)]);
        repo.sync_if_needed(true);
        {
            let st = repo.read_state();
            let idx = st.path_to_idx["alpha_heal.rs"];
            assert_eq!(st.files[idx].decode_kind, IndexedDecodeKind::Unreadable);
            assert_eq!(st.files[idx].fingerprint, FileFingerprint::INVALID);
            let tri = st.trigrams.as_ref().expect("trigrams present");
            assert_eq!(
                tri.query_literal("transient_heal_target", true),
                TrigramQueryResult::Candidates(vec![])
            );
        }
        assert_eq!(repo.pending_unreadable_count(), 1);
        drop(locked);
    }

    // First retry delay is Duration::ZERO so immediate `sync_if_needed(true)` heals cleanly.
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        let idx = st.path_to_idx["alpha_heal.rs"];
        assert_eq!(st.files[idx].decode_kind, IndexedDecodeKind::Utf8);
        assert_eq!(
            st.files[idx].text.as_deref(),
            Some("pub fn transient_heal_target() -> u32 { 42 }\n")
        );
        assert!(st.special_skip_indices.is_empty());
        let tri = st.trigrams.as_ref().expect("trigrams restored");
        assert!(matches!(
            tri.query_literal("transient_heal_target", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }
    assert_eq!(repo.pending_unreadable_count(), 0);

    // 2) Permanently locked file stops retrying after MAX_UNREADABLE_RETRY_ATTEMPTS (8),
    //    even if early watcher events arrive while still inside the backoff window.
    let _perm_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file_b)
        .expect("exclusively lock beta_perm_lock.rs");
    repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&file_b)]);
    repo.sync_if_needed(true);
    assert_eq!(repo.pending_unreadable_count(), 1);

    // Early watcher events before retry_after expires must still advance attempts toward cap.
    for _ in 0..8 {
        repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&file_b)]);
        repo.sync_if_needed(true);
    }
    assert_eq!(
        repo.pending_unreadable_count(),
        0,
        "early watcher events must not reset retry count or prevent convergence to cap"
    );
    drop(_perm_lock);

    // Verify timed backoff expiration path also converges to cap.
    let file_c = root.join("gamma_perm_lock.rs");
    fs::write(&file_c, "pub fn permanent_lock_timed() -> u32 { 77 }\n").unwrap();
    repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&file_c)]);
    repo.sync_if_needed(true);
    let perm_lock_c = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&file_c)
        .expect("exclusively lock gamma_perm_lock.rs");
    repo.apply_write_through_pre_normalized(vec![canonicalize_best_effort(&file_c)]);
    repo.sync_if_needed(true);
    assert_eq!(repo.pending_unreadable_count(), 1);
    for _ in 0..10 {
        repo.expire_pending_unreadable_for_test();
        repo.sync_if_needed(true);
    }
    assert_eq!(
        repo.pending_unreadable_count(),
        0,
        "permanently unreadable file must hit retry cap instead of polling forever"
    );

    drop(perm_lock_c);
    fs::remove_dir_all(&root).expect("remove unreadable-file test directory");
}

#[test]
fn engine_memory_cap_defaults_to_512_mib_and_clamps_configured_values() {
    assert_eq!(DEFAULT_MAX_ENGINE_BYTES, 512 * 1024 * 1024);
    assert_eq!(clamp_max_engine_bytes(0), MIN_MAX_ENGINE_BYTES);
    assert_eq!(clamp_max_engine_bytes(1024), MIN_MAX_ENGINE_BYTES);
    assert_eq!(clamp_max_engine_bytes(768 * 1024 * 1024), 768 * 1024 * 1024);
    assert_eq!(
        clamp_max_engine_bytes(u64::MAX),
        usize::try_from(MAX_ENGINE_BYTES_U64).unwrap_or(usize::MAX)
    );
}

#[test]
fn dirty_refresh_marks_has_symlinks_when_tracked_entry_replaced_by_junction_or_symlink() {
    use notify::event::ModifyKind;
    use notify::{Event, EventKind};
    use std::collections::HashSet;
    use std::process::Command;

    let root = make_local_test_dir("dirty-symlink");
    let outside = make_local_test_dir("dirty-symlink-outside");
    let canon_root = canonicalize_best_effort(&root);
    let sub = canon_root.join("sub");
    let keep = canon_root.join("keep.rs");
    fs::create_dir_all(&sub).unwrap();
    fs::write(
        sub.join("orig.rs"),
        "pub fn orig_before_junction() -> u32 { 1 }\n",
    )
    .unwrap();
    fs::write(&keep, "pub fn keep_regular() -> u32 { 2 }\n").unwrap();
    let outside_secret = outside.join("secret.rs");
    fs::write(
        &outside_secret,
        "pub fn outside_secret_sym() -> u32 { 9 }\n",
    )
    .unwrap();

    let repo = RepoHandle::new(
        canon_root,
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    {
        let st = repo.read_state();
        assert!(!st.has_symlinks);
        assert!(st.path_to_idx.contains_key("sub/orig.rs"));
        assert!(st.dirs.iter().any(|d| d.rel_posix == "sub"));
    }

    // Replace tracked directory `sub` with an NTFS directory junction to `outside`.
    fs::remove_dir_all(&sub).unwrap();
    let mklink = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&sub)
        .arg(&outside)
        .output()
        .expect("spawn mklink /J");
    assert!(
        mklink.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&mklink.stdout),
        String::from_utf8_lossy(&mklink.stderr)
    );

    assert!(
        repo.apply_incremental_dirty_paths(&HashSet::from([sub.join("orig.rs")])),
        "a child-only notification must detect that its parent became a junction"
    );
    let dirty_set: HashSet<PathBuf> = HashSet::from([sub.clone()]);
    assert!(
        repo.apply_incremental_dirty_paths(&dirty_set),
        "symlink_metadata must detect NTFS junction replacement and require full sync"
    );

    // Even a plain `Modify(Any)` event on `sub` must trigger full rescan & mark `has_symlinks`.
    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![sub.clone()],
        attrs: Default::default(),
    });
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(
            st.has_symlinks,
            "replacing tracked directory with NTFS junction must set has_symlinks"
        );
        assert!(st.has_symlinks_in_scope(""));
        assert!(st.has_symlinks_in_scope("SUB"));
        assert!(st.has_symlinks_in_scope("sub/nested"));
        assert!(!st.has_symlinks_in_scope("submarine"));
        assert!(!st.has_symlinks_in_scope("keep.rs"));
        assert!(!st.path_to_idx.contains_key("sub/orig.rs"));
        assert!(!st.path_to_idx.contains_key("sub/secret.rs"));
        assert!(!st.dirs.iter().any(|d| d.rel_posix == "sub"));
        assert!(st.path_to_idx.contains_key("keep.rs"));
    }

    // Remove the junction cleanly before testing optional file-symlink replacement.
    fs::remove_dir(&sub).unwrap();
    repo.deliver_notify_event_for_test(
        Event::new(EventKind::Remove(notify::event::RemoveKind::Any)).add_path(sub),
    );
    repo.sync_if_needed(true);
    assert!(!repo.read_state().has_symlinks);

    // File symlink replacement when Developer Mode / SeCreateSymbolicLinkPrivilege is enabled.
    fs::remove_file(&keep).unwrap();
    match std::os::windows::fs::symlink_file(&outside_secret, &keep) {
        Ok(()) => {
            repo.deliver_notify_event_for_test(Event {
                kind: EventKind::Modify(ModifyKind::Any),
                paths: vec![keep.clone()],
                attrs: Default::default(),
            });
            repo.sync_if_needed(true);
            let st = repo.read_state();
            assert!(
                st.has_symlinks,
                "replacing tracked file with symlink must set has_symlinks"
            );
            assert!(
                !st.path_to_idx.contains_key("keep.rs"),
                "symlinked file must not remain indexed as a regular file"
            );
            let _ = fs::remove_file(&keep);
        }
        Err(err) => {
            let require = crate::env_flags::env_var_is_truthy("CI")
                || crate::env_flags::env_var_is_truthy("AGYRS_REQUIRE_SYMLINKS");
            let is_win_priv_err = err.kind() == std::io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(1314);
            if require || !is_win_priv_err {
                let _ = fs::remove_dir_all(&root);
                let _ = fs::remove_dir_all(&outside);
                panic!(
                    "dirty_refresh_marks_has_symlinks_when_tracked_entry_replaced_by_junction_or_symlink: file symlink creation failed: {err}"
                );
            }
            eprintln!(
                "[SKIP] dirty_refresh_marks_has_symlinks_when_tracked_entry_replaced_by_junction_or_symlink file symlink phase: unprivileged Windows symlink creation unavailable ({err})"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn dirty_refresh_purges_ghost_files_on_same_name_directory_recreation_and_rename() {
    use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};

    let root = make_local_test_dir("dirty-dir-replace");
    let staging_parent = make_local_test_dir("dirty-dir-staging");
    let canon_root = canonicalize_best_effort(&root);
    let gen_dir = canon_root.join("gen");
    let keep = canon_root.join("keep.rs");
    fs::create_dir_all(&gen_dir).unwrap();
    fs::write(
        gen_dir.join("ghost_v1.rs"),
        "pub fn ghost_only_v1() -> u32 { 1 }\n",
    )
    .unwrap();
    fs::write(&keep, "pub fn keep_stable() -> u32 { 2 }\n").unwrap();

    let repo = RepoHandle::new(
        canon_root,
        8 * 1024 * 1024,
        Arc::new(FileAstCache::new(1024 * 1024)),
        1,
        None,
    );
    repo.full_catalog_sync(true, true);
    assert_eq!(repo.full_sync_count(), 1);
    {
        let st = repo.read_state();
        assert!(st.path_to_idx.contains_key("gen/ghost_v1.rs"));
        let tri = st.trigrams.as_ref().expect("trigrams present");
        assert!(matches!(
            tri.query_literal("ghost_only_v1", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // 1) Delete `gen/` and rapidly recreate `gen/` with different files; deliver only
    //    directory-level `Remove(Any)` + `Create(Any)` (matching Windows ReadDirectoryChangesW).
    fs::remove_dir_all(&gen_dir).unwrap();
    fs::create_dir(&gen_dir).unwrap();
    fs::write(
        gen_dir.join("fresh_v2.rs"),
        "pub fn fresh_only_v2() -> u32 { 2 }\n",
    )
    .unwrap();

    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Remove(RemoveKind::Any),
        paths: vec![gen_dir.clone()],
        attrs: Default::default(),
    });
    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Create(CreateKind::Any),
        paths: vec![gen_dir.clone()],
        attrs: Default::default(),
    });
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        2,
        "same-name directory recreation must trigger full catalog sync"
    );
    {
        let st = repo.read_state();
        assert!(!st.path_to_idx.contains_key("gen/ghost_v1.rs"));
        assert!(st.path_to_idx.contains_key("gen/fresh_v2.rs"));
        let tri = st.trigrams.as_ref().expect("trigrams present");
        assert_eq!(
            tri.query_literal("ghost_only_v1", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("fresh_only_v2", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // 2) Directory rename/move overwrite (`mv gen bak && mv staging gen`) with only
    //    `Modify(Name(_))` directory events must purge old descendants and index new ones.
    let staging_dir = staging_parent.join("staging");
    let bak_dir = staging_parent.join("bak");
    fs::create_dir_all(&staging_dir).unwrap();
    fs::write(
        staging_dir.join("moved_v3.rs"),
        "pub fn moved_only_v3() -> u32 { 3 }\n",
    )
    .unwrap();
    fs::rename(&gen_dir, &bak_dir).unwrap();
    fs::rename(&staging_dir, &gen_dir).unwrap();

    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::From)),
        paths: vec![gen_dir.clone()],
        attrs: Default::default(),
    });
    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        paths: vec![gen_dir.clone()],
        attrs: Default::default(),
    });
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        3,
        "directory rename overwrite must trigger full catalog sync"
    );
    {
        let st = repo.read_state();
        assert!(!st.path_to_idx.contains_key("gen/fresh_v2.rs"));
        assert!(st.path_to_idx.contains_key("gen/moved_v3.rs"));
        let tri = st.trigrams.as_ref().expect("trigrams present");
        assert_eq!(
            tri.query_literal("fresh_only_v2", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("moved_only_v3", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // 3) Plain parent-dir `Modify(Any)` paired with atomic file rename inside `gen/` must stay
    //    incremental without triggering a full catalog rescan.
    std::thread::sleep(std::time::Duration::from_millis(15));
    let moved_file = gen_dir.join("moved_v3.rs");
    fs::write(&moved_file, "pub fn edited_in_place_v4() -> u32 { 4 }\n").unwrap();
    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![gen_dir],
        attrs: Default::default(),
    });
    repo.deliver_notify_event_for_test(Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        paths: vec![moved_file],
        attrs: Default::default(),
    });
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        3,
        "atomic rename of regular file with parent dir Modify(Any) must remain incremental"
    );
    {
        let st = repo.read_state();
        let idx = st.path_to_idx["gen/moved_v3.rs"];
        assert!(
            st.files[idx]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("edited_in_place_v4"))
        );
    }

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&staging_parent);
}

#[test]
fn lowercase_windows_drive_write_through_updates_incrementally_without_full_rescan() {
    fn with_lowercase_drive(p: &Path) -> PathBuf {
        let s = p.to_string_lossy();
        let mut chars = s.chars();
        if let (Some(d), Some(':')) = (chars.next(), chars.next())
            && d.is_ascii_alphabetic()
        {
            let rest: String = chars.collect();
            return PathBuf::from(format!("{}:{rest}", d.to_ascii_lowercase()));
        }
        p.to_path_buf()
    }

    let root = make_local_test_dir("drive-case-wt");
    let canon_root = canonicalize_best_effort(&root);
    let src_dir = canon_root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    let file_a = src_dir.join("a.rs");
    fs::write(&file_a, "pub fn initial_v1() -> u32 { 1 }\n").expect("write v1");

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&canon_root);
    repo.full_catalog_sync(true, true);
    assert_eq!(repo.full_sync_count(), 1);

    // 1. `engine.notify_paths_mutated` with lowercase drive letter (`d:\...`) must stay incremental.
    std::thread::sleep(std::time::Duration::from_millis(15));
    fs::write(&file_a, "pub fn updated_via_engine_v2() -> u32 { 2 }\n").expect("write v2");
    let lower_a = with_lowercase_drive(&file_a);
    engine.notify_paths_mutated(std::slice::from_ref(&lower_a));
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        1,
        "lowercase drive letter in notify_paths_mutated must not trigger full rescan"
    );
    {
        let st = repo.read_state();
        let idx = st.path_to_idx["src/a.rs"];
        assert!(
            st.files[idx]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("updated_via_engine_v2"))
        );
    }

    // 2. Direct pre-normalized lowercase drive path in `dirty.rs` must also stay incremental.
    std::thread::sleep(std::time::Duration::from_millis(15));
    fs::write(&file_a, "pub fn updated_via_dirty_v3() -> u32 { 3 }\n").expect("write v3");
    repo.apply_write_through_pre_normalized(vec![lower_a]);
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        1,
        "lowercase drive letter in dirty.rs must not trigger full rescan"
    );
    {
        let st = repo.read_state();
        let idx = st.path_to_idx["src/a.rs"];
        assert!(
            st.files[idx]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("updated_via_dirty_v3"))
        );
    }

    // 3. Real in-repo case-only rename (`src/a.rs` -> `src/A.rs`) must still trigger full rescan.
    let file_upper = src_dir.join("A.rs");
    fs::rename(&file_a, &file_upper).expect("case rename");
    engine.notify_paths_mutated(&[file_upper]);
    repo.sync_if_needed(true);
    assert_eq!(
        repo.full_sync_count(),
        2,
        "real in-repo case-only rename must trigger full rescan"
    );
    {
        let st = repo.read_state();
        assert!(!st.path_to_idx.contains_key("src/a.rs"));
        assert!(st.path_to_idx.contains_key("src/A.rs"));
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn invalidate_paths_with_repo_root_triggers_full_rescan_and_clears_ast_cache_subtree() {
    let base = make_local_test_dir("invalidate-root");
    let root = base.join("repo");
    let other_root = base.join("other_repo");
    fs::create_dir_all(root.join("src")).expect("mkdir src");
    fs::create_dir_all(other_root.join("src")).expect("mkdir other src");

    let canon_root = canonicalize_best_effort(&root);
    let canon_other = canonicalize_best_effort(&other_root);
    let file_a = canon_root.join("src").join("a.rs");
    let file_b = canon_root.join("src").join("b.rs");
    let other_file = canon_other.join("src").join("keep.rs");
    fs::write(&file_a, "pub fn before_drift_alpha() -> u32 { 1 }\n").expect("write a");
    fs::write(&file_b, "pub fn before_drift_beta() -> u32 { 2 }\n").expect("write b");
    fs::write(&other_file, "pub fn untouched_other() -> u32 { 3 }\n").expect("write other");

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&canon_root);
    repo.full_catalog_sync(true, true);
    let syncs_before = repo.full_sync_count();

    let fp_a = FileFingerprint::from_path(&file_a).expect("stat a");
    let fp_b = FileFingerprint::from_path(&file_b).expect("stat b");
    let fp_other = FileFingerprint::from_path(&other_file).expect("stat other");
    let seed_outline = |path: &Path, fp| {
        let source = fs::read_to_string(path).expect("read outline source");
        engine
            .ast_cache()
            .put_outline_canonical(path, fp, Arc::from(source), Arc::from([]));
    };
    seed_outline(&file_a, fp_a);
    seed_outline(&file_b, fp_b);
    seed_outline(&other_file, fp_other);
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_a, fp_a)
            .is_some()
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_b, fp_b)
            .is_some()
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&other_file, fp_other)
            .is_some()
    );

    let original_mtime = file_a.metadata().unwrap().modified().unwrap();
    let file_c = canon_root.join("src").join("c.rs");
    fs::write(&file_a, "pub fn after_drift_alpha() -> u32 { 99 }\n").expect("update a");
    fs::OpenOptions::new()
        .write(true)
        .open(&file_a)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    assert_eq!(FileFingerprint::from_path(&file_a), Some(fp_a));
    fs::remove_file(&file_b).expect("remove b");
    fs::write(&file_c, "pub fn added_by_drift_gamma() -> u32 { 7 }\n").expect("write c");

    // Passing `[repo_root]` (mirroring PreInvocation git-drift invalidation) must clear the
    // entire repo AST subtree and trigger a full rescan even under an active watcher.
    engine.invalidate_paths(std::slice::from_ref(&canon_root));

    assert_eq!(
        repo.full_sync_count(),
        syncs_before + 1,
        "invalidate_paths([repo_root]) must trigger full_rescan"
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_a, fp_a)
            .is_none(),
        "AST cache entry under repo root must be cleared"
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_b, fp_b)
            .is_none(),
        "removed file AST cache entry under repo root must be cleared"
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&other_file, fp_other)
            .is_some(),
        "unrelated repository AST cache entry must stay intact"
    );
    {
        let st = repo.read_state();
        assert!(!st.path_to_idx.contains_key("src/b.rs"));
        assert!(st.path_to_idx.contains_key("src/c.rs"));
        let idx_a = st.path_to_idx["src/a.rs"];
        assert!(
            st.files[idx_a]
                .text
                .as_deref()
                .is_some_and(|t| t.contains("after_drift_alpha"))
        );
        let tri = st.trigrams.as_ref().expect("trigrams refreshed");
        assert_eq!(
            tri.query_literal("before_drift_alpha", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("after_drift_alpha", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
        assert!(matches!(
            tri.query_literal("added_by_drift_gamma", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    // Directory-scoped invalidation must refresh its children under the same fingerprint.
    fs::write(&file_a, "pub fn other_drift_alpha() -> u32 { 99 }\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file_a)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    assert_eq!(FileFingerprint::from_path(&file_a), Some(fp_a));
    engine.invalidate_paths(&[canon_root.join("src")]);
    {
        let st = repo.read_state();
        assert!(
            st.files[st.path_to_idx["src/a.rs"]]
                .text
                .as_deref()
                .unwrap()
                .contains("other_drift_alpha")
        );
    }

    // Passing an enclosing ancestor directory must also invalidate and rescan child repos.
    let fp_c = FileFingerprint::from_path(&file_c).expect("stat c");
    seed_outline(&file_c, fp_c);
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_c, fp_c)
            .is_some()
    );
    let syncs_before_parent = repo.full_sync_count();
    engine.invalidate_paths(std::slice::from_ref(&base));
    assert_eq!(repo.full_sync_count(), syncs_before_parent + 1);
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_c, fp_c)
            .is_none()
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn write_through_during_pending_full_rescan_forces_rehash_for_same_size_same_mtime_edit() {
    let root = make_local_test_dir("forced-rehash");
    fs::create_dir_all(root.join("src")).expect("mkdir src");
    let canon_root = canonicalize_best_effort(&root);
    let file_a = canon_root.join("src").join("a.rs");
    let untouched = canon_root.join("src").join("untouched.rs");

    let original_text = "pub fn same_len_aaa() -> u32 { 1 }\n";
    let replaced_text = "pub fn same_len_bbb() -> u32 { 9 }\n";
    assert_eq!(original_text.len(), replaced_text.len());

    fs::write(&file_a, original_text).expect("write original a");
    fs::write(&untouched, "pub fn untouched_stable() -> u32 { 2 }\n").expect("write untouched");

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&canon_root);
    repo.full_catalog_sync(true, true);

    let orig_meta = fs::metadata(&file_a).expect("stat original a");
    let orig_mtime = orig_meta.modified().expect("modified time");
    let orig_fp = FileFingerprint::from_metadata(&orig_meta);
    engine.ast_cache().put_outline_canonical(
        &file_a,
        orig_fp,
        Arc::from(original_text),
        Arc::from([]),
    );

    // Simulate an already-pending full rescan (e.g. git drift or directory event).
    repo.mark_full_rescan_for_test();

    // Rewrite `a.rs` with identical byte length and restore the exact original mtime.
    fs::write(&file_a, replaced_text).expect("rewrite same len");
    fs::OpenOptions::new()
        .write(true)
        .open(&file_a)
        .expect("open for set_modified")
        .set_modified(orig_mtime)
        .expect("restore identical mtime");
    assert_eq!(
        FileFingerprint::from_path(&file_a),
        Some(orig_fp),
        "test precondition: rewritten file must keep identical (len, mtime_ns)"
    );

    // Deliver explicit write-through while `full_rescan == true`.
    let reads_before = repo.content_read_count();
    engine.notify_paths_mutated(std::slice::from_ref(&file_a));
    repo.sync_if_needed(true);

    assert_eq!(
        repo.content_read_count(),
        reads_before + 1,
        "forced rehash must re-read only the mutated write-through file, not untouched files"
    );
    assert!(
        engine
            .ast_cache()
            .get_outline_canonical(&file_a, orig_fp)
            .is_none(),
        "write-through must invalidate AST cache even under identical fingerprint"
    );
    {
        let st = repo.read_state();
        let idx = st.path_to_idx["src/a.rs"];
        assert_eq!(st.files[idx].text.as_deref(), Some(replaced_text));
        let tri = st.trigrams.as_ref().expect("trigrams rebuilt");
        assert_eq!(
            tri.query_literal("same_len_aaa", true),
            TrigramQueryResult::Candidates(vec![])
        );
        assert!(matches!(
            tri.query_literal("same_len_bbb", true),
            TrigramQueryResult::Candidates(ref v) if v.len() == 1
        ));
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn file_version_strictly_advances_across_incremental_dirty_and_full_sync() {
    let root = make_local_test_dir("file-version-monotonic");
    let canon_root = canonicalize_best_effort(&root);
    let file_a = canon_root.join("a.rs");
    fs::write(&file_a, "pub fn v1() {}\n").unwrap();

    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&canon_root);
    repo.full_catalog_sync(true, true);
    let v1 = {
        let st = repo.read_state();
        st.files[st.path_to_idx["a.rs"]].version
    };

    // Incremental update via `dirty.rs` must allocate a strictly newer version and advance `next_file_version`.
    fs::write(&file_a, "pub fn v2_longer() {}\n").unwrap();
    let dirty_set = std::collections::HashSet::from([file_a.clone()]);
    assert!(!repo.apply_incremental_dirty_paths(&dirty_set));
    let v2 = {
        let st = repo.read_state();
        st.files[st.path_to_idx["a.rs"]].version
    };
    assert!(
        v2 > v1,
        "dirty update must advance version: v1={v1} v2={v2}"
    );

    // Subsequent full sync must never reuse `v2`.
    fs::write(&file_a, "pub fn v3_even_longer() {}\n").unwrap();
    repo.full_catalog_sync(true, true);
    let v3 = {
        let st = repo.read_state();
        st.files[st.path_to_idx["a.rs"]].version
    };
    assert!(
        v3 > v2,
        "full sync after dirty update must not reuse version: v2={v2} v3={v3}"
    );

    let _ = fs::remove_dir_all(&root);
}
