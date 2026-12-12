use super::*;

#[test]
fn snapshot_reports_git_ownership_refusal_at_repo_root_and_in_subdirectories() {
    let repo = TempDirGuard::new("snapshot-ownership");
    run_git_sync(repo.path(), &["init", "-b", "main"]);
    let nested = repo.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let empty_config = repo.path().join("empty-git-config");
    std::fs::write(&empty_config, "").unwrap();
    let env = [
        ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
        ("GIT_CONFIG_GLOBAL", empty_config.to_str().unwrap()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    for cwd in [repo.path(), nested.as_path()] {
        let out = run_bin_with_env(
            &["snapshot", "--git-timeout-ms", "3000"],
            Some(cwd),
            None,
            &env,
            &["GIT_DIR", "GIT_WORK_TREE"],
        );
        let text = stdout_str(&out);
        assert!(
            out.status.success()
                && text.contains("Git: branch `main`")
                && text.contains("Working tree: unknown (Git refused dubious ownership"),
            "{text}"
        );
    }
}

#[test]
fn snapshot_and_outline_subcommands() {
    let ws = TempDirGuard::new("snap-outline");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn exported_fn(x: i32) -> i32 {\n    private_helper(x)\n}\n\nfn private_helper(x: i32) -> i32 {\n    x + 1\n}\n",
    )
    .expect("write lib.rs");

    let snap = run_bin(&["snapshot", "--max-bytes", "1500"], Some(root), None);
    assert_eq!(snap.status.code(), Some(0), "stderr: {}", stderr_str(&snap));
    let snap_out = stdout_str(&snap);
    assert!(snap_out.contains("Cargo.toml (demo-cli)"), "{snap_out}");
    assert!(snap_out.len() <= 1505, "len={}", snap_out.len());

    let outline = run_bin(&["outline", "src/lib.rs", "--exported"], Some(root), None);
    assert_eq!(
        outline.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&outline)
    );
    let out_text = stdout_str(&outline);
    assert!(out_text.contains("exported_fn"), "{out_text}");
    assert!(!out_text.contains("private_helper"), "{out_text}");

    let missing = run_bin(&["outline", "src/missing.rs"], Some(root), None);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr_str(&missing).contains("ERROR"));

    // Explicit --max-chars > 9800 must auto-raise default inline_max_bytes without --max-bytes.
    let mut big_src = String::new();
    for i in 0..400 {
        big_src.push_str(&format!(
            "pub fn generated_symbol_name_for_budget_test_{i:03}(value: i32) -> i32 {{ value + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/big.rs"), big_src).expect("write big.rs");
    let big_outline = run_bin(
        &["outline", "src/big.rs", "--max-chars", "12000"],
        Some(root),
        None,
    );
    assert_eq!(
        big_outline.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&big_outline)
    );
    let big_out = stdout_str(&big_outline);
    assert!(
        big_out.len() > 9_800,
        "outline --max-chars 12000 should exceed default 9800B cap (got {}B)",
        big_out.len()
    );
}

#[test]
fn outline_directory_view_and_kinds_subcommand() {
    let ws = TempDirGuard::new("outline-dir-kinds");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src/sub")).expect("mkdir src/sub");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub struct Engine;\npub fn boot() {}\nfn internal_boot() {}\n",
    )
    .expect("write lib.rs");
    std::fs::write(
        root.join("src/sub/worker.rs"),
        "pub enum Status { Idle, Busy }\npub fn tick() {}\n",
    )
    .expect("write worker.rs");
    std::fs::write(root.join("src/sub/priv.rs"), "struct PrivateOnly;\n").expect("write priv.rs");

    // 1. Directory input defaults to compact names view + exported focus.
    let dir_auto = run_bin(&["outline", "src"], Some(root), None);
    assert_eq!(
        dir_auto.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&dir_auto)
    );
    let auto_text = stdout_str(&dir_auto);
    assert!(auto_text.contains("struct: Engine"), "{auto_text}");
    assert!(auto_text.contains("enum: Status"), "{auto_text}");
    assert!(!auto_text.contains("PrivateOnly"), "{auto_text}");

    // 2. --no-exported + --kinds (and --type alias) includes private structs and filters out fns.
    let kinds_out = run_bin(
        &["outline", "src", "--no-exported", "--type", "struct,enum"],
        Some(root),
        None,
    );
    assert_eq!(
        kinds_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&kinds_out)
    );
    let kinds_text = stdout_str(&kinds_out);
    assert!(kinds_text.contains("Engine"), "{kinds_text}");
    assert!(kinds_text.contains("Status"), "{kinds_text}");
    assert!(kinds_text.contains("PrivateOnly"), "{kinds_text}");
    assert!(!kinds_text.contains("boot"), "{kinds_text}");

    // 3. --view standard forces line-ranged outline on directory.
    let std_out = run_bin(
        &["outline", "src", "--view", "standard", "-k", "fn"],
        Some(root),
        None,
    );
    assert_eq!(
        std_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&std_out)
    );
    let std_text = stdout_str(&std_out);
    assert!(std_text.contains("L2 [fn] boot"), "{std_text}");
    assert!(std_text.contains("L2 [fn] tick"), "{std_text}");
    assert!(!std_text.contains("Engine"), "{std_text}");

    // 4. Invalid --view returns CLI usage exit code 2.
    let bad_view = run_bin(&["outline", "src", "--view", "bogus"], Some(root), None);
    assert_eq!(bad_view.status.code(), Some(2));
    assert!(stderr_str(&bad_view).contains("invalid --view"));

    // 5. CLI --json-stdin with higher-priority mode must not be downgraded by --view,
    //    and CLI emits matching precedence notes.
    let json_prec = run_bin(
        &["outline", "--json-stdin", "--view", "names"],
        Some(root),
        Some(br#"{"paths":["src/lib.rs"],"signatures":true}"#),
    );
    assert_eq!(
        json_prec.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&json_prec)
    );
    let json_prec_text = stdout_str(&json_prec);
    assert!(
        json_prec_text.contains("[note: signatures takes precedence over view]"),
        "{json_prec_text}"
    );
    assert!(json_prec_text.contains("pub fn boot()"), "{json_prec_text}");
}

#[test]
fn search_single_flags_and_bom_json_stdin_batch() {
    let ws = TempDirGuard::new("search");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/app.rs"),
        "pub fn compute_total(a: i32) -> i32 {\n    a * 2\n}\n\npub fn caller() -> i32 {\n    compute_total(21)\n}\n",
    )
    .expect("write app.rs");

    let single = run_bin(
        &["search", "-w", "--enclosing", "compute_total", "-p", "src"],
        Some(root),
        None,
    );
    assert_eq!(
        single.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&single)
    );
    let single_out = stdout_str(&single);
    assert!(single_out.contains("1 def, 1 ref"), "{single_out}");
    assert!(single_out.contains("caller"), "{single_out}");

    // Batch JSON via stdin with leading UTF-8 BOM (Windows PowerShell scenario).
    let batch_json = format!(
        "\u{feff}{}",
        json!([
            { "type": "glob", "pattern": "**/*.rs", "with_stats": true },
            { "type": "text", "pattern": "compute_total", "output_mode": "count" }
        ])
    );
    let batch = run_bin(
        &["search", "--json-stdin"],
        Some(root),
        Some(batch_json.as_bytes()),
    );
    assert_eq!(
        batch.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&batch)
    );
    let batch_out = stdout_str(&batch);
    assert!(batch_out.contains("## Query 1 [glob]"), "{batch_out}");
    assert!(batch_out.contains("## Query 2 [text]"), "{batch_out}");
    assert!(batch_out.contains("src/app.rs"), "{batch_out}");
}

#[test]
fn search_fuzzy_ranks_paths_and_respects_scope_and_ignores() {
    let ws = TempDirGuard::new("fuzzy");
    let root = ws.path();
    for rel in [
        "src/UserProfile.rs",
        "src/user_profile.rs",
        "src/makeup.rs",
        "src/a/UP.rs",
        "src/z/UP.rs",
        "src/setup.rs",
        "src/upper.rs",
        "src/ignored/up",
        "elsewhere/up",
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, []).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    let search = |args: &[&str]| {
        let out = run_bin(args, Some(root), None);
        assert!(out.status.success(), "{}", stderr_str(&out));
        stdout_str(&out).trim().to_owned()
    };
    let query = ["search", "--fuzzy", "-p", "src", "up"];
    let top = search(&query);
    assert_eq!(top.lines().count(), 5);
    assert_eq!(
        top.lines().take(3).collect::<Vec<_>>(),
        ["src/a/UP.rs", "src/z/UP.rs", "src/upper.rs"]
    );
    assert!(top.lines().any(|p| p == "src/UserProfile.rs"));
    assert_eq!(top, search(&query));
    assert_eq!(
        search(&["search", "--fuzzy", "-p", "src", "up", "--max-chars", "12"]),
        "src/a/UP.rs"
    );
    let tiny = run_bin(
        &["search", "--fuzzy", "up", "--max-chars", "2"],
        Some(root),
        None,
    );
    assert!(!tiny.status.success());
    assert!(tiny.stdout.is_empty());
    assert!(stderr_str(&tiny).contains("--max-chars"));
    assert_eq!(
        search(&[
            "search",
            "--fuzzy",
            "-p",
            "src",
            "--include-ignored",
            "--max-results",
            "1",
            "up"
        ]),
        "src/ignored/up"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "profile", "src", "--max-results", "1"]),
        "src/UserProfile.rs"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "src\\z", "up", "--max-results", "1"]),
        "src/z/UP.rs"
    );
    assert_eq!(
        search(&["search", "--fuzzy", "-p", "src", "--max-depth", "1", "z/up"]),
        "(no files matched)"
    );
}

#[test]
fn search_git_preserves_subcommand_flags_and_apostrophe_queries() {
    let ws = TempDirGuard::new("search-git-flags");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/hello.txt"), "HELLO_WORLD\n").expect("write hello.txt");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "don't break quoting"]);
    std::fs::write(root.join("untracked.txt"), "pending\n").expect("write untracked.txt");

    // `-s` after `status` must pass through to `git status -s` instead of search's `-s`.
    let status_short = run_bin(&["search", "-t", "git", "status", "-s"], Some(root), None);
    assert_eq!(
        status_short.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&status_short)
    );
    assert!(
        stdout_str(&status_short).contains("?? untracked.txt"),
        "expected short git status output, got: {}",
        stdout_str(&status_short)
    );

    // `-i` after `grep` must pass through to `git grep -i` instead of search's `-i`.
    let grep_ci = run_bin(
        &["search", "-t", "git", "grep", "-i", "hello_world"],
        Some(root),
        None,
    );
    assert_eq!(
        grep_ci.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&grep_ci)
    );
    assert!(
        stdout_str(&grep_ci).contains("HELLO_WORLD"),
        "expected case-insensitive git grep match, got: {}",
        stdout_str(&grep_ci)
    );

    // Single quotes in git flags (`--grep=don't`) must round-trip without Unterminated quote.
    let log_grep = run_bin(
        &["search", "-t", "git", "log", "--oneline", "--grep=don't"],
        Some(root),
        None,
    );
    assert_eq!(
        log_grep.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&log_grep)
    );
    assert!(
        stdout_str(&log_grep).contains("don't break quoting"),
        "expected commit message match, got: {}",
        stdout_str(&log_grep)
    );

    // Search options before the git subcommand and explicit `--` must still work.
    let with_cwd = run_bin(
        &[
            "search",
            "-t",
            "git",
            "--cwd",
            root.to_str().expect("utf8 root"),
            "status",
            "-s",
        ],
        None,
        None,
    );
    assert_eq!(
        with_cwd.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&with_cwd)
    );
    assert!(stdout_str(&with_cwd).contains("?? untracked.txt"));

    let with_sep = run_bin(
        &["search", "-t", "git", "--", "status", "-s"],
        Some(root),
        None,
    );
    assert_eq!(
        with_sep.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&with_sep)
    );
    assert!(stdout_str(&with_sep).contains("?? untracked.txt"));
}

#[test]
fn search_max_depth_cli_valid_and_invalid_bounds() {
    let ws = TempDirGuard::new("search-max-depth");
    let root = ws.path();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    std::fs::write(root.join("top.txt"), "needle_depth\n").expect("write top.txt");
    std::fs::write(root.join("a/level2.txt"), "needle_depth\n").expect("write level2.txt");
    std::fs::write(root.join("a/b/level3.txt"), "needle_depth\n").expect("write level3.txt");

    let d1 = run_bin(
        &["search", "--max-depth", "1", "needle_depth"],
        Some(root),
        None,
    );
    assert_eq!(d1.status.code(), Some(0), "stderr: {}", stderr_str(&d1));
    let d1_out = stdout_str(&d1);
    assert!(d1_out.contains("top.txt"), "{d1_out}");
    assert!(!d1_out.contains("level2.txt"), "{d1_out}");
    assert!(!d1_out.contains("level3.txt"), "{d1_out}");

    let d2 = run_bin(
        &["search", "--max-depth=2", "needle_depth"],
        Some(root),
        None,
    );
    assert_eq!(d2.status.code(), Some(0), "stderr: {}", stderr_str(&d2));
    let d2_out = stdout_str(&d2);
    assert!(d2_out.contains("top.txt"), "{d2_out}");
    assert!(d2_out.contains("level2.txt"), "{d2_out}");
    assert!(!d2_out.contains("level3.txt"), "{d2_out}");

    for bad in ["0", "33", "not-a-number"] {
        let out = run_bin(
            &["search", "--max-depth", bad, "needle_depth"],
            Some(root),
            None,
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for --max-depth {bad}, stderr: {}",
            stderr_str(&out)
        );
    }

    let mixed = run_bin(
        &["search", "--json-stdin", "--max-depth", "2"],
        Some(root),
        Some(br#"[{"type":"text","pattern":"needle_depth"}]"#),
    );
    assert_eq!(
        mixed.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&mixed)
    );
    assert!(stderr_str(&mixed).contains("cannot be mixed"));
}

#[test]
fn outline_rejects_removed_source_selectors() {
    for flag in ["--start-line", "--end-line", "--include-body", "--body"] {
        let out = run_bin(&["outline", "lib.rs", flag], None, None);
        assert_eq!(out.status.code(), Some(2), "{}", stderr_str(&out));
        assert!(stderr_str(&out).contains(flag));
    }
}
