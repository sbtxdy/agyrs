use super::*;

#[test]
fn diagnostics_preserves_path_order_and_hyphenated_values() {
    let ws = TempDirGuard::new("diagnostic-order");
    for name in ["first.toml", "-second.toml", "--from-deps"] {
        std::fs::write(ws.path().join(name), "bad = [}\n").expect("seed invalid file");
    }
    for prefix in [
        &["diagnostics"][..],
        &["analyze", "diagnostics"],
        &["analyze", "--action=diagnostics"],
    ] {
        for (paths, expected, excluded) in [
            (
                &["first.toml", "--path", "-second.toml"][..],
                "first.toml",
                "-second.toml",
            ),
            (
                &["-p=-second.toml", "first.toml"],
                "-second.toml",
                "first.toml",
            ),
            (
                &["--path", "-second.toml", "--", "first.toml"],
                "-second.toml",
                "first.toml",
            ),
        ] {
            let args = [prefix, &["--no-ipc", "--max-results", "1"], paths].concat();
            let out = run_bin_with_env(
                &args,
                Some(ws.path()),
                None,
                &[("AGYRS_LSP_DISABLE", "1")],
                &[],
            );
            assert!(out.status.success(), "{args:?}: {}", stderr_str(&out));
            let text = stdout_str(&out);
            assert!(
                text.contains(&format!("  {expected}:1:")),
                "{args:?}: {text}"
            );
            assert!(
                !text.contains(&format!("  {excluded}:1:")),
                "{args:?}: {text}"
            );
        }
    }

    for (pattern, expected) in [("-*", "-second.toml"), ("--from-deps", "--from-deps")] {
        let out = run_bin(
            &["pack", "--no-ipc", "--include", pattern],
            Some(ws.path()),
            None,
        );
        assert!(out.status.success(), "{}", stderr_str(&out));
        assert!(stdout_str(&out).contains(expected), "{}", stdout_str(&out));
    }
}

#[test]
fn new_cli_flags_and_analyze_subcommands_end_to_end() {
    let ws = TempDirGuard::new("analyze-e2e");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/a.ts"),
        "import { helper } from './b';\n/** Adds one. */\nexport function alpha(x: number): number {\n  // helper comment\n  const s = 'helper';\n  return helper(x);\n}\n",
    )
    .expect("write a.ts");
    std::fs::write(
        root.join("src/b.ts"),
        "import { alpha } from './a';\nexport function helper(n: number): number {\n  return n > 0 ? alpha(n - 1) : 0;\n}\n",
    )
    .expect("write b.ts");

    // Outline API signatures and read the named implementation.
    let sigs = run_bin(&["outline", "src/a.ts", "--signatures"], Some(root), None);
    assert_eq!(sigs.status.code(), Some(0), "stderr: {}", stderr_str(&sigs));
    let sigs_out = stdout_str(&sigs);
    assert!(sigs_out.contains("Adds one."), "{sigs_out}");
    assert!(sigs_out.contains("export function alpha"), "{sigs_out}");
    assert!(!sigs_out.contains("return helper(x);"), "{sigs_out}");

    let body = run_bin(&["read", "src/a.ts::alpha"], Some(root), None);
    assert_eq!(body.status.code(), Some(0), "stderr: {}", stderr_str(&body));
    assert!(stdout_str(&body).contains("return helper(x);"));

    // search --code-only --role ref
    let searched = run_bin(
        &[
            "search",
            "helper",
            "-p",
            "src",
            "--code-only",
            "--role",
            "ref",
        ],
        Some(root),
        None,
    );
    assert_eq!(
        searched.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&searched)
    );
    let searched_out = stdout_str(&searched);
    assert!(searched_out.contains("return helper(x);"), "{searched_out}");
    assert!(!searched_out.contains("helper comment"), "{searched_out}");
    assert!(
        !searched_out.contains("const s = 'helper'"),
        "{searched_out}"
    );

    // dep-graph with cycle detection
    let dg = run_bin(&["dep-graph", "src/a.ts"], Some(root), None);
    assert_eq!(dg.status.code(), Some(0), "stderr: {}", stderr_str(&dg));
    let dg_out = stdout_str(&dg);
    assert!(dg_out.contains("src/b.ts"), "{dg_out}");
    assert!(dg_out.contains("Cycles"), "{dg_out}");

    // apply --syntax-check strict rejects broken TS without modifying disk
    let bad_patch = json!([
        {
            "path": "src/a.ts",
            "hunks": [
                { "target": "return helper(x);", "replacement": "return helper(x;" }
            ]
        }
    ])
    .to_string();
    let strict_err = run_bin(
        &["apply", "--json-stdin", "--syntax-check", "strict"],
        Some(root),
        Some(bad_patch.as_bytes()),
    );
    assert_eq!(strict_err.status.code(), Some(1));
    assert!(stderr_str(&strict_err).contains("Syntax check failed"));
    assert!(
        std::fs::read_to_string(root.join("src/a.ts"))
            .expect("read a.ts")
            .contains("return helper(x);")
    );
}

#[test]
fn cli_regressions_diff_impact_ext_diff_single_json_cwd_and_flag_checks() {
    let ws = TempDirGuard::new("cli-regressions");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/api.ts"),
        "export function fetchItem(id: string): string {\n  return id;\n}\n",
    )
    .expect("write api.ts");
    std::fs::write(
        root.join("src/caller.ts"),
        "import { fetchItem } from './api';\nexport const res = fetchItem('1');\n",
    )
    .expect("write caller.ts");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "init"]);

    // Modify signature + add untracked code file, then run `diff-impact --base HEAD`.
    std::fs::write(
        root.join("src/api.ts"),
        "export function fetchItem(id: string, strict: boolean): string {\n  return strict ? id : '';\n}\n",
    )
    .expect("modify api.ts");
    std::fs::write(
        root.join("src/extra.ts"),
        "export function brandNewFn(): number { return 1; }\n",
    )
    .expect("write extra.ts");

    let di = run_bin(&["diff-impact", "--base", "HEAD"], Some(root), None);
    assert_eq!(di.status.code(), Some(0), "stderr: {}", stderr_str(&di));
    let di_out = stdout_str(&di);
    assert!(di_out.contains("SIG CHANGED"), "{di_out}");
    assert!(di_out.contains("src/caller.ts"), "{di_out}");
    assert!(di_out.contains("brandNewFn"), "{di_out}");

    // Real git config diff.external must NOT execute under `search -t git diff` (--no-ext-diff).
    let marker = root.join("pwned-ext-diff.txt");
    run_git_sync(
        root,
        &[
            "config",
            "diff.external",
            &format!(
                "sh -c 'echo PWNED > \"{}\"'",
                marker.to_string_lossy().replace('\\', "/")
            ),
        ],
    );
    let git_diff = run_bin(
        &["search", "-t", "GIT", "diff", "--", "src/api.ts"],
        Some(root),
        None,
    );
    assert_eq!(
        git_diff.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&git_diff)
    );
    assert!(
        stdout_str(&git_diff).contains("strict: boolean"),
        "{}",
        stdout_str(&git_diff)
    );
    assert!(!marker.exists(), "diff.external must never execute");

    // Single-query JSON stdin with `cwd` inside the object must honor `cwd`.
    let single_json = json!({
        "type": "text",
        "pattern": "brandNewFn",
        "cwd": root.to_string_lossy()
    })
    .to_string();
    let single = run_bin(
        &["search", "--json-stdin"],
        Some(&std::env::temp_dir()),
        Some(single_json.as_bytes()),
    );
    assert_eq!(
        single.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&single)
    );
    assert!(
        stdout_str(&single).contains("src/extra.ts"),
        "{}",
        stdout_str(&single)
    );

    // Unknown root / mcp flags fail fast with exit 2 instead of hanging in stdio MCP server.
    for args in [&["--definitely-unknown-flag"][..], &["mcp", "--bogus"][..]] {
        let out = run_bin(args, Some(root), None);
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?}, stderr={}",
            stderr_str(&out)
        );
    }

    // apply --max-verify-chars below MIN_VERIFY_MAX_CHARS (200) must exit 2.
    let bad_mvc = run_bin(
        &["apply", "--max-verify-chars", "50"],
        Some(root),
        Some(b"[]"),
    );
    assert_eq!(
        bad_mvc.status.code(),
        Some(2),
        "stderr: {}",
        stderr_str(&bad_mvc)
    );
}

#[test]
fn cli_json_max_chars_raises_default_max_bytes_across_read_tools() {
    let ws = TempDirGuard::new("json-max-chars");
    let root = ws.path();
    run_git_sync(root, &["init"]);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/impact.rs"),
        "pub fn seed_fn() -> i32 { 0 }\n",
    )
    .expect("write seed impact.rs");
    run_git_sync(root, &["add", "."]);
    run_git_sync(root, &["commit", "-m", "init"]);

    // 1. Seed large Rust file for `outline` and `search`.
    let mut big_symbols = String::new();
    for i in 0..750 {
        big_symbols.push_str(&format!(
            "pub fn generated_budget_symbol_{i:03}(longer_argument_name: i32) -> i32 {{ longer_argument_name + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/big_symbols.rs"), big_symbols).expect("write big_symbols.rs");

    // Generate one complete symbol section well above the 9,800 B default (and 16 KiB) within the 20,000-byte override.
    let mut big_impact = String::from("pub fn seed_fn() -> i32 { 0 }\n");
    for i in 0..400 {
        big_impact.push_str(&format!(
            "pub fn added_diff_impact_budget_fn_{i:03}(input_val: i32) -> i32 {{ input_val + {i} }}\n"
        ));
    }
    std::fs::write(root.join("src/impact.rs"), big_impact).expect("write big impact.rs");

    // 3. Seed 750 TypeScript modules imported by `src/entry.ts` for `dep-graph`.
    let mut entry_ts = String::new();
    for i in 0..750 {
        let mod_name = format!("dep_graph_budget_module_{i:03}");
        std::fs::write(
            root.join(format!("src/{mod_name}.ts")),
            format!("export const v = {i};\n"),
        )
        .expect("write ts module");
        entry_ts.push_str(&format!(
            "import {{ v as v_{i:03} }} from './{mod_name}';\n"
        ));
    }
    entry_ts.push_str("export const total = v_000;\n");
    std::fs::write(root.join("src/entry.ts"), entry_ts).expect("write entry.ts");

    let cases: [(&str, String); 4] = [
        (
            "search",
            json!({
                "queries": [{
                    "type": "text",
                    "pattern": "generated_budget_symbol_",
                    "path": "src/big_symbols.rs",
                    "max_results": 200
                }],
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "outline",
            json!({
                "paths": ["src/big_symbols.rs"],
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "diff-impact",
            json!({
                "base": "HEAD",
                "paths": ["src/impact.rs"],
                "with_callers": false,
                "max_chars": 20000
            })
            .to_string(),
        ),
        (
            "dep-graph",
            json!({
                "paths": ["src/entry.ts"],
                "direction": "deps",
                "detect_cycles": false,
                "max_chars": 20000
            })
            .to_string(),
        ),
    ];

    for (subcmd, payload) in &cases {
        let raised = run_bin_with_env(
            &[subcmd, "--json-stdin", "--no-ipc"],
            Some(root),
            Some(payload.as_bytes()),
            &[],
            &["AGYRS_MAX_INLINE_BYTES"],
        );
        assert_eq!(
            raised.status.code(),
            Some(0),
            "{subcmd} raised stderr: {}",
            stderr_str(&raised)
        );
        let raised_out = stdout_str(&raised);
        let raised_len = raised_out.trim_end_matches(['\r', '\n']).len();
        assert!(
            raised_len > 16_384,
            "{subcmd} JSON max_chars=20000 should exceed 16384B (well above the 9800B default; got {raised_len}B)"
        );
        assert!(
            raised_len <= 20_000,
            "{subcmd} JSON max_chars=20000 must stay within 20000B budget (got {raised_len}B)"
        );

        let capped = run_bin_with_env(
            &[subcmd, "--json-stdin", "--no-ipc", "--max-bytes", "9800"],
            Some(root),
            Some(payload.as_bytes()),
            &[],
            &["AGYRS_MAX_INLINE_BYTES"],
        );
        assert_eq!(
            capped.status.code(),
            Some(0),
            "{subcmd} capped stderr: {}",
            stderr_str(&capped)
        );
        let capped_out = stdout_str(&capped);
        let capped_len = capped_out.trim_end_matches(['\r', '\n']).len();
        assert!(
            capped_len <= 9_800,
            "{subcmd} explicit --max-bytes 9800 must cap output (got {capped_len}B)"
        );
    }
}

#[test]
fn cli_refs_repo_map_and_pack_work_end_to_end() {
    let ws = TempDirGuard::new("cli-refs-repomap-pack");
    let root = ws.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("package.json"),
        "{\n  \"name\": \"e2e-cli-pack\",\n  \"private\": true\n}\n",
    )
    .expect("write package.json");
    std::fs::write(
        root.join("src/hub.ts"),
        "export function computeScore(val: number): number {\n  const internalScale = 10;\n  return val * internalScale;\n}\n",
    )
    .expect("write hub.ts");
    std::fs::write(
        root.join("src/entry.ts"),
        "import { computeScore } from './hub';\nexport function runEntry(): number {\n  return computeScore(3);\n}\n",
    )
    .expect("write entry.ts");

    let refs = run_bin(
        &["refs", "computeScore", "--def-file", "src/hub.ts"],
        Some(root),
        None,
    );
    assert_eq!(refs.status.code(), Some(0), "stderr: {}", stderr_str(&refs));
    let refs_out = stdout_str(&refs);
    assert!(refs_out.contains("Confirmed Importers"), "{refs_out}");
    assert!(refs_out.contains("src/entry.ts:3"), "{refs_out}");

    let rmap = run_bin(
        &["repo-map", "--focus", "src/entry.ts", "--max-files", "10"],
        Some(root),
        None,
    );
    assert_eq!(rmap.status.code(), Some(0), "stderr: {}", stderr_str(&rmap));
    let rmap_out = stdout_str(&rmap);
    assert!(rmap_out.contains("## src/entry.ts [seed"), "{rmap_out}");
    assert!(rmap_out.contains("## src/hub.ts"), "{rmap_out}");

    let out_file = root.join("context-pack.md");
    let pack = run_bin(
        &[
            "pack",
            "src/entry.ts",
            "--from-deps",
            "--compress",
            "deps",
            "--out",
            &out_file.to_string_lossy(),
        ],
        Some(root),
        None,
    );
    assert_eq!(pack.status.code(), Some(0), "stderr: {}", stderr_str(&pack));
    let pack_stdout = stdout_str(&pack);
    assert!(
        pack_stdout.contains("Wrote packed context to"),
        "{pack_stdout}"
    );
    let packed = std::fs::read_to_string(&out_file).expect("read packed output file");
    assert!(packed.contains("Pack Context: 2/2 files"), "{packed}");
    assert!(packed.contains("## src/entry.ts [seed,"), "{packed}");
    assert!(
        packed.contains("## src/hub.ts [dep hop:1, skeleton"),
        "{packed}"
    );
    assert!(
        !packed.contains("internalScale"),
        "deps compression must skeletonize dependency:\n{packed}"
    );
}

#[test]
fn analyze_cli_json_stdin_and_profile_gating_end_to_end() {
    let ws = TempDirGuard::new("analyze-cli-it");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(
        ws.path().join("src/lib.rs"),
        "pub fn target_fn() -> usize { 1 }\npub fn caller_fn() -> usize { target_fn() }\n",
    )
    .expect("write lib.rs");
    let cwd = ws.path().to_string_lossy().into_owned();

    let ok_out = run_bin(
        &["analyze", "--cwd", &cwd, "--no-ipc", "--json-stdin"],
        None,
        Some(br#"{"action":"symbol_refs","symbol":"target_fn"}"#),
    );
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&ok_out)
    );
    let stdout = stdout_str(&ok_out);
    assert!(
        stdout.contains("src/lib.rs") && stdout.contains("caller_fn"),
        "unexpected analyze output: {stdout}"
    );

    let shell_gated = run_bin(
        &[
            "--profile",
            "shell",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(shell_gated.status.code(), Some(1));
    assert!(
        stderr_str(&shell_gated).contains("analyze is disabled on this tool surface"),
        "stderr: {}",
        stderr_str(&shell_gated)
    );

    let subset_gated = run_bin(
        &[
            "--tools",
            "quick_outline",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(subset_gated.status.code(), Some(1));
    assert!(
        stderr_str(&subset_gated).contains("analyze is disabled on this tool surface"),
        "stderr: {}",
        stderr_str(&subset_gated)
    );

    let explicit_ok = run_bin(
        &[
            "--tools",
            "analyze",
            "analyze",
            "--cwd",
            &cwd,
            "--no-ipc",
            "--json-stdin",
        ],
        None,
        Some(br#"{"action":"repo_map"}"#),
    );
    assert_eq!(
        explicit_ok.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&explicit_ok)
    );
    assert!(
        stdout_str(&explicit_ok).contains("src/lib.rs"),
        "{}",
        stdout_str(&explicit_ok)
    );
}
