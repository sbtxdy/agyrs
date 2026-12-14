use super::{TempDirGuard, run_git_sync};
use crate::run_dep_graph;
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

#[tokio::test]
async fn dep_graph_honors_subproject_cwd_and_keeps_enclosing_cargo_workspace() {
    let mono = TempDirGuard::new("dep-graph-polyglot-subproject");
    run_git_sync(mono.path(), &["init"]);
    mono.write("backend/go.mod", "module example.com/backend\n\ngo 1.22\n");
    mono.write("backend/main.go", "package main\nfunc main() {}\n");
    mono.write(
        "frontend/tsconfig.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["src/*"]
    }
  }
}
"#,
    );
    mono.write("frontend/src/util.ts", "export const hi = () => 'hi';\n");
    mono.write(
        "frontend/src/app.ts",
        "import { hi } from '@/util';\nexport const msg = hi();\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let fe_out = run_dep_graph(
        json!({
            "paths": ["src/app.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &mono.path().join("frontend"),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!fe_out.is_error, "unexpected error: {}", fe_out.text);
    assert!(
        fe_out.text.contains("Upstream (deps) (1): src/util.ts"),
        "expected frontend tsconfig @/util to resolve locally:\n{}",
        fe_out.text
    );
    assert!(
        !fe_out.text.contains("@/util"),
        "@/util must not degrade to External:\n{}",
        fe_out.text
    );

    let ws = TempDirGuard::new("dep-graph-cargo-ws-member");
    run_git_sync(ws.path(), &["init"]);
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    ws.write(
        "crates/my_core/Cargo.toml",
        "[package]\nname = \"my_core\"\nversion = \"0.1.0\"\n",
    );
    ws.write("crates/my_core/src/lib.rs", "pub fn ping() -> u32 { 1 }\n");
    ws.write(
        "crates/my_app/Cargo.toml",
        "[package]\nname = \"my_app\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "crates/my_app/src/lib.rs",
        "use my_core::ping;\npub fn run() -> u32 { ping() }\n",
    );

    let rust_out = run_dep_graph(
        json!({
            "paths": ["src/lib.rs"],
            "direction": "deps"
        }),
        &ws.path().join("crates/my_app"),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!rust_out.is_error, "unexpected error: {}", rust_out.text);
    assert!(
        rust_out
            .text
            .contains("Upstream (deps) (1): crates/my_core/src/lib.rs"),
        "expected Cargo workspace member cwd to resolve sibling workspace crate:\n{}",
        rust_out.text
    );
}

#[tokio::test]
async fn dep_graph_filters_single_non_code_file() {
    let dir = TempDirGuard::new("dep-graph-non-code-file");
    dir.write("README.md", "# Docs\n");
    dir.write("src/app.ts", "export const ok = true;\n");

    let out = run_dep_graph(
        json!({ "paths": ["README.md"], "direction": "both" }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains("No supported source files found under the provided path(s)."),
        "expected unsupported single file to be filtered:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("README.md"),
        "must not emit bogus README.md node:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_resolves_diamond_tsconfig_extends_and_isolates_sibling_aliases() {
    let dir = TempDirGuard::new("dep-graph-ts-diamond-sibling");
    dir.write(
        "tsconfig.json",
        r#"{
  "files": [],
  "references": [
    { "path": "./packages/a" },
    { "path": "./packages/b" }
  ]
}
"#,
    );
    dir.write(
        "tsconfig.base.json",
        r#"{
  "compilerOptions": {
    "paths": {
      "@shared/*": ["shared/*"]
    }
  }
}
"#,
    );
    dir.write(
        "packages/a/tsconfig.json",
        r#"{
  "extends": "../../tsconfig.base.json",
  "compilerOptions": {
    "paths": {
      "@/*": ["./src/*"]
    }
  }
}
"#,
    );
    dir.write(
        "packages/b/tsconfig.json",
        r#"{
  "extends": "../../tsconfig.base.json"
}
"#,
    );
    dir.write("shared/common.ts", "export const sharedVal = 42;\n");
    dir.write("packages/a/src/only_a.ts", "export const aSecret = 1;\n");
    dir.write(
        "packages/a/src/a.ts",
        "import { sharedVal } from '@shared/common';\nimport { aSecret } from '@/only_a';\nexport const a = sharedVal + aSecret;\n",
    );
    dir.write(
        "packages/b/src/b.ts",
        "import { sharedVal } from '@shared/common';\nimport { missing } from '@/only_a';\nexport const b = sharedVal + missing;\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out_a = run_dep_graph(
        json!({
            "paths": ["packages/a/src/a.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_a.is_error, "unexpected error: {}", out_a.text);
    assert!(
        out_a.text.contains("packages/a/src/only_a.ts") && out_a.text.contains("shared/common.ts"),
        "expected package A to resolve both @/only_a and @shared/common:\n{}",
        out_a.text
    );

    let out_b = run_dep_graph(
        json!({
            "paths": ["packages/b/src/b.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_b.is_error, "unexpected error: {}", out_b.text);
    assert!(
        out_b.text.contains("Upstream (deps) (1): shared/common.ts"),
        "expected package B to inherit @shared/* via diamond extends:\n{}",
        out_b.text
    );
    assert!(
        !out_b.text.contains("packages/a/src/only_a.ts")
            && out_b.text.contains("- External (1): @/only_a"),
        "package A's @/* alias must not leak into package B:\n{}",
        out_b.text
    );

    // Array diamond extends: root extends [left, right], both extending base with baseUrl "src".
    let arr = TempDirGuard::new("dep-graph-ts-array-diamond");
    arr.write(
        "tsconfig.base.json",
        r#"{ "compilerOptions": { "baseUrl": "src" } }"#,
    );
    arr.write(
        "tsconfig.left.json",
        r#"{ "extends": "./tsconfig.base.json" }"#,
    );
    arr.write(
        "tsconfig.right.json",
        r#"{
  "extends": "./tsconfig.base.json",
  "compilerOptions": {
    "paths": { "@r/*": ["right/*"] }
  }
}"#,
    );
    arr.write(
        "tsconfig.json",
        r#"{ "extends": ["./tsconfig.left.json", "./tsconfig.right.json"] }"#,
    );
    arr.write("src/right/item.ts", "export const item = 7;\n");
    arr.write(
        "src/entry.ts",
        "import { item } from '@r/item';\nexport const x = item;\n",
    );

    let out_arr = run_dep_graph(
        json!({ "paths": ["src/entry.ts"], "direction": "deps" }),
        arr.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!out_arr.is_error, "unexpected error: {}", out_arr.text);
    assert!(
        out_arr
            .text
            .contains("Upstream (deps) (1): src/right/item.ts"),
        "expected array diamond extends to preserve inherited baseUrl on second branch:\n{}",
        out_arr.text
    );
}

#[tokio::test]
async fn dep_graph_resolves_rust_custom_lib_name() {
    let dir = TempDirGuard::new("dep-graph-rust-lib-name");
    dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    dir.write(
        "crates/my-pkg/Cargo.toml",
        "\
[package]
name = \"my-pkg\"
version = \"0.1.0\"

[lib]
name = \"custom_core\"
",
    );
    dir.write(
        "crates/my-pkg/src/lib.rs",
        "pub fn answer() -> i32 { 42 }\n",
    );
    dir.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "crates/app/src/lib.rs",
        "use custom_core::answer;\npub fn main_val() -> i32 { answer() }\n",
    );

    let out = run_dep_graph(
        json!({ "paths": ["crates/app/src/lib.rs"], "direction": "deps" }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains("Upstream (deps) (1): crates/my-pkg/src/lib.rs"),
        "expected [lib] name = \"custom_core\" to resolve to crates/my-pkg/src/lib.rs:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_discovers_subpackage_tsconfigs_with_config_dir_without_root_references() {
    let dir = TempDirGuard::new("dep-graph-subpkg-tsconfig-configdir");
    // Root tsconfig has NO `references` at all, plus a shared base config using `${configDir}`.
    dir.write(
        "tsconfig.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["src/*"]
    }
  }
}"#,
    );
    dir.write(
        "tsconfig.base.json",
        r#"{
  "compilerOptions": {
    "paths": {
      "@shared/*": ["${configDir}/shared/*"]
    }
  }
}"#,
    );
    dir.write(
        "packages/a/tsconfig.json",
        r#"{
  "extends": "../../tsconfig.base.json",
  "compilerOptions": {
    "paths": {
      "@/*": ["${configDir}/src/*"]
    }
  }
}"#,
    );
    dir.write(
        "packages/b/tsconfig.json",
        r#"{
  "extends": "../../tsconfig.base.json",
  "compilerOptions": {
    "paths": {
      "@/*": ["${configDir}/src/*"]
    }
  }
}"#,
    );
    dir.write(
        "apps/web/jsconfig.json",
        r#"{
  "compilerOptions": {
    "baseUrl": "${configDir}/src",
    "paths": {
      "~/*": ["${configDir}/src/*"]
    }
  }
}"#,
    );
    dir.write("src/root_only.ts", "export const rootOnly = 0;\n");
    dir.write("packages/a/src/helper.ts", "export const aHelper = 1;\n");
    dir.write("packages/a/src/only_a.ts", "export const onlyA = 2;\n");
    dir.write("packages/a/shared/cfg.ts", "export const aCfg = 'a';\n");
    dir.write(
        "packages/a/src/index.ts",
        "\
import { aHelper } from '@/helper';
import { aCfg } from '@shared/cfg';
import { rootOnly } from '@/root_only';
import { onlyB } from '@/only_b';
export const a = [aHelper, aCfg, rootOnly, onlyB];
",
    );
    dir.write("packages/b/src/helper.ts", "export const bHelper = 3;\n");
    dir.write("packages/b/src/only_b.ts", "export const onlyB = 4;\n");
    dir.write("packages/b/shared/cfg.ts", "export const bCfg = 'b';\n");
    dir.write(
        "packages/b/src/index.ts",
        "\
import { bHelper } from '@/helper';
import { bCfg } from '@shared/cfg';
import { onlyA } from '@/only_a';
export const b = [bHelper, bCfg, onlyA];
",
    );
    dir.write("apps/web/src/lib.js", "export const libVal = 10;\n");
    dir.write("apps/web/src/components/btn.js", "export const btn = 20;\n");
    dir.write(
        "apps/web/src/app.js",
        "\
import { libVal } from '~/lib';
import { btn } from 'components/btn';
export const total = libVal + btn;
",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let out_a = run_dep_graph(
        json!({
            "paths": ["packages/a/src/index.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_a.is_error, "unexpected error: {}", out_a.text);
    for expected in [
        "packages/a/src/helper.ts",
        "packages/a/shared/cfg.ts",
        "src/root_only.ts",
        "External (1): @/only_b",
    ] {
        assert!(
            out_a.text.contains(expected),
            "missing {expected:?} in package A deps:\n{}",
            out_a.text
        );
    }
    assert!(
        !out_a.text.contains("packages/b/"),
        "package B paths must never leak into package A:\n{}",
        out_a.text
    );

    let out_b = run_dep_graph(
        json!({
            "paths": ["packages/b/src/index.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_b.is_error, "unexpected error: {}", out_b.text);
    for expected in [
        "packages/b/src/helper.ts",
        "packages/b/shared/cfg.ts",
        "External (1): @/only_a",
    ] {
        assert!(
            out_b.text.contains(expected),
            "missing {expected:?} in package B deps:\n{}",
            out_b.text
        );
    }
    assert!(
        !out_b.text.contains("packages/a/"),
        "package A paths must never leak into package B:\n{}",
        out_b.text
    );

    let out_web = run_dep_graph(
        json!({
            "paths": ["apps/web/src/app.js"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out_web.is_error, "unexpected error: {}", out_web.text);
    assert!(
        out_web.text.contains("apps/web/src/lib.js")
            && out_web.text.contains("apps/web/src/components/btn.js"),
        "expected subpackage jsconfig.json with ${{configDir}} paths & baseUrl to resolve:\n{}",
        out_web.text
    );

    // Also verify monorepo with NO root tsconfig.json at all still discovers subpackage tsconfigs.
    let no_root = TempDirGuard::new("dep-graph-subpkg-no-root-tsconfig");
    no_root.write(
        "packages/alpha/tsconfig.json",
        r#"{ "compilerOptions": { "paths": { "@/*": ["${configDir}/src/*"] } } }"#,
    );
    no_root.write("packages/alpha/src/util.ts", "export const u = 1;\n");
    no_root.write(
        "packages/alpha/src/main.ts",
        "import { u } from '@/util';\nexport const m = u;\n",
    );
    let out_no_root = run_dep_graph(
        json!({ "paths": ["packages/alpha/src/main.ts"], "direction": "deps" }),
        no_root.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        !out_no_root.is_error,
        "unexpected error: {}",
        out_no_root.text
    );
    assert!(
        out_no_root
            .text
            .contains("Upstream (deps) (1): packages/alpha/src/util.ts"),
        "expected subpackage tsconfig discovery even without root tsconfig.json:\n{}",
        out_no_root.text
    );
}

#[tokio::test]
async fn dep_graph_promotes_js_subpackage_cwd_to_enclosing_pnpm_and_npm_workspace_root() {
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. pnpm workspace inside a git repo, invoked from `packages/app` subpackage cwd.
    let pnpm_repo = TempDirGuard::new("dep-graph-subpkg-cwd-pnpm");
    run_git_sync(pnpm_repo.path(), &["init"]);
    pnpm_repo.write("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n");
    pnpm_repo.write(
        "packages/shared/package.json",
        r#"{ "name": "@acme/shared", "source": "./src/index.ts" }"#,
    );
    pnpm_repo.write(
        "packages/shared/src/index.ts",
        "export const SHARED_TOKEN = 'ok';\n",
    );
    pnpm_repo.write("packages/app/package.json", r#"{ "name": "@acme/app" }"#);
    pnpm_repo.write(
        "packages/app/src/index.ts",
        "import { SHARED_TOKEN } from '@acme/shared';\nexport const app = SHARED_TOKEN;\n",
    );

    let pnpm_out = run_dep_graph(
        json!({
            "paths": ["src/index.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &pnpm_repo.path().join("packages/app"),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!pnpm_out.is_error, "unexpected error: {}", pnpm_out.text);
    assert!(
        pnpm_out
            .text
            .contains("Upstream (deps) (1): packages/shared/src/index.ts"),
        "expected packages/app cwd to promote to enclosing pnpm-workspace.yaml root:\n{}",
        pnpm_out.text
    );
    assert!(
        pnpm_out.text.contains("External (0): (none)"),
        "@acme/shared must resolve locally rather than as external:\n{}",
        pnpm_out.text
    );

    // 2. npm/yarn `package.json` workspaces (non-git dir), invoked from `packages/app` subpackage cwd.
    let npm_ws = TempDirGuard::new("dep-graph-subpkg-cwd-npm-ws");
    npm_ws.write(
        "package.json",
        r#"{ "name": "acme-mono", "private": true, "workspaces": ["packages/*"] }"#,
    );
    npm_ws.write(
        "packages/shared/package.json",
        r#"{ "name": "@acme/shared", "main": "./dist/index.js" }"#,
    );
    npm_ws.write(
        "packages/shared/src/index.ts",
        "export const SHARED_VAL = 99;\n",
    );
    npm_ws.write("packages/app/package.json", r#"{ "name": "@acme/app" }"#);
    npm_ws.write(
        "packages/app/src/index.ts",
        "import { SHARED_VAL } from '@acme/shared';\nexport const out = SHARED_VAL;\n",
    );

    let npm_out = run_dep_graph(
        json!({
            "paths": ["src/index.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &npm_ws.path().join("packages/app"),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!npm_out.is_error, "unexpected error: {}", npm_out.text);
    assert!(
        npm_out
            .text
            .contains("Upstream (deps) (1): packages/shared/src/index.ts"),
        "expected packages/app cwd to promote to enclosing package.json workspaces root:\n{}",
        npm_out.text
    );
    assert!(
        npm_out.text.contains("External (0): (none)"),
        "@acme/shared must resolve locally in npm workspaces:\n{}",
        npm_out.text
    );
}

#[tokio::test]
async fn dep_graph_rejects_windows_drive_relative_and_control_char_paths() {
    let dir = TempDirGuard::new("dep-graph-checked-paths");
    dir.write("src/a.ts", "export const a = 1;\n");
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    if cfg!(windows) {
        for bad in ["C:foo", r"\foo", "/foo/bar"] {
            let bad_path = run_dep_graph(
                json!({ "paths": [bad], "direction": "deps" }),
                dir.path(),
                ToolRuntimeConfig::default(),
                Arc::clone(&analyzer),
            )
            .await;
            assert!(
                bad_path.is_error && bad_path.text.contains("Windows drive-relative path"),
                "expected drive-relative rejection for dep_graph path {bad:?}, got: {}",
                bad_path.text
            );

            let bad_cwd = run_dep_graph(
                json!({ "paths": ["src/a.ts"], "direction": "deps" }),
                Path::new(bad),
                ToolRuntimeConfig::default(),
                Arc::clone(&analyzer),
            )
            .await;
            assert!(
                bad_cwd.is_error && bad_cwd.text.contains("Windows drive-relative path"),
                "expected drive-relative rejection for dep_graph cwd {bad:?}, got: {}",
                bad_cwd.text
            );
        }
    }

    let ctrl_path = run_dep_graph(
        json!({ "paths": ["src/a\0b.ts"], "direction": "deps" }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        ctrl_path.is_error && ctrl_path.text.contains("control characters"),
        "expected control-char rejection for dep_graph path, got: {}",
        ctrl_path.text
    );

    let ctrl_cwd = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "deps" }),
        Path::new("bad\ncwd"),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        ctrl_cwd.is_error && ctrl_cwd.text.contains("control characters"),
        "expected control-char rejection for dep_graph cwd, got: {}",
        ctrl_cwd.text
    );
}

#[tokio::test]
async fn dep_graph_invalidates_cached_resolver_and_rendered_cache_when_extended_non_tsconfig_changes()
 {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);

    let dir = TempDirGuard::new("dep-graph-extends-base-json");
    dir.write(
        "tsconfig.json",
        r#"{
  "extends": "./tsconfig/base.json"
}
"#,
    );
    dir.write(
        "tsconfig/base.json",
        r#"{
  "compilerOptions": {
    "baseUrl": "..",
    "paths": {
      "@app/*": ["src/v1/*"]
    }
  }
}
"#,
    );
    dir.write("src/v1/target.ts", "export const ver = 1;\n");
    dir.write("src/v2_updated/target.ts", "export const ver = 2;\n");
    dir.write(
        "src/entry.ts",
        "import { ver } from '@app/target';\nexport const out = ver;\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    let first = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!first.is_error, "unexpected error: {}", first.text);
    assert!(
        first.text.contains("src/v1/target.ts") && !first.text.contains("src/v2_updated/target.ts"),
        "initial query must resolve @app/target via tsconfig/base.json to v1:\n{}",
        first.text
    );

    let repo = engine.get_or_create_repo(dir.path());
    let (cat_gen, man_gen) = {
        let st = repo.read_state();
        (st.catalog_generation, st.manifest_generation)
    };
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    assert!(
        cache_ext
            .cached_resolver_if_fresh(cat_gen, man_gen)
            .is_some(),
        "resolver should be fresh before editing extended tsconfig/base.json"
    );

    // Edit the extended non-`tsconfig*` file without touching `tsconfig.json` or any `.ts` file.
    dir.write(
        "tsconfig/base.json",
        r#"{
  "compilerOptions": {
    "baseUrl": "..",
    "paths": {
      "@app/*": ["src/v2_updated/*"]
    }
  }
}
"#,
    );
    assert!(
        cache_ext
            .cached_resolver_if_fresh(cat_gen, man_gen)
            .is_none(),
        "cached_resolver_if_fresh must detect stale non-tsconfig extended config"
    );

    let second = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!second.is_error, "unexpected error: {}", second.text);
    assert!(
        second.text.contains("src/v2_updated/target.ts")
            && !second.text.contains("src/v1/target.ts"),
        "second query must invalidate rendered_cache/resolver and resolve to v2_updated:\n{}",
        second.text
    );

    // Verify `direction: "both"` / reverse edges were also rebuilt with the updated resolver.
    let reverse_check = run_dep_graph(
        json!({
            "paths": ["src/v2_updated/target.ts"],
            "direction": "rdeps"
        }),
        dir.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(
        !reverse_check.is_error && reverse_check.text.contains("src/entry.ts"),
        "expected reverse edge from src/entry.ts to v2_updated/target.ts:\n{}",
        reverse_check.text
    );

    // The library also has to detect overwritten configs without the native change probe.
    let (catalog, manifest) = {
        let state = repo.read_state();
        (state.catalog_generation, state.manifest_generation)
    };
    assert!(
        cache_ext
            .cached_resolver_if_fresh(catalog, manifest)
            .is_some()
    );
    let path = dir.path().join("tsconfig/base.json");
    let before = std::fs::metadata(&path).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    dir.write(
        "tsconfig/base.json",
        &raw.replace("v2_updated", "v1_updated"),
    );
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    assert!(
        cache_ext
            .cached_resolver_if_fresh(catalog, manifest)
            .is_none()
    );
}

#[test]
fn oversized_extended_config_invalidates_on_removal_or_recovery() {
    use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
    use agyrs_core::ImportedModule;

    let parent = TempDirGuard::new("dep-graph-oversized-extends");
    parent.write("repo/tsconfig.json", r#"{"extends":"../shared"}"#);
    parent.write("repo/a.ts", "import 'mod';\n");
    parent.write("repo/src/mod.ts", "export const ok = 1;\n");
    parent.write("shared.json", r#"{"compilerOptions":{"baseUrl":"src"}}"#);
    parent.write("shared", &" ".repeat(512 * 1024 + 1));
    let known = std::collections::HashSet::from(["a.ts".to_string(), "src/mod.ts".to_string()]);
    let imp = ImportedModule {
        alias: None,
        specifier: "mod".to_string(),
        line: 1,
        end_line: 1,
        kind: "import".to_string(),
        is_reexport: false,
    };

    let r1 = ImportResolver::build(&parent.path().join("repo"), known.clone());
    assert!(!r1.extra_config_files_stale());
    assert!(matches!(
        r1.resolve("a.ts", &imp),
        ResolvedImport::External(_)
    ));

    // Removing the preferred candidate exposes shared.json without a repo change.
    std::fs::remove_file(parent.path().join("shared")).expect("remove oversized config");
    assert!(r1.extra_config_files_stale());

    // Rebuilding after removal adopts shared.json and still watches higher-priority candidates.
    let r2 = ImportResolver::build(&parent.path().join("repo"), known.clone());
    assert!(!r2.extra_config_files_stale());
    assert_eq!(
        r2.resolve("a.ts", &imp),
        ResolvedImport::Local(vec!["src/mod.ts".to_string()])
    );

    // Recreating `shared` as a regular file must invalidate BOTH the old and rebuilt resolvers.
    parent.write("shared", "{}");
    assert!(r1.extra_config_files_stale());
    assert!(r2.extra_config_files_stale());

    // Recreating `shared/tsconfig.json` as a directory candidate must also invalidate.
    std::fs::remove_file(parent.path().join("shared")).expect("remove recovered file");
    let r3 = ImportResolver::build(&parent.path().join("repo"), known);
    assert!(!r3.extra_config_files_stale());
    parent.write("shared/tsconfig.json", "{}");
    assert!(r3.extra_config_files_stale());
}

#[cfg(windows)]
#[tokio::test]
async fn dep_graph_invalidates_same_size_same_mtime_source_edits_for_deps_and_rdeps() {
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine, register_file_change_probe};
    use std::fs::{File, FileTimes};
    use std::os::windows::fs::FileTimesExt;
    use std::time::{Duration, UNIX_EPOCH};

    if !crate::isolated_plugin_data::in_child() {
        return;
    }

    const MODIFIED: u64 = 1_610_003_258;
    register_file_change_probe(|file| {
        let meta = file.metadata().ok()?;
        if meta.modified().ok()? != UNIX_EPOCH + Duration::from_secs(MODIFIED) {
            return None;
        }
        let stamp = meta.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some([1, 1, stamp.as_secs()])
    });

    let ws = TempDirGuard::new("dep-graph-same-fp-source");
    let root = agyrs_core::paths::canonicalize_best_effort(ws.path());
    ws.write("app.ts", "import { run } from './ui/index';\nrun();\n");
    ws.write("ui/one.ts", "export function run() {}\n");
    ws.write("ui/two.ts", "export function run() {}\n");
    let barrel = root.join("ui/index.ts");
    let write_barrel = |target: &str, created: u64| {
        ws.write(
            "ui/index.ts",
            &format!("export {{ run }} from './{target}';\n"),
        );
        let times = FileTimes::new()
            .set_created(UNIX_EPOCH + Duration::from_secs(created))
            .set_modified(UNIX_EPOCH + Duration::from_secs(MODIFIED));
        File::options()
            .write(true)
            .open(&barrel)
            .unwrap()
            .set_times(times)
            .unwrap();
    };
    write_barrel("one", MODIFIED - 3);
    let fp = FileFingerprint::from_path(&barrel).unwrap();

    static ENGINE: std::sync::OnceLock<WorkspaceEngine> = std::sync::OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = agyrs_core::ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..Default::default()
    };
    let analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer> =
        std::sync::Arc::new(agyrs_outline::TreeSitterAstAnalyzer);
    let run = |paths: &[&str], dir: &str| {
        let args = json!({
            "paths": paths,
            "direction": dir,
            "depth": 3
        });
        let root = root.clone();
        let analyzer = std::sync::Arc::clone(&analyzer);
        async move {
            let out = run_dep_graph(args, &root, cfg, analyzer).await;
            assert!(!out.is_error, "{}", out.text);
            out.text
        }
    };

    // Warm catalog content (as batch_search would) plus Deps, Rdeps, and FileAstCache.
    engine.get_or_create_repo(&root).sync_if_needed(true);
    let deps_v1 = run(&["app.ts"], "deps").await;
    assert!(
        deps_v1.contains("ui/one.ts") && !deps_v1.contains("ui/two.ts"),
        "{deps_v1}"
    );
    let rdeps_v1 = run(&["ui/two.ts"], "rdeps").await;
    assert!(!rdeps_v1.contains("ui/index.ts"), "{rdeps_v1}");

    // Direct same-size/same-mtime rewrite (no trace in between): Deps and Rdeps both update.
    write_barrel("two", MODIFIED - 2);
    assert_eq!(FileFingerprint::from_path(&barrel), Some(fp));
    let deps_v2 = run(&["app.ts"], "deps").await;
    assert!(
        deps_v2.contains("ui/two.ts") && !deps_v2.contains("ui/one.ts"),
        "{deps_v2}"
    );
    let rdeps_v2 = run(&["ui/two.ts"], "rdeps").await;
    assert!(rdeps_v2.contains("ui/index.ts"), "{rdeps_v2}");
    let rdeps_one_v2 = run(&["ui/one.ts"], "rdeps").await;
    assert!(!rdeps_one_v2.contains("ui/index.ts"), "{rdeps_one_v2}");

    // Same-size/same-mtime rewrite followed by trace write-through: dep_graph stays in sync.
    write_barrel("one", MODIFIED - 1);
    assert_eq!(FileFingerprint::from_path(&barrel), Some(fp));
    let traced = crate::trace::Graph::scan_with_engine(
        std::slice::from_ref(&root),
        analyzer.as_ref(),
        Some(engine),
        std::time::Instant::now() + Duration::from_secs(5),
        || false,
    )
    .expect("trace after second rewrite");
    assert!(!traced.sources.is_empty());
    let deps_v3 = run(&["app.ts"], "deps").await;
    assert!(
        deps_v3.contains("ui/one.ts") && !deps_v3.contains("ui/two.ts"),
        "{deps_v3}"
    );
    let rdeps_v3 = run(&["ui/one.ts"], "rdeps").await;
    assert!(rdeps_v3.contains("ui/index.ts"), "{rdeps_v3}");
}

#[tokio::test]
async fn dep_graph_reloads_when_initially_missing_extended_non_tsconfig_is_created() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);

    let dir = TempDirGuard::new("dep-graph-missing-extends-created");
    std::fs::create_dir_all(dir.path().join("empty_dir")).expect("mkdir empty_dir");
    dir.write(
        "tsconfig.json",
        r#"{
  "extends": "./base.config.json",
  "references": [
    { "path": "./empty_dir" },
    { "path": "ref.config.json" }
  ]
}
"#,
    );
    dir.write("src/util.ts", "export const util = 1;\n");
    dir.write("sub/ref_target.ts", "export const refVal = 2;\n");
    dir.write(
        "src/app.ts",
        "import { util } from '@alias/util';\nimport { refVal } from '@ref/ref_target';\nexport const sum = util + refVal;\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    let first = run_dep_graph(
        json!({
            "paths": ["src/app.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!first.is_error, "unexpected error: {}", first.text);
    assert!(
        !first.text.contains("src/util.ts") && !first.text.contains("sub/ref_target.ts"),
        "initially missing configs should leave aliases unresolved:\n{}",
        first.text
    );

    let repo = engine.get_or_create_repo(dir.path());
    let (cat_gen, man_gen) = {
        let st = repo.read_state();
        (st.catalog_generation, st.manifest_generation)
    };
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    assert!(
        cache_ext
            .cached_resolver_if_fresh(cat_gen, man_gen)
            .is_some(),
        "existing directory reference without tsconfig.json must not cause cache thrashing"
    );

    // Create the previously missing extended non-`tsconfig*` file without touching `tsconfig.json`.
    dir.write(
        "base.config.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@alias/*": ["src/*"]
    }
  }
}
"#,
    );
    let second = run_dep_graph(
        json!({
            "paths": ["src/app.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!second.is_error, "unexpected error: {}", second.text);
    assert!(
        second.text.contains("src/util.ts"),
        "creating initially missing extends non-tsconfig must invalidate cache:\n{}",
        second.text
    );

    // Now create the previously missing referenced config file without touching `tsconfig.json`.
    dir.write(
        "ref.config.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@ref/*": ["sub/*"]
    }
  }
}
"#,
    );
    let third = run_dep_graph(
        json!({
            "paths": ["src/app.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(!third.is_error, "unexpected error: {}", third.text);
    assert!(
        third.text.contains("src/util.ts") && third.text.contains("sub/ref_target.ts"),
        "creating initially missing references non-tsconfig must invalidate cache:\n{}",
        third.text
    );
}

#[tokio::test]
async fn dep_graph_cache_clears_edges_after_file_deletion_and_emptied_imports() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let dir = TempDirGuard::new("dep-graph-cache-delete-clear");
    dir.write(
        "src/a.ts",
        "import { b } from './b';\nimport 'ext-a';\nexport const a = b;\n",
    );
    dir.write(
        "src/b.ts",
        "import { a } from './a';\nimport 'ext-b';\nexport const b = a;\n",
    );
    dir.write(
        "src/c.ts",
        "import { b } from './b';\nexport const c = b;\n",
    );

    let initial = run_dep_graph(
        json!({
            "paths": ["src/a.ts"],
            "direction": "both",
            "detect_cycles": true,
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!initial.is_error, "{}", initial.text);

    let repo = engine.get_or_create_repo(dir.path());
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    let snap0 = cache_ext.debug_edge_keys();
    assert!(snap0.forward_edges.contains_key("src/a.ts"));
    assert!(snap0.cycle_forward_edges.contains_key("src/a.ts"));
    assert!(snap0.external_edges.contains_key("src/a.ts"));
    assert!(
        snap0
            .reverse_edges
            .get("src/b.ts")
            .is_some_and(|r| r.contains("src/a.ts") && r.contains("src/c.ts"))
    );

    // 1. Clear all imports in `src/a.ts`: all edge maps for `src/a.ts` must be scrubbed.
    dir.write("src/a.ts", "export const a = 1;\n");
    let after_clear = run_dep_graph(
        json!({
            "paths": ["src/a.ts"],
            "direction": "both",
            "detect_cycles": true,
            "include_external": true
        }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!after_clear.is_error, "{}", after_clear.text);

    let snap1 = cache_ext.debug_edge_keys();
    assert!(
        !snap1.forward_edges.contains_key("src/a.ts")
            && !snap1.cycle_forward_edges.contains_key("src/a.ts")
            && !snap1.external_edges.contains_key("src/a.ts"),
        "clearing imports in src/a.ts left stale edge entries: {snap1:?}"
    );
    assert!(
        snap1
            .reverse_edges
            .get("src/b.ts")
            .is_some_and(|r| !r.contains("src/a.ts") && r.contains("src/c.ts")),
        "reverse_edges for src/b.ts must remove src/a.ts: {:?}",
        snap1.reverse_edges
    );

    // 2. Delete `src/b.ts` from disk: `src/b.ts` must be removed from all cache edge maps.
    std::fs::remove_file(dir.path().join("src/b.ts")).expect("delete src/b.ts");
    let after_delete = run_dep_graph(
        json!({
            "paths": ["src/c.ts"],
            "direction": "both",
            "detect_cycles": true,
            "include_external": true
        }),
        dir.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(!after_delete.is_error, "{}", after_delete.text);

    let snap2 = cache_ext.debug_edge_keys();
    assert!(
        !snap2.files.contains("src/b.ts")
            && !snap2.forward_edges.contains_key("src/b.ts")
            && !snap2.cycle_forward_edges.contains_key("src/b.ts")
            && !snap2.external_edges.contains_key("src/b.ts")
            && !snap2.reverse_edges.contains_key("src/b.ts")
            && snap2
                .reverse_edges
                .values()
                .all(|set| !set.contains("src/b.ts")),
        "deleting src/b.ts left stale entries in cache: {snap2:?}"
    );
}

#[tokio::test]
async fn dep_graph_invalidates_rendered_cache_when_out_of_repo_extended_config_changes() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let parent = TempDirGuard::new("dep-graph-outside-extends");
    parent.write(
        "shared.base.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@ext/*": ["src/v1/*"]
    }
  }
}
"#,
    );
    let repo_dir = parent.path().join("repo");
    std::fs::create_dir_all(repo_dir.join("src/v1")).expect("mkdir v1");
    std::fs::create_dir_all(repo_dir.join("src/v2_updated")).expect("mkdir v2");
    run_git_sync(&repo_dir, &["init"]);
    parent.write(
        "repo/tsconfig.json",
        "{\n  \"extends\": \"../shared.base.json\"\n}\n",
    );
    parent.write("repo/src/v1/target.ts", "export const ver = 1;\n");
    parent.write("repo/src/v2_updated/target.ts", "export const ver = 2;\n");
    parent.write(
        "repo/src/entry.ts",
        "import { ver } from '@ext/target';\nexport const out = ver;\n",
    );

    // 1st query builds resolver + rendered_cache; 2nd identical query hits rendered_cache.
    let q1 = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &repo_dir,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !q1.is_error && q1.text.contains("src/v1/target.ts"),
        "{}",
        q1.text
    );

    let q2 = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &repo_dir,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert_eq!(q1.text, q2.text);

    let repo = engine.get_or_create_repo(&repo_dir);
    let gen_before = repo.read_state().content_generation;
    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    assert!(
        cache_ext.debug_edge_keys().rendered_cache_len >= 1,
        "second identical query must populate rendered_cache"
    );

    // Modify ONLY `../shared.base.json` outside the repo (`content_generation` remains identical).
    parent.write(
        "shared.base.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@ext/*": ["src/v2_updated/*"]
    }
  }
}
"#,
    );

    let q3 = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "include_external": true
        }),
        &repo_dir,
        cfg,
        analyzer,
    )
    .await;
    assert_eq!(
        repo.read_state().content_generation,
        gen_before,
        "editing out-of-repo shared.base.json must not alter repo content_generation"
    );
    assert!(
        !q3.is_error
            && q3.text.contains("src/v2_updated/target.ts")
            && !q3.text.contains("src/v1/target.ts"),
        "out-of-repo extended config edit must invalidate rendered_cache:\n{}",
        q3.text
    );
}

#[tokio::test]
async fn dep_graph_cache_falls_back_to_disk_for_explicit_gitignored_or_hidden_subdir() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let dir = TempDirGuard::new("dep-graph-cache-ignored-fallback");
    run_git_sync(dir.path(), &["init"]);
    dir.write(".gitignore", "ignored_pkg/\n");
    dir.write("src/main.ts", "export const main = 1;\n");
    dir.write(
        "ignored_pkg/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );
    dir.write("ignored_pkg/b.ts", "export const b = 2;\n");
    dir.write(
        ".hidden_pkg/x.ts",
        "import { y } from './y';\nexport const x = y;\n",
    );
    dir.write(".hidden_pkg/y.ts", "export const y = 3;\n");

    let warm = run_dep_graph(
        json!({ "paths": ["src/main.ts"], "direction": "both" }),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!warm.is_error, "{}", warm.text);

    for sub in ["ignored_pkg", ".hidden_pkg"] {
        let out = run_dep_graph(
            json!({ "paths": [sub], "direction": "both" }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!out.is_error, "{sub}: {}", out.text);
        assert!(
            out.text.contains(&format!("{sub}/")),
            "explicit {sub} must fall back to disk walk instead of returning empty:\n{}",
            out.text
        );
    }

    let repo = engine.get_or_create_repo(dir.path());
    let cached_keys = repo
        .dep_graph_extension(CachedRepoDepGraph::new)
        .debug_edge_keys();
    assert!(
        !cached_keys
            .files
            .iter()
            .any(|p| p.starts_with("ignored_pkg/") || p.starts_with(".hidden_pkg/")),
        "ignored/hidden fallback must not pollute warm cache files: {:?}",
        cached_keys.files
    );
}

#[tokio::test]
async fn dep_graph_watcher_active_verifies_disk_fingerprints_across_deps_rdeps_and_both() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    struct WatchedCleanup {
        hook_key: Option<PathBuf>,
        repo: Option<Arc<RepoHandle>>,
        ws: TempDirGuard,
    }
    impl Drop for WatchedCleanup {
        fn drop(&mut self) {
            if let Some(ref key) = self.hook_key {
                crate::diff_impact::clear_post_sync_hook(key);
            }
            if let Some(ref repo) = self.repo {
                repo.stop_watcher();
            }
        }
    }

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let mut guard = WatchedCleanup {
        hook_key: None,
        repo: None,
        ws: TempDirGuard::watched("dep-graph-watcher-freshness"),
    };
    run_git_sync(guard.ws.path(), &["init", "-q"]);
    guard.ws.write(
        "src/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );
    guard.ws.write("src/b.ts", "export const b = 1;\n");
    guard.ws.write("src/c.ts", "export const c = 2;\n");
    guard.ws.write("src/d.ts", "export const d = 3;\n");
    guard.ws.write("src/e.ts", "export const e = 4;\n");

    let repo = engine.get_or_create_repo(guard.ws.path());
    let repo_root = repo.root().to_path_buf();
    guard.hook_key = Some(repo_root.clone());
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(
            st.watcher_active,
            "real OS watcher must be active outside std::env::temp_dir()"
        );
        let &idx = st.path_to_idx.get("src/a.ts").expect("src/a.ts indexed");
        assert!(
            st.files[idx].text.is_some(),
            "RAM text must be populated to verify stale RAM is bypassed"
        );
    }

    let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
    let a_path = guard.ws.path().join("src/a.ts");
    let d_path = guard.ws.path().join("src/d.ts");

    // 1. `Deps`: warm cache + `rendered_cache`, then overwrite `src/a.ts` after `sync_if_needed`.
    let deps_warm = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "deps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !deps_warm.is_error
            && deps_warm.text.contains("src/b.ts")
            && !deps_warm.text.contains("src/c.ts"),
        "{}",
        deps_warm.text
    );
    assert!(
        cache_ext.debug_edge_keys().rendered_cache_len >= 1,
        "warm Deps query must populate rendered_cache"
    );

    let a_for_deps = a_path.clone();
    let _ = crate::diff_impact::register_post_sync_hook(repo_root.clone(), move || {
        std::fs::write(
            &a_for_deps,
            "// post-sync deps update\nimport { c } from './c';\nexport const a = c;\n",
        )
        .expect("write src/a.ts for Deps");
    });
    let deps_fresh = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "deps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !deps_fresh.is_error
            && deps_fresh.text.contains("src/c.ts")
            && !deps_fresh.text.contains("src/b.ts"),
        "watcher_active Deps must ignore stale rendered_cache and RAM text:\n{}",
        deps_fresh.text
    );

    // 2. `Rdeps`: sync cleanly, warm full graph + `rendered_cache`, then edit `src/a.ts` post-sync.
    engine.invalidate_paths(std::slice::from_ref(&a_path));
    repo.sync_if_needed(true);
    let rdeps_c_warm = run_dep_graph(
        json!({ "paths": ["src/c.ts"], "direction": "rdeps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !rdeps_c_warm.is_error && rdeps_c_warm.text.contains("src/a.ts"),
        "{}",
        rdeps_c_warm.text
    );
    let rdeps_d_warm = run_dep_graph(
        json!({ "paths": ["src/d.ts"], "direction": "rdeps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !rdeps_d_warm.is_error && !rdeps_d_warm.text.contains("src/a.ts"),
        "{}",
        rdeps_d_warm.text
    );
    assert!(
        cache_ext.debug_edge_keys().rendered_cache_len >= 1,
        "warm Rdeps queries must populate rendered_cache"
    );
    let hit = run_dep_graph(
        json!({ "paths": ["src/c.ts"], "direction": "rdeps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert_eq!(hit, rdeps_c_warm);

    let a_for_rdeps = a_path.clone();
    let _ = crate::diff_impact::register_post_sync_hook(repo_root.clone(), move || {
        std::fs::write(
            &a_for_rdeps,
            "// post-sync rdeps update with more bytes\nimport { d } from './d';\nexport const a = d;\n",
        )
        .expect("write src/a.ts for Rdeps");
    });
    let rdeps_d_fresh = run_dep_graph(
        json!({ "paths": ["src/d.ts"], "direction": "rdeps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !rdeps_d_fresh.is_error && rdeps_d_fresh.text.contains("src/a.ts"),
        "watcher_active Rdeps must immediately surface new reverse edge:\n{}",
        rdeps_d_fresh.text
    );
    let rdeps_c_fresh = run_dep_graph(
        json!({ "paths": ["src/c.ts"], "direction": "rdeps" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !rdeps_c_fresh.is_error && !rdeps_c_fresh.text.contains("src/a.ts"),
        "watcher_active Rdeps must immediately drop removed reverse edge:\n{}",
        rdeps_c_fresh.text
    );

    // 3. `Both`: sync cleanly, warm `Both` + `rendered_cache`, then edit `src/a.ts` and delete `src/d.ts`.
    engine.invalidate_paths(std::slice::from_ref(&a_path));
    repo.sync_if_needed(true);
    let both_warm = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "both" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !both_warm.is_error
            && both_warm.text.contains("src/d.ts")
            && !both_warm.text.contains("src/e.ts"),
        "{}",
        both_warm.text
    );

    let _ = crate::diff_impact::register_post_sync_hook(repo_root, move || {
        std::fs::remove_file(&d_path).expect("delete src/d.ts");
        std::fs::write(
            &a_path,
            "// post-sync both update with extra padding bytes\nimport { e } from './e';\nexport const a = e;\n",
        )
        .expect("write src/a.ts for Both");
    });
    let both_fresh = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "both" }),
        guard.ws.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(
        !both_fresh.is_error
            && both_fresh.text.contains("src/e.ts")
            && !both_fresh.text.contains("src/d.ts"),
        "watcher_active Both must immediately reflect post-sync edit and deletion:\n{}",
        both_fresh.text
    );
}

#[tokio::test]
async fn dep_graph_watcher_active_detects_post_sync_manifest_edit() {
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    struct WatchedCleanup {
        hook_key: Option<PathBuf>,
        repo: Option<Arc<RepoHandle>>,
        ws: TempDirGuard,
    }
    impl Drop for WatchedCleanup {
        fn drop(&mut self) {
            if let Some(ref key) = self.hook_key {
                crate::diff_impact::clear_post_sync_hook(key);
            }
            if let Some(ref repo) = self.repo {
                repo.stop_watcher();
            }
        }
    }

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let mut guard = WatchedCleanup {
        hook_key: None,
        repo: None,
        ws: TempDirGuard::watched("dep-graph-watcher-manifest"),
    };
    run_git_sync(guard.ws.path(), &["init", "-q"]);
    guard.ws.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/app\", \"crates/lib_v1\"]\n",
    );
    guard.ws.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    guard.ws.write(
        "crates/app/src/lib.rs",
        "use shared_api::value;\npub fn run() -> i32 { value() }\n",
    );
    guard.ws.write(
        "crates/lib_v1/Cargo.toml",
        "[package]\nname = \"lib-v1\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"shared_api\"\npath = \"src/v1.rs\"\n",
    );
    guard
        .ws
        .write("crates/lib_v1/src/v1.rs", "pub fn value() -> i32 { 1 }\n");
    guard
        .ws
        .write("crates/lib_v1/src/v2.rs", "pub fn value() -> i32 { 2 }\n");

    let repo = engine.get_or_create_repo(guard.ws.path());
    let repo_root = repo.root().to_path_buf();
    guard.hook_key = Some(repo_root.clone());
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);

    let warm = run_dep_graph(
        json!({ "paths": ["crates/app/src/lib.rs"], "direction": "both" }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !warm.is_error
            && warm.text.contains("crates/lib_v1/src/v1.rs")
            && !warm.text.contains("crates/lib_v1/src/v2.rs"),
        "{}",
        warm.text
    );

    let manifest_path = guard.ws.path().join("crates/lib_v1/Cargo.toml");
    let _ = crate::diff_impact::register_post_sync_hook(repo_root, move || {
        std::fs::write(
            &manifest_path,
            "# updated manifest path\n[package]\nname = \"lib-v1\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nname = \"shared_api\"\npath = \"src/v2.rs\"\n",
        )
        .expect("update Cargo.toml");
    });
    let fresh = run_dep_graph(
        json!({ "paths": ["crates/app/src/lib.rs"], "direction": "both" }),
        guard.ws.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(
        !fresh.is_error
            && fresh.text.contains("crates/lib_v1/src/v2.rs")
            && !fresh.text.contains("crates/lib_v1/src/v1.rs"),
        "watcher_active Cargo.toml edit must invalidate resolver and rendered_cache:\n{}",
        fresh.text
    );
}

#[tokio::test]
async fn dep_graph_watcher_active_depth1_deps_prunes_deleted_target_file() {
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    struct WatchedCleanup {
        hook_key: Option<PathBuf>,
        repo: Option<Arc<RepoHandle>>,
        ws: TempDirGuard,
    }
    impl Drop for WatchedCleanup {
        fn drop(&mut self) {
            if let Some(ref key) = self.hook_key {
                crate::diff_impact::clear_post_sync_hook(key);
            }
            if let Some(ref repo) = self.repo {
                repo.stop_watcher();
            }
        }
    }

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let mut guard = WatchedCleanup {
        hook_key: None,
        repo: None,
        ws: TempDirGuard::watched("dep-graph-watcher-depth1-del"),
    };
    run_git_sync(guard.ws.path(), &["init", "-q"]);
    guard.ws.write("src/b.ts", "export const b = 1;\n");
    guard.ws.write(
        "src/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );

    let repo = engine.get_or_create_repo(guard.ws.path());
    let repo_root = repo.root().to_path_buf();
    guard.hook_key = Some(repo_root.clone());
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);

    let warm = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "deps", "depth": 1 }),
        guard.ws.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !warm.is_error && warm.text.contains("src/b.ts"),
        "{}",
        warm.text
    );

    let deleted_target = guard.ws.path().join("src/b.ts");
    let _ = crate::diff_impact::register_post_sync_hook(repo_root, move || {
        std::fs::remove_file(&deleted_target).expect("remove src/b.ts");
    });
    let after_del = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "deps", "depth": 1 }),
        guard.ws.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(
        !after_del.is_error && !after_del.text.contains("src/b.ts"),
        "depth=1 deps under watcher_active must prune deleted leaf target:\n{}",
        after_del.text
    );
}

#[tokio::test]
async fn dep_graph_exclude_tests_ignores_ancestor_tests_dir_outside_catalog() {
    let outer = TempDirGuard::new("dep-graph-ancestor-tests");
    let repo_dir = outer.path().join("tests").join("my-app");
    std::fs::create_dir_all(repo_dir.join("src")).expect("mkdir src");
    std::fs::create_dir_all(repo_dir.join("extra")).expect("mkdir extra");
    std::fs::write(repo_dir.join(".gitignore"), "extra/\n").expect("write gitignore");
    std::fs::write(repo_dir.join("src/lib.rs"), "pub fn root() {}\n").expect("write lib");
    std::fs::write(
        repo_dir.join("extra/helper.ts"),
        "export const helper = 1;\n",
    )
    .expect("write helper");
    std::fs::write(
        repo_dir.join("extra/app.ts"),
        "import { helper } from './helper';\nexport const app = helper;\n",
    )
    .expect("write app");
    std::fs::write(
        repo_dir.join("extra/app.test.ts"),
        "import { app } from './app';\nexport const t = app;\n",
    )
    .expect("write app.test");
    run_git_sync(&repo_dir, &["init", "-q"]);

    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    let repo = engine.get_or_create_repo(&repo_dir);
    repo.sync_if_needed(true);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({ "paths": ["extra"], "direction": "deps", "exclude_tests": true }),
        &repo_dir,
        cfg,
        analyzer,
    )
    .await;
    assert!(
        !out.is_error && out.text.contains("extra/app.ts") && out.text.contains("extra/helper.ts"),
        "ancestor tests/ dir must not drop outside-catalog production files:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("extra/app.test.ts"),
        "actual test file must still be excluded:\n{}",
        out.text
    );
}
