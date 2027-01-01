//! Unit and integration tests for directory scanning, `view: "names"`, and `kinds` filtering.

use super::{TempWorkspace, block_on};
use crate::dir_scan::{OutlineTarget, expand_outline_paths_with_caps};
use crate::tool::run_quick_outline_with_dir_cap;
use crate::{QuickOutlineRequest, TreeSitterAstAnalyzer, run_quick_outline};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::encoding::RequestedEncoding;
use serde_json::json;

#[test]
fn grammar_profile_matches_file_directory_and_slice_queries() {
    use agyrs_core::AstAnalyzer;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::path::Path;

    let ws = TempWorkspace::new("grammar-profile");
    let cases = [
        ("extra/Main.cs", "public class Main {}"),
        ("extra/api.php", "<?php function serve() {}"),
        ("extra/api.rb", "def serve\nend"),
        ("extra/Gemfile", "def serve\nend"),
    ];
    for (path, source) in cases {
        ws.write(path, source);
        assert!(TreeSitterAstAnalyzer.is_supported_path(Path::new(path)));
        assert!(
            TreeSitterAstAnalyzer
                .check_syntax(Path::new(path), source)
                .supported
        );
        let out = block_on(run_quick_outline(
            json!({"paths":[path]}),
            &ws.dir,
            ToolRuntimeConfig::default(),
        ));
        assert!(!out.is_error, "{}", out.text);
    }
    ws.write("lib.rs", "pub fn retained() {}\n");
    for engine in [None, Some(WorkspaceEngine::global())] {
        let config = ToolRuntimeConfig::default().with_workspace_engine(engine);
        let only = block_on(run_quick_outline(
            json!({"paths":["extra"]}),
            &ws.dir,
            config,
        ));
        assert!(!only.is_error, "{}", only.text);
        let mixed = block_on(run_quick_outline(json!({"paths":["."]}), &ws.dir, config));
        assert!(
            !mixed.is_error && mixed.text.contains("retained"),
            "{}",
            mixed.text
        );
        for name in ["c-sharp", "php", "ruby"] {
            let note = agyrs_core::lang::grammar_unavailable(name);
            assert!(!only.text.contains(&note), "{}", only.text);
            assert!(!mixed.text.contains(&note), "{}", mixed.text);
        }
        let read = block_on(crate::run_read_slices(
            json!({"slices":[
                {"path":"extra/api.rb","symbol":"serve"},
                {"path":"extra/api.rb","start_line":1,"end_line":1}
            ]}),
            &ws.dir,
            config,
        ));
        assert!(read.text.contains("def serve"), "{}", read.text);
        assert!(!read.text.contains("grammar 'ruby'"), "{}", read.text);
    }
}

#[test]
fn directory_paths_expand_respect_ignores_and_deduplicate() {
    let ws = TempWorkspace::new("dir_expand");
    ws.write(".gitignore", "ignored_dir/\n*.gen.rs\n");
    ws.write(
        "src/lib.rs",
        "pub struct Core;\npub fn boot() {}\nfn priv_fn() {}\n",
    );
    ws.write("src/sub/mod.rs", "pub enum Mode { Fast, Safe }\n");
    ws.write("src/ignored_dir/skip.rs", "pub fn should_not_appear() {}\n");
    ws.write("src/auto.gen.rs", "pub fn generated_skip() {}\n");
    ws.write("src/bundle.min.js", "export function bundledSkip() {}\n");
    ws.write(
        "src/node_modules/pkg/index.ts",
        "export function depSkip() {}\n",
    );
    ws.write("src/.hidden/secret.rs", "pub fn hidden_skip() {}\n");
    ws.write("src/.tmp.agy-tmp-123", "pub fn transient_skip() {}\n");
    ws.write("src/Cargo.lock", "[[package]]\nname = \"x\"\n");
    ws.write("src/image.png", "not-a-supported-file");

    let cfg = ToolRuntimeConfig::default();

    // Passing directory + explicit duplicate file inside it deduplicates cleanly and respects ignores.
    let out = block_on(run_quick_outline(
        json!({ "paths": ["src", "src/lib.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("Core"), "missing Core:\n{}", out.text);
    assert!(!out.text.contains("bundledSkip"), "{}", out.text);
    assert!(out.text.contains("boot"), "missing boot:\n{}", out.text);
    assert!(out.text.contains("Mode"), "missing Mode:\n{}", out.text);
    assert!(
        !out.text.contains("priv_fn"),
        "auto dir names should default to exported:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("should_not_appear"),
        ".gitignore dir leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("generated_skip"),
        ".gitignore glob leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("depSkip"),
        "node_modules leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("hidden_skip"),
        "hidden dir leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("transient_skip"),
        "transient file leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("Cargo.lock"),
        "lockfile leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("image.png"),
        "unsupported file leaked:\n{}",
        out.text
    );
    assert_eq!(
        out.text.matches("lib.rs").count(),
        1,
        "lib.rs should be deduplicated:\n{}",
        out.text
    );

    // Empty directory returns non-error informative notice.
    std::fs::create_dir_all(ws.dir.join("empty_dir")).expect("mkdir empty_dir");
    let empty_out = block_on(run_quick_outline(
        json!({ "paths": ["empty_dir"] }),
        &ws.dir,
        cfg,
    ));
    assert!(
        !empty_out.is_error,
        "empty dir should not fail: {}",
        empty_out.text
    );
    assert!(
        empty_out.text.contains("no supported source files found"),
        "expected empty dir note:\n{}",
        empty_out.text
    );
}

#[test]
fn directory_outline_respects_antigravityignore() {
    let ws = TempWorkspace::new("dir_agyignore");
    ws.write(".antigravityignore", "generated/\n*.pb.rs\n!src/build/\n");
    ws.write("src/build/tools.rs", "pub fn build_script() {}\n");
    ws.write("src/keep.rs", "pub fn kept_symbol() {}\n");
    ws.write("src/generated/skip.rs", "pub fn hidden_generated() {}\n");
    ws.write("src/model.pb.rs", "pub fn hidden_proto() {}\n");

    let out = block_on(run_quick_outline(
        json!({ "paths": ["src"] }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("build_script"), "{}", out.text);
    assert!(
        out.text.contains("kept_symbol"),
        "missing kept_symbol:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("hidden_generated"),
        ".antigravityignore dir leaked:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("hidden_proto"),
        ".antigravityignore glob leaked:\n{}",
        out.text
    );
}

#[test]
fn directory_scan_enforces_file_cap_with_incomplete_banner() {
    let ws = TempWorkspace::new("dir_cap");
    for idx in 0..8 {
        ws.write(
            &format!("pkg/f{idx:02}.rs"),
            &format!("pub fn func_{idx:02}() {{}}\n"),
        );
    }

    let cfg = ToolRuntimeConfig::default();
    let out = block_on(run_quick_outline_with_dir_cap(
        QuickOutlineRequest {
            paths: vec!["pkg".to_string()],
            filter: None,
            symbols: None,
            kinds: None,
            exported_only: None,
            mode: None,
            precedence_note: None,
            encoding: RequestedEncoding::Auto,
            max_chars: None,
        },
        &ws.dir,
        cfg,
        3,
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains("[incomplete dir scan: capped at 3 supported files (5 more omitted)"),
        "missing honest incomplete dir banner:\n{}",
        out.text
    );
    // Deterministic DFS POSIX order picks f00, f01, f02.
    assert!(out.text.contains("func_00"), "{}", out.text);
    assert!(out.text.contains("func_01"), "{}", out.text);
    assert!(out.text.contains("func_02"), "{}", out.text);
    assert!(
        !out.text.contains("func_03"),
        "capped file should be omitted:\n{}",
        out.text
    );
}

#[test]
fn view_auto_names_and_standard_modes_with_zero_export_fallback() {
    let ws = TempWorkspace::new("views_and_fallback");
    ws.write(
        "mixed/pub_api.rs",
        "pub struct Engine;\npub fn start() {}\nfn helper() {}\n",
    );
    ws.write(
        "mixed/internal.rs",
        "struct InternalState;\nfn compute() {}\n",
    );
    ws.write("internal_only/a.rs", "struct HiddenA;\nfn step_a() {}\n");
    ws.write(
        "internal_only/b.rs",
        "enum HiddenB { One, Two }\nfn step_b() {}\n",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Explicit file with view=auto keeps Standard line-ranged outline (backwards-compatible).
    let file_auto = block_on(run_quick_outline(
        json!({ "paths": ["mixed/pub_api.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!file_auto.is_error);
    assert!(
        file_auto.text.contains("L1 [struct] Engine"),
        "{}",
        file_auto.text
    );
    assert!(
        file_auto.text.contains("L3 [fn] helper"),
        "{}",
        file_auto.text
    );

    // 2. Explicit file with view=names renders grouped names.
    let file_names = block_on(run_quick_outline(
        json!({ "paths": ["mixed/pub_api.rs"], "view": "names" }),
        &ws.dir,
        cfg,
    ));
    assert!(!file_names.is_error);
    assert!(
        file_names.text.contains("## mixed/pub_api.rs"),
        "{}",
        file_names.text
    );
    assert!(
        file_names.text.contains("struct: Engine"),
        "{}",
        file_names.text
    );
    assert!(
        file_names.text.contains("fn: start, helper"),
        "{}",
        file_names.text
    );

    // 3. Mixed dir with view=auto focuses on exported and folds internal-only files into footer.
    let dir_auto = block_on(run_quick_outline(
        json!({ "paths": ["mixed"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!dir_auto.is_error);
    assert!(dir_auto.text.contains("Engine"), "{}", dir_auto.text);
    assert!(
        !dir_auto.text.contains("InternalState"),
        "{}",
        dir_auto.text
    );
    assert!(
        dir_auto
            .text
            .contains("1 files with no exported symbols omitted"),
        "expected internal-only footer:\n{}",
        dir_auto.text
    );

    // 4. Directory with exported_only=false shows private symbols too.
    let dir_all = block_on(run_quick_outline(
        json!({ "paths": ["mixed"], "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!dir_all.is_error);
    assert!(dir_all.text.contains("InternalState"), "{}", dir_all.text);
    assert!(dir_all.text.contains("helper"), "{}", dir_all.text);

    // 5. Directory fallback relaxes exported_only while keeping any symbol filter.
    let dir_fallback = block_on(run_quick_outline(
        json!({ "paths": ["internal_only"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!dir_fallback.is_error);
    assert!(
        dir_fallback.text.contains(
            "no exported symbols matched in directory, so non-exported matches are included"
        ),
        "expected auto-fallback note:\n{}",
        dir_fallback.text
    );
    assert!(
        dir_fallback.text.contains("HiddenA"),
        "{}",
        dir_fallback.text
    );
    assert!(
        dir_fallback.text.contains("HiddenB"),
        "{}",
        dir_fallback.text
    );

    let filtered = block_on(run_quick_outline(
        json!({ "paths": ["mixed"], "symbols": ["helper"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!filtered.is_error, "{}", filtered.text);
    assert!(
        filtered.text.contains("non-exported matches are included"),
        "{}",
        filtered.text
    );
    assert!(filtered.text.contains("fn: helper"), "{}", filtered.text);
    for other in ["compute", "Engine", "start"] {
        assert!(!filtered.text.contains(other), "{}", filtered.text);
    }

    // 6. Explicit exported_only=true on internal-only directory does NOT fall back.
    let dir_strict_exp = block_on(run_quick_outline(
        json!({ "paths": ["internal_only"], "exported_only": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!dir_strict_exp.is_error);
    assert!(
        !dir_strict_exp.text.contains("HiddenA"),
        "{}",
        dir_strict_exp.text
    );
    assert!(
        dir_strict_exp
            .text
            .contains("0 exported symbols across 2 files"),
        "{}",
        dir_strict_exp.text
    );

    // 7. Directory with view=standard forces line-ranged outline.
    let dir_std = block_on(run_quick_outline(
        json!({ "paths": ["mixed"], "view": "standard" }),
        &ws.dir,
        cfg,
    ));
    assert!(!dir_std.is_error);
    assert!(
        dir_std.text.contains("L1 [struct] Engine"),
        "{}",
        dir_std.text
    );
    assert!(
        dir_std.text.contains("L1 [struct] InternalState"),
        "{}",
        dir_std.text
    );

    // 8. Precedence note when signatures + view=names are both passed.
    let prec = block_on(run_quick_outline(
        json!({ "paths": ["mixed/pub_api.rs"], "signatures": true, "view": "names" }),
        &ws.dir,
        cfg,
    ));
    assert!(!prec.is_error);
    assert!(
        prec.text
            .contains("[note: signatures takes precedence over view]"),
        "{}",
        prec.text
    );
}

#[test]
fn names_view_respects_tight_char_and_byte_budget() {
    let ws = TempWorkspace::new("names_budget");
    for idx in 0..30 {
        ws.write(
            &format!("mod_中文_{idx:02}.rs"),
            &format!(
                "pub struct Record_{idx:02};\npub enum State_{idx:02} {{ A, B }}\npub fn process_item_{idx:02}() {{}}\npub fn validate_item_{idx:02}() {{}}\n"
            ),
        );
    }

    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 1_400,
        ..ToolRuntimeConfig::default()
    };
    let out = block_on(run_quick_outline(
        json!({ "paths": ["."], "view": "names", "max_chars": 1_100 }),
        &ws.dir,
        cfg,
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.chars().count() <= 1_100,
        "char ceiling violated: {}",
        out.text.chars().count()
    );
    assert!(
        out.text.len() <= 1_400,
        "byte ceiling violated: {}",
        out.text.len()
    );
    assert!(
        out.text.contains("[truncated:") && out.text.contains("files omitted to fit budget"),
        "expected clean file-boundary truncation footer:\n{}",
        out.text
    );
}

#[test]
fn kinds_filter_normalizes_aliases_and_composes_with_filter_and_modes() {
    let ws = TempWorkspace::new("kinds_filter");
    ws.write(
        "rust_mod.rs",
        "pub struct Config { pub port: u16 }\npub enum Mode { A, B }\npub fn init_app() {}\nimpl Config {\n    pub fn load() -> Self { Self { port: 80 } }\n}\n",
    );
    ws.write(
        "ts_mod.ts",
        "export interface ApiOpts { host: string }\nexport class Client {\n  connect() { return true; }\n  close() { return false; }\n}\nexport function createClient() { return new Client(); }\n",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Cross-language synonym: "function" matches BOTH Rust [fn] and TS [function], excluding struct/enum/class/interface.
    let funcs = block_on(run_quick_outline(
        json!({ "paths": ["rust_mod.rs", "ts_mod.ts"], "kinds": "function" }),
        &ws.dir,
        cfg,
    ));
    assert!(!funcs.is_error, "{}", funcs.text);
    assert!(funcs.text.contains("init_app"), "{}", funcs.text);
    assert!(funcs.text.contains("createClient"), "{}", funcs.text);
    assert!(!funcs.text.contains("[struct] Config"), "{}", funcs.text);
    assert!(!funcs.text.contains("[enum] Mode"), "{}", funcs.text);
    assert!(!funcs.text.contains("connect"), "{}", funcs.text);
    let callable = block_on(run_quick_outline(
        json!({ "paths": ["rust_mod.rs", "ts_mod.ts"], "kinds": "callable" }),
        &ws.dir,
        cfg,
    ));
    assert!(callable.text.contains("init_app"), "{}", callable.text);
    assert!(callable.text.contains("connect"), "{}", callable.text);
    assert!(!callable.text.contains("[enum] Mode"), "{}", callable.text);
    assert!(
        !funcs.text.contains("[interface] ApiOpts"),
        "{}",
        funcs.text
    );

    // 2. Synonym "iface" + "struct" matches TS interface and Rust struct.
    let data_types = block_on(run_quick_outline(
        json!({ "paths": ["rust_mod.rs", "ts_mod.ts"], "kinds": ["iface", "STRUCT"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!data_types.is_error, "{}", data_types.text);
    assert!(data_types.text.contains("Config"), "{}", data_types.text);
    assert!(data_types.text.contains("ApiOpts"), "{}", data_types.text);
    assert!(!data_types.text.contains("init_app"), "{}", data_types.text);

    // 3. Nested member kind ("method") preserves enclosing class in standard mode.
    let methods_std = block_on(run_quick_outline(
        json!({ "paths": ["ts_mod.ts"], "kinds": "method", "filter": "connect" }),
        &ws.dir,
        cfg,
    ));
    assert!(!methods_std.is_error, "{}", methods_std.text);
    assert!(
        methods_std.text.contains("[class] Client"),
        "ancestor should remain:\n{}",
        methods_std.text
    );
    assert!(
        methods_std.text.contains("[method] connect"),
        "{}",
        methods_std.text
    );
    assert!(!methods_std.text.contains("close"), "{}", methods_std.text);

    // 4. Nested member kind in view=names renders Parent.member cleanly.
    let methods_names = block_on(run_quick_outline(
        json!({ "paths": ["."], "kinds": "method", "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!methods_names.is_error, "{}", methods_names.text);
    assert!(
        methods_names.text.contains("Client.connect"),
        "{}",
        methods_names.text
    );
    assert!(
        methods_names.text.contains("Client.close"),
        "{}",
        methods_names.text
    );
}

#[test]
fn review_regressions_cap_dedup_empty_dir_impl_exports_and_external_dirs() {
    let ws = TempWorkspace::new("review_regressions");
    for idx in 0..5 {
        ws.write(
            &format!("big/f{idx:02}.rs"),
            &format!("pub fn f_{idx:02}() {{}}\n"),
        );
    }
    std::fs::create_dir_all(ws.dir.join("empty_sibling")).expect("mkdir empty_sibling");

    let cfg = ToolRuntimeConfig::default();

    // Capped file passed explicitly afterwards is NOT swallowed by seen_canon,
    // AND real empty sibling directory after a capped directory still reports EmptyDir.
    let cap_plus_explicit = block_on(run_quick_outline_with_dir_cap(
        QuickOutlineRequest {
            paths: vec![
                "big".to_string(),
                "big/f04.rs".to_string(),
                "empty_sibling".to_string(),
            ],
            filter: None,
            symbols: None,
            kinds: None,
            exported_only: None,
            mode: None,
            precedence_note: None,
            encoding: RequestedEncoding::Auto,
            max_chars: None,
        },
        &ws.dir,
        cfg,
        2,
    ));
    assert!(!cap_plus_explicit.is_error, "{}", cap_plus_explicit.text);
    assert!(
        cap_plus_explicit.text.contains("f_04"),
        "explicit file past dir cap must not be swallowed:\n{}",
        cap_plus_explicit.text
    );
    assert!(
        cap_plus_explicit
            .text
            .contains("no supported source files found"),
        "real empty sibling dir must still emit EmptyDir notice:\n{}",
        cap_plus_explicit.text
    );

    // Duplicate / overlapping directories must NOT emit bogus EmptyDir notice.
    ws.write("overlap/sub/a.rs", "pub fn alpha() {}\n");
    let dup_dir = block_on(run_quick_outline(
        json!({ "paths": ["overlap", "overlap/sub", "overlap"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!dup_dir.is_error, "{}", dup_dir.text);
    assert!(dup_dir.text.contains("alpha"), "{}", dup_dir.text);
    assert!(
        !dup_dir.text.contains("no supported source files found"),
        "overlapping dir must not emit bogus EmptyDir:\n{}",
        dup_dir.text
    );

    // Zero-match kinds/filter must NOT emit misleading auto-fallback note.
    let zero_match = block_on(run_quick_outline(
        json!({ "paths": ["big"], "kinds": "struct", "filter": "NoSuchSymbol" }),
        &ws.dir,
        cfg,
    ));
    assert!(!zero_match.is_error, "{}", zero_match.text);
    assert!(
        !zero_match
            .text
            .contains("no exported symbols matched in directory"),
        "must not emit fallback banner when fallback also yields 0 matches:\n{}",
        zero_match.text
    );

    // Rust inherent impl pub methods surface in default directory names view.
    ws.write(
        "impl_only/service.rs",
        "struct Svc;\nimpl Svc {\n    pub fn serve() {}\n    fn secret() {}\n}\n",
    );
    let impl_dir = block_on(run_quick_outline(
        json!({ "paths": ["impl_only"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!impl_dir.is_error, "{}", impl_dir.text);
    assert!(
        impl_dir.text.contains("Svc.serve"),
        "inherent impl pub method must surface in dir names view:\n{}",
        impl_dir.text
    );
    assert!(
        !impl_dir.text.contains("secret"),
        "private inherent impl method must stay hidden in default exported dir view:\n{}",
        impl_dir.text
    );

    // External directory outside base_cwd preserves distinct subdirectory paths.
    let external_ws = TempWorkspace::new("external_dir_outline");
    external_ws.write("a/mod.rs", "pub fn mod_a() {}\n");
    external_ws.write("b/mod.rs", "pub fn mod_b() {}\n");
    let ext_out = block_on(run_quick_outline(
        json!({ "paths": [external_ws.dir.to_string_lossy().to_string()] }),
        &ws.dir,
        cfg,
    ));
    assert!(!ext_out.is_error, "{}", ext_out.text);
    assert!(
        ext_out.text.contains("a/mod.rs") && ext_out.text.contains("b/mod.rs"),
        "external dir must preserve subdir paths:\n{}",
        ext_out.text
    );

    // Single oversized file in names view under tight budget emits truncation marker.
    let mut wide_src = String::new();
    for i in 0..40 {
        wide_src.push_str(&format!(
            "pub fn very_long_exported_symbol_name_number_{i:02}() {{}}\n"
        ));
    }
    ws.write("wide.rs", &wide_src);
    let tight_single = block_on(run_quick_outline(
        json!({ "paths": ["wide.rs"], "view": "names", "max_chars": 120 }),
        &ws.dir,
        ToolRuntimeConfig {
            inline_max_bytes: 160,
            ..ToolRuntimeConfig::default()
        },
    ));
    assert!(!tight_single.is_error, "{}", tight_single.text);
    assert!(tight_single.text.chars().count() <= 120);
    assert!(tight_single.text.len() <= 160);
    assert!(
        tight_single.text.contains("truncated"),
        "single oversized section must emit explicit truncation marker:\n{}",
        tight_single.text
    );
}

#[test]
fn directory_scan_candidate_cap_is_deterministic_in_dfs_order() {
    let ws = TempWorkspace::new("dir_scan_deterministic");
    for sub in ["z", "m", "b", "a"] {
        for idx in 0..10 {
            ws.write(
                &format!("tree/{sub}/f{idx:02}.rs"),
                &format!("pub fn f_{sub}_{idx:02}() {{}}\n"),
            );
        }
    }

    let expected: Vec<String> = (0..10)
        .map(|i| format!("tree/a/f{i:02}.rs"))
        .chain((0..2).map(|i| format!("tree/b/f{i:02}.rs")))
        .collect();
    let analyzer = TreeSitterAstAnalyzer;

    for run in 0..20 {
        let expanded =
            expand_outline_paths_with_caps(&["tree".to_string()], &ws.dir, &analyzer, 12, 20);
        assert!(
            expanded
                .incomplete_reasons
                .iter()
                .any(|r| r.contains("capped at 12 supported files (8+ more omitted)")),
            "run {run}: expected candidate-cap banner, got {:?}",
            expanded.incomplete_reasons
        );
        let picked: Vec<String> = expanded
            .targets
            .into_iter()
            .filter_map(|t| match t {
                OutlineTarget::File { rel_display, .. } => Some(rel_display),
                _ => None,
            })
            .collect();
        assert_eq!(
            picked, expected,
            "run {run}: directory candidate cap must stay deterministic in DFS order"
        );
    }
}

#[test]
fn common_base_dir_survives_mixed_static_targets_in_standard_and_names_views() {
    let ws = TempWorkspace::new("common_base_mixed_static");
    ws.write(
        "packages/workspace-core/src/handlers/alpha.rs",
        "pub fn alpha_handler() {}\n",
    );
    ws.write(
        "packages/workspace-core/src/handlers/beta.rs",
        "pub fn beta_handler() {}\n",
    );
    ws.write(
        "packages/workspace-core/src/services/gamma.rs",
        "pub fn gamma_service() {}\n",
    );
    ws.write("packages/workspace-core/src/notes.xyz", "plain text\n");
    std::fs::create_dir_all(ws.dir.join("empty_sibling")).expect("mkdir empty_sibling");

    let cfg = ToolRuntimeConfig::default();

    // 1. Standard mode: missing file + unsupported file mixed with 3 deep parsed files.
    let std_mixed = block_on(run_quick_outline(
        json!({
            "paths": [
                "packages/workspace-core/src/missing.rs",
                "packages/workspace-core/src/handlers/alpha.rs",
                "packages/workspace-core/src/notes.xyz",
                "packages/workspace-core/src/handlers/beta.rs",
                "packages/workspace-core/src/services/gamma.rs"
            ]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!std_mixed.is_error, "unexpected error: {}", std_mixed.text);
    assert!(
        std_mixed
            .text
            .starts_with("[Base: \"packages/workspace-core/src\"]\n"),
        "expected [Base] prefix despite static entries:\n{}",
        std_mixed.text
    );
    assert!(
        std_mixed.text.contains("## Outline: handlers/alpha.rs (")
            && std_mixed.text.contains("## Outline: handlers/beta.rs (")
            && std_mixed.text.contains("## Outline: services/gamma.rs ("),
        "expected parsed entries to use folded paths:\n{}",
        std_mixed.text
    );
    assert!(
        !std_mixed
            .text
            .contains("## Outline: packages/workspace-core/src/handlers/alpha.rs"),
        "parsed path should be folded:\n{}",
        std_mixed.text
    );
    assert!(
        std_mixed.text.contains(
            "## Outline: packages/workspace-core/src/missing.rs\nERROR: Path does not exist:"
        ) && !std_mixed.text.contains("os error")
            && std_mixed.text.contains("unsupported file type '.xyz'"),
        "static entries must remain intact:\n{}",
        std_mixed.text
    );

    // 2. Names mode: empty directory mixed with deep directory still folds parsed files.
    let names_mixed = block_on(run_quick_outline(
        json!({ "paths": ["empty_sibling", "packages/workspace-core/src"] }),
        &ws.dir,
        cfg,
    ));
    assert!(
        !names_mixed.is_error,
        "unexpected error: {}",
        names_mixed.text
    );
    assert!(
        names_mixed
            .text
            .starts_with("[Base: \"packages/workspace-core/src\"]\n"),
        "expected [Base] prefix in names view despite empty dir:\n{}",
        names_mixed.text
    );
    assert!(
        names_mixed
            .text
            .contains("## Dir Outline: empty_sibling\n(no supported source files found)"),
        "empty dir notice must remain intact:\n{}",
        names_mixed.text
    );
    assert!(
        names_mixed.text.contains("## handlers/alpha.rs (")
            && names_mixed.text.contains("## handlers/beta.rs (")
            && names_mixed.text.contains("## services/gamma.rs ("),
        "expected folded paths in names view:\n{}",
        names_mixed.text
    );

    // 3. Only 1 parsed file + 1 static entry must NOT emit [Base].
    let single_parsed = block_on(run_quick_outline(
        json!({
            "paths": [
                "packages/workspace-core/src/handlers/alpha.rs",
                "packages/workspace-core/src/missing.rs"
            ]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!single_parsed.is_error, "{}", single_parsed.text);
    assert!(
        !single_parsed.text.contains("[Base:"),
        "single parsed file must not emit [Base]:\n{}",
        single_parsed.text
    );
    assert!(
        single_parsed
            .text
            .contains("## Outline: packages/workspace-core/src/handlers/alpha.rs ("),
        "{}",
        single_parsed.text
    );
}

#[test]
fn kinds_filter_keeps_method_independent_and_lists_available_kinds_on_zero_match() {
    let ws = TempWorkspace::new("kinds_method_hint");
    ws.write(
        "methods_only/svc.go",
        "package svc\n\ntype Server struct{}\n\nfunc (s *Server) Serve() {}\n",
    );
    ws.write(
        "methods_only/worker.py",
        "class Worker:\n    def run(self):\n        return 1\n",
    );
    ws.write(
        "methods_only/client.ts",
        "export class Client {\n  connect() { return true; }\n}\n",
    );
    ws.write(
        "internal_go/svc.go",
        "package internal\n\ntype svc struct{}\n\nfunc (s *svc) helper() {}\n",
    );
    ws.write(
        "mixed/both.go",
        "package mixed\n\ntype Runner struct{}\n\nfunc TopLevel() {}\n\nfunc (r *Runner) Execute() {}\n",
    );
    ws.write(
        "mixed/both.py",
        "def top_func():\n    return 1\n\nclass Handler:\n    def handle(self):\n        return 2\n",
    );
    ws.write(
        "mixed/both.ts",
        "export function createSvc() {}\nexport class Svc {\n  start() {}\n}\n",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Go/Python/TS files with only class/struct/method: `kinds: "fn"` must NOT match `method`,
    //    and empty-match notes must list `available kinds:` containing `method`.
    for (file, banned_member) in [
        ("methods_only/svc.go", "Serve"),
        ("methods_only/worker.py", "run"),
        ("methods_only/client.ts", "connect"),
    ] {
        let out = block_on(run_quick_outline(
            json!({ "paths": [file], "kinds": "fn" }),
            &ws.dir,
            cfg,
        ));
        assert!(!out.is_error, "{file}: {}", out.text);
        assert!(
            !out.text.contains(banned_member),
            "{file}: kinds=\"fn\" must keep method independent:\n{}",
            out.text
        );
        assert!(
            out.text.contains("available kinds:") && out.text.contains("method"),
            "{file}: expected available kinds hint with method:\n{}",
            out.text
        );
    }

    let names_file_zero = block_on(run_quick_outline(
        json!({ "paths": ["methods_only/client.ts"], "view": "names", "kinds": "fn" }),
        &ws.dir,
        cfg,
    ));
    assert!(!names_file_zero.is_error, "{}", names_file_zero.text);
    assert!(
        names_file_zero
            .text
            .contains("available kinds: class, method"),
        "expected sorted available kinds in names mode:\n{}",
        names_file_zero.text
    );

    // 2. Directory query with `kinds: "fn"` yielding 0 matches across all files lists available kinds
    //    in both default `names` mode and `view: "standard"`.
    for view in ["auto", "standard"] {
        let dir_zero = block_on(run_quick_outline(
            json!({ "paths": ["methods_only"], "view": view, "kinds": "fn" }),
            &ws.dir,
            cfg,
        ));
        assert!(!dir_zero.is_error, "view={view}: {}", dir_zero.text);
        assert!(
            !dir_zero.text.contains("Serve")
                && !dir_zero.text.contains("connect")
                && !dir_zero.text.contains("Worker"),
            "view={view}: kinds=\"fn\" must not match class/method:\n{}",
            dir_zero.text
        );
        assert!(
            dir_zero
                .text
                .contains("0 matching symbols across 3 files in directory")
                && dir_zero
                    .text
                    .contains("available kinds: class, method, struct"),
            "view={view}: expected directory available kinds hint:\n{}",
            dir_zero.text
        );
    }

    // Internal-only directory with default exported_only auto-fallback still surfaces `method`,
    // while explicit `exported_only: true` does not falsely advertise unexported kinds.
    let internal_dir_zero = block_on(run_quick_outline(
        json!({ "paths": ["internal_go"], "kinds": "fn" }),
        &ws.dir,
        cfg,
    ));
    assert!(!internal_dir_zero.is_error, "{}", internal_dir_zero.text);
    assert!(
        internal_dir_zero
            .text
            .contains("available kinds: method, struct"),
        "internal dir auto-fallback should report queryable kinds:\n{}",
        internal_dir_zero.text
    );

    let strict_exp_zero = block_on(run_quick_outline(
        json!({ "paths": ["internal_go/svc.go"], "kinds": "fn", "exported_only": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!strict_exp_zero.is_error, "{}", strict_exp_zero.text);
    assert!(
        !strict_exp_zero.text.contains("available kinds:"),
        "explicit exported_only=true with 0 exported symbols must not list unexported kinds:\n{}",
        strict_exp_zero.text
    );
    assert!(!strict_exp_zero.text.contains("omitted; add 'method'"));

    for (view, signatures) in [("names", false), ("standard", false), ("auto", true)] {
        let functions = block_on(run_quick_outline(
            json!({"paths":["mixed"], "view":view, "signatures":signatures, "kinds":"func"}),
            &ws.dir,
            cfg,
        ));
        assert!(functions.text.contains("TopLevel"), "{}", functions.text);
        assert!(!functions.text.contains("Execute"), "{}", functions.text);
        assert!(
            functions
                .text
                .contains("3 methods omitted; add 'method' to 'kinds'"),
            "{}",
            functions.text
        );
    }

    let filtered = block_on(run_quick_outline(
        json!({"paths":["mixed"], "filter":"/Execute|handle/", "kinds":"fn"}),
        &ws.dir,
        cfg,
    ));
    assert!(
        filtered.text.contains("2 methods omitted"),
        "{}",
        filtered.text
    );

    // 3. `kinds: "fn,method"` returns both top-level functions and methods across Go/Python/TS.
    let both_out = block_on(run_quick_outline(
        json!({ "paths": ["mixed"], "kinds": "fn,method" }),
        &ws.dir,
        cfg,
    ));
    assert!(!both_out.is_error, "{}", both_out.text);
    assert!(!both_out.text.contains("omitted; add 'method'"));
    for expected in [
        "TopLevel",
        "Execute",
        "top_func",
        "Handler.handle",
        "createSvc",
        "Svc.start",
    ] {
        assert!(
            both_out.text.contains(expected),
            "expected {expected} for kinds=\"fn,method\":\n{}",
            both_out.text
        );
    }
}

#[test]
fn directory_implicit_exported_only_always_emits_footer_hint_when_private_omitted() {
    let ws = TempWorkspace::new("dir_implicit_exported_hint");
    ws.write("src/a.rs", "pub fn public_a() {}\nfn secret_a() {}\n");
    ws.write("src/b.rs", "pub struct PublicB;\n");
    let cfg = ToolRuntimeConfig::default();

    // Even when every file in the directory has exported symbols (0 whole files omitted),
    // omitted private symbols must still emit a clear footer hint about `exported_only: false`.
    let out = block_on(run_quick_outline(json!({ "paths": ["src"] }), &ws.dir, cfg));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("public_a") && out.text.contains("PublicB"));
    assert!(!out.text.contains("secret_a"), "{}", out.text);
    assert!(
        out.text.contains("exported_only: false") && out.text.contains("private"),
        "expected footer hint about exported_only: false and private symbols:\n{}",
        out.text
    );

    // A directory activates the same implicit filter for explicit files in the batch.
    ws.write("api.rs", "pub fn public_api() {}\nfn secret_api() {}\n");
    ws.write("auxiliary.rs", "fn private_helper() {}\n");
    let mixed = block_on(run_quick_outline(
        json!({ "paths": ["api.rs", "auxiliary.rs", "src"] }),
        &ws.dir,
        cfg,
    ));
    assert!(mixed.text.contains("public_api") && !mixed.text.contains("secret_api"));
    assert!(
        mixed.text.contains("3 private symbols omitted"),
        "{}",
        mixed.text
    );

    // Passing exported_only: false shows private symbols and removes the omission hint.
    let all_out = block_on(run_quick_outline(
        json!({ "paths": ["src"], "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!all_out.is_error, "{}", all_out.text);
    assert!(all_out.text.contains("secret_a"), "{}", all_out.text);
    assert!(
        !all_out.text.contains("exported_only: false"),
        "unexpected omission hint when exported_only: false:\n{}",
        all_out.text
    );

    // Filtered directory query where another file's private symbol matches the filter.
    ws.write("filtered/pub_match.rs", "pub fn run_task() {}\n");
    ws.write("filtered/priv_match.rs", "fn run_internal() {}\n");
    let filt_out = block_on(run_quick_outline(
        json!({ "paths": ["filtered"], "filter": "run" }),
        &ws.dir,
        cfg,
    ));
    assert!(!filt_out.is_error, "{}", filt_out.text);
    assert!(filt_out.text.contains("run_task"), "{}", filt_out.text);
    assert!(!filt_out.text.contains("run_internal"), "{}", filt_out.text);
    assert!(
        filt_out.text.contains("exported_only: false") && filt_out.text.contains("private"),
        "expected footer hint on filtered implicit exported_only omission:\n{}",
        filt_out.text
    );
}

#[test]
fn names_view_passes_through_scope_containers_and_excludes_impl_from_private_count() {
    let ws = TempWorkspace::new("scope_containers_names");
    ws.write(
        "poly/Service.cs",
        "namespace MyApp {\n  public class Service {\n    public void Run() {}\n    private void Secret() {}\n  }\n}\n",
    );
    ws.write(
        "poly/engine.cpp",
        "namespace core {\nclass Engine {\npublic:\n  void start();\n};\n}\n",
    );
    ws.write(
        "poly/User.php",
        "<?php\nnamespace App\\Domain {\n  class User {\n    public function save() {}\n  }\n}\n",
    );
    ws.write(
        "poly/worker.rb",
        "module Billing\n  class Worker\n    def run\n      1\n    end\n  end\nend\n",
    );
    ws.write(
        "poly/lib.rs",
        "pub mod api {\n    pub struct Router;\n    pub fn dispatch() {}\n    fn internal_step() {}\n}\npub mod leaf_mod;\n",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Default directory names view passes through namespace/module/pub mod to surface inner APIs.
    let poly = block_on(run_quick_outline(
        json!({ "paths": ["poly"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!poly.is_error, "{}", poly.text);
    assert!(
        poly.text.contains("MyApp.Service"),
        "C# namespace should pass through to Service:\n{}",
        poly.text
    );
    assert!(
        poly.text.contains("core.Engine"),
        "C++ namespace should pass through to Engine:\n{}",
        poly.text
    );
    assert!(
        poly.text.contains("User"),
        "PHP namespace should pass through to User:\n{}",
        poly.text
    );
    assert!(
        poly.text.contains("Billing.Worker"),
        "Ruby module should pass through to Worker:\n{}",
        poly.text
    );
    assert!(
        poly.text.contains("api.Router") && poly.text.contains("api.dispatch"),
        "Rust pub mod should pass through to Router and dispatch:\n{}",
        poly.text
    );
    assert!(
        !poly.text.contains("internal_step"),
        "private fn inside pub mod stays hidden under default exported_only:\n{}",
        poly.text
    );
    assert!(
        poly.text.contains("leaf_mod"),
        "leaf pub mod without children remains visible:\n{}",
        poly.text
    );

    // 2. Rust exported_only: false still surfaces impl methods (Svc.serve & Svc.secret),
    // and a public-only inherent impl does not emit a spurious omitted-private footer.
    ws.write(
        "rust_impl/service.rs",
        "pub struct Svc;\nimpl Svc {\n    pub fn serve() {}\n    fn secret() {}\n}\n",
    );
    let impl_all = block_on(run_quick_outline(
        json!({ "paths": ["rust_impl"], "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!impl_all.is_error, "{}", impl_all.text);
    assert!(
        impl_all.text.contains("Svc.serve") && impl_all.text.contains("Svc.secret"),
        "Rust impl methods must remain visible when exported_only: false:\n{}",
        impl_all.text
    );

    ws.write(
        "rust_pub_impl/service.rs",
        "pub struct Svc;\nimpl Svc {\n    pub fn serve() {}\n}\n",
    );
    let pub_impl_dir = block_on(run_quick_outline(
        json!({ "paths": ["rust_pub_impl"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!pub_impl_dir.is_error, "{}", pub_impl_dir.text);
    assert!(
        pub_impl_dir.text.contains("Svc.serve"),
        "{}",
        pub_impl_dir.text
    );
    assert!(
        !pub_impl_dir.text.contains("private"),
        "inherent impl container must not be counted as an omitted private symbol:\n{}",
        pub_impl_dir.text
    );
}

#[test]
fn explicit_hidden_directory_outline_scans_files_while_skipping_nested_hidden_dirs() {
    let ws = TempWorkspace::new("explicit_hidden_dir");
    ws.write(".gitignore", ".hidden_ignored/\n");
    ws.write("src/lib.rs", "pub fn visible_root() {}\n");
    ws.write(
        ".github/workflows/ci.yml",
        "name: CI\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n",
    );
    ws.write(
        ".github/scripts/check.py",
        "def check_ci():\n    return True\n",
    );
    ws.write(
        ".github/.nested_hidden/secret.rs",
        "pub fn nested_hidden_skip() {}\n",
    );
    ws.write(
        ".github/.git/internal.rs",
        "pub fn git_internal_skip() {}\n",
    );
    ws.write(
        ".hidden_ignored/tool.rs",
        "pub fn ignored_hidden_tool() {}\n",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Explicit `.github` scans files inside it, while still skipping nested hidden subdirs.
    let gh = block_on(run_quick_outline(
        json!({ "paths": [".github"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!gh.is_error, "{}", gh.text);
    assert!(
        !gh.text.contains("no supported source files found"),
        "explicit hidden dir must not report empty:\n{}",
        gh.text
    );
    assert!(
        gh.text.contains("ci.yml") && gh.text.contains("check_ci"),
        "expected files under .github:\n{}",
        gh.text
    );
    assert!(
        !gh.text.contains("nested_hidden_skip"),
        "nested hidden subdir must stay excluded:\n{}",
        gh.text
    );
    assert!(
        !gh.text.contains("git_internal_skip"),
        "nested .git subdir must stay excluded:\n{}",
        gh.text
    );

    // 2. Deeper path under hidden ancestor (`.github/workflows`) also succeeds.
    let wf = block_on(run_quick_outline(
        json!({ "paths": [".github/workflows"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!wf.is_error, "{}", wf.text);
    assert!(
        wf.text.contains("ci.yml"),
        "expected ci.yml under .github/workflows:\n{}",
        wf.text
    );

    // 3. Explicitly penetrating nested hidden subdir or gitignored hidden dir works.
    let nested = block_on(run_quick_outline(
        json!({ "paths": [".github/.nested_hidden"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!nested.is_error, "{}", nested.text);
    assert!(
        nested.text.contains("nested_hidden_skip"),
        "explicitly targeted nested hidden dir must be scanned:\n{}",
        nested.text
    );

    let ignored_hidden = block_on(run_quick_outline(
        json!({ "paths": [".hidden_ignored"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!ignored_hidden.is_error, "{}", ignored_hidden.text);
    assert!(
        ignored_hidden.text.contains("ignored_hidden_tool"),
        "explicitly targeted gitignored hidden dir must be scanned:\n{}",
        ignored_hidden.text
    );

    // 4. Scanning workspace root `.` still keeps hidden directories excluded.
    let root = block_on(run_quick_outline(json!({ "paths": ["."] }), &ws.dir, cfg));
    assert!(!root.is_error, "{}", root.text);
    assert!(root.text.contains("visible_root"), "{}", root.text);
    assert!(
        !root.text.contains("check_ci") && !root.text.contains("ignored_hidden_tool"),
        "root scan must not leak hidden dirs:\n{}",
        root.text
    );

    // 5. A normal project nested under a hidden parent inside an outer git repo must NOT
    // penetrate .gitignore or leak hidden files when scanning ordinary paths like `.` or `src`.
    std::fs::create_dir_all(ws.dir.join(".git")).expect("mkdir outer .git");
    let nested_proj = ws.dir.join(".hidden_parent").join("proj");
    std::fs::create_dir_all(nested_proj.join("src")).expect("mkdir nested_proj/src");
    std::fs::write(nested_proj.join(".gitignore"), "src/generated.ts\n")
        .expect("write proj .gitignore");
    std::fs::write(
        nested_proj.join("src").join("app.ts"),
        "export function app_main() {}\n",
    )
    .expect("write app.ts");
    std::fs::write(
        nested_proj.join("src").join("generated.ts"),
        "export function ignored_generated() {}\n",
    )
    .expect("write generated.ts");
    std::fs::write(
        nested_proj.join("src").join(".secret.ts"),
        "export function hidden_secret() {}\n",
    )
    .expect("write .secret.ts");

    let proj_src = block_on(run_quick_outline(
        json!({ "paths": ["src"] }),
        &nested_proj,
        cfg,
    ));
    assert!(!proj_src.is_error, "{}", proj_src.text);
    assert!(proj_src.text.contains("app_main"), "{}", proj_src.text);
    assert!(
        !proj_src.text.contains("ignored_generated") && !proj_src.text.contains("hidden_secret"),
        "nested project under hidden ancestor must still respect .gitignore and skip hidden files:\n{}",
        proj_src.text
    );
}

#[test]
fn names_view_private_hint_skips_folded_inner_methods_and_counts_visible_top_level_privates() {
    let ws = TempWorkspace::new("names_folded_private_hint");
    ws.write(
        "folded_only/service.ts",
        "\
export class Service {
  public run() {}
  private secret() {}
  #hidden() {}
}
",
    );
    ws.write(
        "folded_only/worker.py",
        "\
class Worker:
    def execute(self):
        pass
    def _internal(self):
        pass
",
    );
    ws.write(
        "folded_only/User.cs",
        "\
namespace App {
  public class User {
    public void Save() {}
    private void Audit() {}
  }
}
",
    );
    ws.write(
        "top_level_priv/service.ts",
        "\
export class Service {
  private secret() {}
}
function helper() {}
",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Directory whose only private symbols are inner methods folded by `view: "names"`
    // must NOT emit a misleading `exported_only: false` footer hint.
    let folded_default = block_on(run_quick_outline(
        json!({ "paths": ["folded_only"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!folded_default.is_error, "{}", folded_default.text);
    assert!(
        folded_default.text.contains("Service") && folded_default.text.contains("Worker"),
        "{}",
        folded_default.text
    );
    assert!(folded_default.text.contains("App.User"));
    assert!(
        !folded_default.text.contains("exported_only: false")
            && !folded_default.text.contains("private"),
        "folded private class methods must not trigger exported_only hint in names view:\n{}",
        folded_default.text
    );

    let folded_all = block_on(run_quick_outline(
        json!({ "paths": ["folded_only"], "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!folded_all.is_error, "{}", folded_all.text);
    assert_eq!(
        folded_default.text, folded_all.text,
        "output should be identical when only folded private methods exist"
    );

    // 2. Directory with a top-level private function counts ONLY the visible top-level private
    // symbol (1, not 2 including folded `Service.secret`) and emits the hint.
    let top_priv = block_on(run_quick_outline(
        json!({ "paths": ["top_level_priv"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!top_priv.is_error, "{}", top_priv.text);
    assert!(
        top_priv.text.contains("Service") && !top_priv.text.contains("helper"),
        "{}",
        top_priv.text
    );
    assert!(
        top_priv.text.contains("1 private symbol omitted")
            && top_priv.text.contains("exported_only: false"),
        "expected accurate top-level private count and exported_only hint:\n{}",
        top_priv.text
    );

    let top_priv_all = block_on(run_quick_outline(
        json!({ "paths": ["top_level_priv"], "exported_only": false }),
        &ws.dir,
        cfg,
    ));
    assert!(!top_priv_all.is_error, "{}", top_priv_all.text);
    assert!(
        top_priv_all.text.contains("helper") && !top_priv_all.text.contains("exported_only: false"),
        "{}",
        top_priv_all.text
    );
}

#[test]
fn standard_and_signatures_dir_exported_only_emits_footer_hint() {
    let ws = TempWorkspace::new("std_sig_dir_exported_hint");
    ws.write("mixed/pub_api.rs", "pub fn start() {}\nfn helper() {}\n");
    ws.write(
        "mixed/internal.rs",
        "struct InternalState;\nfn compute() {}\n",
    );
    ws.write("internal_only/a.rs", "struct HiddenA;\nfn step_a() {}\n");
    ws.write("internal_only/b.rs", "fn step_b() {}\n");

    let cfg = ToolRuntimeConfig::default();

    for extra in [json!({ "view": "standard" }), json!({ "signatures": true })] {
        let mut mixed_args = json!({ "paths": ["mixed"], "exported_only": true });
        if let (Some(dst), Some(src)) = (mixed_args.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let mixed_out = block_on(run_quick_outline(mixed_args, &ws.dir, cfg));
        assert!(!mixed_out.is_error, "{}", mixed_out.text);
        assert!(mixed_out.text.contains("start"), "{}", mixed_out.text);
        assert!(
            !mixed_out.text.contains("InternalState") && !mixed_out.text.contains("helper"),
            "{}",
            mixed_out.text
        );
        assert!(
            mixed_out
                .text
                .contains("1 files with no exported symbols omitted; pass exported_only: false to include private symbols"),
            "expected exported_only: false hint on mixed dir:\n{}",
            mixed_out.text
        );

        let mut priv_args = json!({ "paths": ["internal_only"], "exported_only": true });
        if let (Some(dst), Some(src)) = (priv_args.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let priv_out = block_on(run_quick_outline(priv_args, &ws.dir, cfg));
        assert!(!priv_out.is_error, "{}", priv_out.text);
        assert!(!priv_out.text.contains("HiddenA"), "{}", priv_out.text);
        assert!(
            priv_out
                .text
                .contains("0 exported symbols across 2 files in directory; pass exported_only: false to include private symbols"),
            "expected exported_only: false hint on internal-only dir:\n{}",
            priv_out.text
        );

        let mut all_args = json!({ "paths": ["mixed"], "exported_only": false });
        if let (Some(dst), Some(src)) = (all_args.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let all_out = block_on(run_quick_outline(all_args, &ws.dir, cfg));
        assert!(!all_out.is_error, "{}", all_out.text);
        assert!(
            all_out.text.contains("InternalState")
                && all_out.text.contains("helper")
                && !all_out.text.contains("exported_only: false"),
            "{}",
            all_out.text
        );
    }
}

#[test]
fn dot_and_default_ignored_workspace_roots_preserve_filters_and_hit_workspace_cache() {
    use crate::dir_scan::{MAX_DIR_OUTLINE_FILES, expand_outline_paths_with_caps_and_engine};
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};

    // 1. Cold disk scan with `.dotroot` and `build` as workspace root (paths: ["."]):
    //    must preserve hidden filtering, DEFAULT_IGNORE_DIRS, parent .gitignore, and .git/info/exclude,
    //    while explicit penetration into `.hidden` / ignored subdirectories still works.
    let ws = TempWorkspace::new("dot_build_roots");
    ws.write(".git/HEAD", "ref: refs/heads/main\n");
    ws.write(".gitignore", "git_ignored.rs\n");
    ws.write(".git/info/exclude", "info_excluded.rs\n");

    let cfg = ToolRuntimeConfig::default();
    for root_name in [".dotroot", "build"] {
        let sym_suffix = root_name.trim_start_matches('.');
        ws.write(
            &format!("{root_name}/src/visible.rs"),
            &format!("pub fn visible_{sym_suffix}() {{}}\n"),
        );
        ws.write(
            &format!("{root_name}/.hidden/secret.rs"),
            "pub fn hidden_leak() {}\n",
        );
        ws.write(
            &format!("{root_name}/.dotfile.rs"),
            "pub fn dotfile_leak() {}\n",
        );
        ws.write(
            &format!("{root_name}/target/ignored.rs"),
            "pub fn default_ignore_leak() {}\n",
        );
        ws.write(
            &format!("{root_name}/git_ignored.rs"),
            "pub fn parent_gitignore_leak() {}\n",
        );
        ws.write(
            &format!("{root_name}/info_excluded.rs"),
            "pub fn git_exclude_leak() {}\n",
        );

        let root_dir = ws.dir.join(root_name);
        let root_out = block_on(run_quick_outline(json!({ "paths": ["."] }), &root_dir, cfg));
        assert!(!root_out.is_error, "{root_name}: {}", root_out.text);
        let expected_sym = format!("visible_{sym_suffix}");
        assert!(
            root_out.text.contains(&expected_sym),
            "{root_name}: missing {expected_sym}:\n{}",
            root_out.text
        );
        for leaked in [
            "hidden_leak",
            "dotfile_leak",
            "default_ignore_leak",
            "parent_gitignore_leak",
            "git_exclude_leak",
        ] {
            assert!(
                !root_out.text.contains(leaked),
                "{root_name} root scan leaked {leaked}:\n{}",
                root_out.text
            );
        }

        let pen_hidden = block_on(run_quick_outline(
            json!({ "paths": [".hidden"] }),
            &root_dir,
            cfg,
        ));
        assert!(!pen_hidden.is_error, "{root_name}: {}", pen_hidden.text);
        assert!(
            pen_hidden.text.contains("hidden_leak"),
            "{root_name}: explicit .hidden must penetrate:\n{}",
            pen_hidden.text
        );

        let pen_ignored = block_on(run_quick_outline(
            json!({ "paths": ["target"] }),
            &root_dir,
            cfg,
        ));
        assert!(!pen_ignored.is_error, "{root_name}: {}", pen_ignored.text);
        assert!(
            pen_ignored.text.contains("default_ignore_leak"),
            "{root_name}: explicit target must penetrate:\n{}",
            pen_ignored.text
        );
    }

    // Explicit penetration from enclosing workspace into `.dotroot` and `build` subdirs still works.
    let sub_dot = block_on(run_quick_outline(
        json!({ "paths": [".dotroot"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!sub_dot.is_error, "{}", sub_dot.text);
    assert!(sub_dot.text.contains("visible_dotroot"), "{}", sub_dot.text);
    assert!(
        !sub_dot.text.contains("hidden_leak") && !sub_dot.text.contains("default_ignore_leak"),
        "{}",
        sub_dot.text
    );

    let sub_build = block_on(run_quick_outline(
        json!({ "paths": ["build"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!sub_build.is_error, "{}", sub_build.text);
    assert!(
        sub_build.text.contains("visible_build"),
        "{}",
        sub_build.text
    );
    assert!(
        !sub_build.text.contains("hidden_leak") && !sub_build.text.contains("default_ignore_leak"),
        "{}",
        sub_build.text
    );

    // 2. Warm WorkspaceEngine cache hit for `.dotroot` and `build` workspace roots (`paths: ["."]`).
    struct RootCacheGuard {
        base: PathBuf,
        repos: Vec<Arc<RepoHandle>>,
    }
    impl Drop for RootCacheGuard {
        fn drop(&mut self) {
            for repo in self.repos.drain(..) {
                repo.stop_watcher();
            }
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static ROOT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "agyrs-outline-dot-build-cache-{}-{id}",
            std::process::id()
        ));
    let _ = std::fs::remove_dir_all(&base);
    let mut guard = RootCacheGuard {
        base: base.clone(),
        repos: Vec::new(),
    };
    let engine = ROOT_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let analyzer = TreeSitterAstAnalyzer;

    for root_name in [".dotroot", "build"] {
        let root = base.join(root_name);
        std::fs::create_dir_all(root.join(".git/info")).expect("mkdir .git/info");
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join(".hidden")).expect("mkdir .hidden");
        std::fs::create_dir_all(root.join("target")).expect("mkdir target");
        std::fs::write(root.join(".gitignore"), "git_ignored.rs\n").expect("write .gitignore");
        std::fs::write(root.join(".git/info/exclude"), "info_excluded.rs\n")
            .expect("write exclude");
        std::fs::write(
            root.join("src/visible.rs"),
            "pub fn warm_visible_sym() -> usize { 1 }\n",
        )
        .expect("write visible.rs");
        std::fs::write(
            root.join(".hidden/secret.rs"),
            "pub fn warm_hidden_sym() -> usize { 2 }\n",
        )
        .expect("write secret.rs");
        std::fs::write(
            root.join("target/ignored.rs"),
            "pub fn warm_ignored_sym() -> usize { 3 }\n",
        )
        .expect("write ignored.rs");
        std::fs::write(
            root.join("git_ignored.rs"),
            "pub fn warm_git_ignored() -> usize { 4 }\n",
        )
        .expect("write git_ignored.rs");
        std::fs::write(
            root.join("info_excluded.rs"),
            "pub fn warm_info_excluded() -> usize { 5 }\n",
        )
        .expect("write info_excluded.rs");

        let canon_root = canonicalize_best_effort(&root);
        let repo = engine.get_or_create_repo(&canon_root);
        repo.sync_if_needed(true);
        guard.repos.push(Arc::clone(&repo));
        {
            let st = repo.read_state();
            assert!(!repo.is_ephemeral(), "{root_name}: must not be ephemeral");
            assert!(st.initialized, "{root_name}: repo must be initialized");
            assert!(st.watcher_active, "{root_name}: watcher must be active");
        }

        let expanded = expand_outline_paths_with_caps_and_engine(
            &[".".to_string()],
            &root,
            &analyzer,
            MAX_DIR_OUTLINE_FILES,
            4_000,
            Some(engine),
        );
        let files: Vec<(String, bool)> = expanded
            .targets
            .iter()
            .filter_map(|t| match t {
                OutlineTarget::File {
                    rel_display,
                    fingerprint,
                    ram_text,
                    ..
                } => Some((
                    rel_display.clone(),
                    fingerprint.is_some() && ram_text.is_some(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            files,
            vec![("src/visible.rs".to_string(), true)],
            "{root_name}: `paths: [\".\"]` must hit WorkspaceEngine cache and preserve filters"
        );

        let warm_out = block_on(run_quick_outline(
            json!({ "paths": ["."] }),
            &root,
            ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        ));
        assert!(!warm_out.is_error, "{root_name}: {}", warm_out.text);
        assert!(
            warm_out.text.contains("warm_visible_sym"),
            "{}",
            warm_out.text
        );
        for leaked in [
            "warm_hidden_sym",
            "warm_ignored_sym",
            "warm_git_ignored",
            "warm_info_excluded",
        ] {
            assert!(
                !warm_out.text.contains(leaked),
                "{root_name}: warm outline leaked {leaked}:\n{}",
                warm_out.text
            );
        }

        let pen_hidden = expand_outline_paths_with_caps_and_engine(
            &[".hidden".to_string()],
            &root,
            &analyzer,
            MAX_DIR_OUTLINE_FILES,
            4_000,
            Some(engine),
        );
        assert!(
            pen_hidden.targets.iter().any(|t| matches!(
                t,
                OutlineTarget::File { rel_display, fingerprint, .. }
                if rel_display == ".hidden/secret.rs" && fingerprint.is_none()
            )),
            "{root_name}: explicit `.hidden` must penetrate via disk fallback: {:?}",
            pen_hidden.targets
        );

        let pen_target = expand_outline_paths_with_caps_and_engine(
            &["target".to_string()],
            &root,
            &analyzer,
            MAX_DIR_OUTLINE_FILES,
            4_000,
            Some(engine),
        );
        assert!(
            pen_target.targets.iter().any(|t| matches!(
                t,
                OutlineTarget::File { rel_display, fingerprint, .. }
                if rel_display == "target/ignored.rs" && fingerprint.is_none()
            )),
            "{root_name}: explicit `target` must penetrate via disk fallback: {:?}",
            pen_target.targets
        );
    }
}
