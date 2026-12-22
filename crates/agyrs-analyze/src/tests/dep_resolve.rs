use super::TempDirGuard;
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport, strip_jsonc};
use crate::run_dep_graph;
use agyrs_core::{ImportedModule, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;

#[test]
fn resolves_python_go_cpp_and_jsonc() {
    let dir = TempDirGuard::new("resolve-langs");
    dir.write("go.mod", "module example.com/myrepo\n\ngo 1.22\n");
    dir.write("pkg/service/svc.go", "package service\n");
    dir.write("cmd/app/main.go", "package main\n");
    dir.write("app/__init__.py", "");
    dir.write("app/models.py", "");
    dir.write("app/views.py", "");
    dir.write("include/common.h", "");
    dir.write("src/main.c", "");

    let known: HashSet<String> = [
        "pkg/service/svc.go",
        "cmd/app/main.go",
        "app/__init__.py",
        "app/models.py",
        "app/views.py",
        "include/common.h",
        "src/main.c",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), known);

    // Go internal module import
    let go_res = ctx.resolve(
        "cmd/app/main.go",
        &ImportedModule {
            alias: None,
            specifier: "example.com/myrepo/pkg/service".to_string(),
            kind: "import".to_string(),
            line: 3,
            end_line: 3,
            is_reexport: false,
        },
    );
    assert_eq!(
        go_res,
        ResolvedImport::Local(vec!["pkg/service/svc.go".to_string()])
    );

    // Python relative import
    let py_res = ctx.resolve(
        "app/views.py",
        &ImportedModule {
            alias: None,
            specifier: ".models".to_string(),
            kind: "import".to_string(),
            line: 1,
            end_line: 1,
            is_reexport: false,
        },
    );
    assert_eq!(
        py_res,
        ResolvedImport::Local(vec!["app/models.py".to_string()])
    );

    // C/C++ local vs system include
    let c_local = ctx.resolve(
        "src/main.c",
        &ImportedModule {
            alias: None,
            specifier: "\"common.h\"".to_string(),
            kind: "include".to_string(),
            line: 1,
            end_line: 1,
            is_reexport: false,
        },
    );
    assert_eq!(
        c_local,
        ResolvedImport::Local(vec!["include/common.h".to_string()])
    );

    let c_sys = ctx.resolve(
        "src/main.c",
        &ImportedModule {
            alias: None,
            specifier: "<stdio.h>".to_string(),
            kind: "include".to_string(),
            line: 2,
            end_line: 2,
            is_reexport: false,
        },
    );
    assert_eq!(c_sys, ResolvedImport::External("<stdio.h>".to_string()));

    // JSONC stripping
    let raw_jsonc =
        "{\n  // comment\n  \"a\": \"http://x/*y*/\", /* block */\n  \"b\": [1, 2,],\n}\n";
    let parsed: serde_json::Value =
        serde_json::from_str(&strip_jsonc(raw_jsonc)).expect("valid stripped JSON");
    assert_eq!(parsed["a"], "http://x/*y*/");
    assert_eq!(parsed["b"][1], 2);
}

#[tokio::test]
async fn dep_graph_resolves_rust_mod_crate_and_workspace_cross_crate_edges() {
    let dir = TempDirGuard::new("dep-graph-rust");
    dir.write(
        "Cargo.toml",
        r#"[workspace]
members = [
    "crates/core-lib",
    "crates/app-bin",
]
"#,
    );
    dir.write(
        "crates/core-lib/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "crates/core-lib/src/lib.rs",
        "pub mod util;\npub mod consumer;\npub fn root_fn() -> i32 { util::magic() }\n",
    );
    dir.write(
        "crates/core-lib/src/util.rs",
        "pub fn magic() -> i32 { 7 }\n",
    );
    dir.write(
        "crates/core-lib/src/consumer.rs",
        "use crate::util::magic;\npub fn doubled() -> i32 { magic() * 2 }\n",
    );
    dir.write(
        "crates/app-bin/Cargo.toml",
        "[package]\nname = \"app-bin\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "crates/app-bin/src/main.rs",
        "\
mod local;
use core_lib::util::magic;
fn main() {
    let _ = magic() + local::run();
}
",
    );
    dir.write(
        "crates/app-bin/src/local.rs",
        "\
use core_lib::root_fn;
pub fn run() -> i32 {
    root_fn()
}
",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({
            "paths": ["crates/app-bin/src/main.rs"],
            "direction": "deps",
            "depth": 2,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("crates/app-bin/src/local.rs")
            && out.text.contains("crates/core-lib/src/util.rs"),
        "expected mod local and cross-crate core_lib::util edges, got:\n{}",
        out.text
    );
    assert!(
        out.text.contains("[d2] crates/core-lib/src/lib.rs"),
        "expected 2nd-hop workspace crate lib root, got:\n{}",
        out.text
    );
    assert!(out.text.contains("Cycles: none"), "{}", out.text);

    let rdeps = run_dep_graph(
        json!({
            "paths": ["crates/core-lib/src/util.rs"],
            "direction": "rdeps",
            "depth": 1,
            "detect_cycles": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!rdeps.is_error, "unexpected error: {}", rdeps.text);
    assert!(
        rdeps.text.contains("crates/app-bin/src/main.rs")
            && rdeps.text.contains("crates/core-lib/src/consumer.rs")
            && rdeps.text.contains("crates/core-lib/src/lib.rs"),
        "expected cross-crate + crate:: + mod reverse deps of util.rs, got:\n{}",
        rdeps.text
    );
}

#[test]
fn resolves_tsconfig_hidden_directories_windows_outdir_and_hash_aliases() {
    let dir = TempDirGuard::new("resolve-tsconfig-hidden-outdir-hash-alias");
    dir.write(
        "tsconfig.json",
        r##"{
  "compilerOptions": {
    "outDir": "Out",
    "paths": { "#lib/*": ["./src/lib/*"] }
  },
  "include": ["**/*.ts"]
}"##,
    );
    let known: HashSet<String> = [
        "src/main.ts",
        "src/lib/util.ts",
        ".storybook/config.ts",
        "out/generated.ts",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let resolver = ImportResolver::build(dir.path(), known);
    let import = |specifier: &str| ImportedModule {
        alias: None,
        specifier: specifier.to_string(),
        kind: "import".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    assert_eq!(
        resolver.resolve("src/main.ts", &import("#lib/util")),
        ResolvedImport::Local(vec!["src/lib/util.ts".to_string()])
    );
    assert!(
        resolver.ts_project(".storybook/config.ts").is_none(),
        "wildcard includes must not walk a hidden directory"
    );
    if cfg!(windows) {
        assert!(
            resolver.ts_project("out/generated.ts").is_none(),
            "the default outDir exclusion must follow Windows path casing"
        );
    }

    let default_dir = TempDirGuard::new("resolve-tsconfig-hidden-default");
    default_dir.write("tsconfig.json", "{}");
    let default_resolver = ImportResolver::build(
        default_dir.path(),
        [".storybook/config.ts".to_string()].into_iter().collect(),
    );
    assert!(
        default_resolver
            .ts_project(".storybook/config.ts")
            .is_none()
    );

    let explicit_dir = TempDirGuard::new("resolve-tsconfig-hidden-explicit");
    explicit_dir.write("tsconfig.json", r#"{ "include": [".storybook/**/*.ts"] }"#);
    let explicit_resolver = ImportResolver::build(
        explicit_dir.path(),
        [".storybook/config.ts".to_string()].into_iter().collect(),
    );
    assert!(
        explicit_resolver
            .ts_project(".storybook/config.ts")
            .is_some()
    );
}

#[test]
fn resolves_tsconfig_references_extends_and_dts_files() {
    let dir = TempDirGuard::new("resolve-tsconfig-refs");
    // Vite 5+ root tsconfig with no compilerOptions, only references.
    dir.write(
        "tsconfig.json",
        r#"{
  "files": [],
  "references": [
    { "path": "./tsconfig.app.json" },
    { "path": "./packages/sub" }
  ]
}"#,
    );
    dir.write(
        "tsconfig.base.json",
        r#"{
  "compilerOptions": {
    "paths": {
      "@shared/*": ["./shared/*"],
      "@/*": ["src/*"]
    }
  }
}"#,
    );
    dir.write(
        "tsconfig.app.json",
        r#"{
  "extends": "./tsconfig.base",
  "compilerOptions": { "baseUrl": "." }
}"#,
    );
    dir.write(
        "packages/sub/tsconfig.json",
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["src/*"]
    }
  }
}"#,
    );

    let known: HashSet<String> = [
        "src/app.ts",
        "src/types.d.ts",
        "src/esm.d.mts",
        "src/cjs.d.cts",
        "src/typed_dir/index.d.ts",
        "shared/util.ts",
        "packages/sub/src/index.ts",
        "packages/sub/src/local.ts",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), known);
    let imp = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "import".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    // Alias from referenced tsconfig.app.json and its `extends` chain.
    assert_eq!(
        ctx.resolve("src/app.ts", &imp("@/types")),
        ResolvedImport::Local(vec!["src/types.d.ts".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/app.ts", &imp("@shared/util")),
        ResolvedImport::Local(vec!["shared/util.ts".to_string()])
    );
    // Directory reference `packages/sub/tsconfig.json` scopes `@/*` to `packages/sub/src/*`.
    assert_eq!(
        ctx.resolve("packages/sub/src/index.ts", &imp("@/local")),
        ResolvedImport::Local(vec!["packages/sub/src/local.ts".to_string()])
    );
    // `.d.mts`, `.d.cts`, and `/index.d.ts` probing.
    assert_eq!(
        ctx.resolve("src/app.ts", &imp("./esm")),
        ResolvedImport::Local(vec!["src/esm.d.mts".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/app.ts", &imp("./cjs")),
        ResolvedImport::Local(vec!["src/cjs.d.cts".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/app.ts", &imp("./typed_dir")),
        ResolvedImport::Local(vec!["src/typed_dir/index.d.ts".to_string()])
    );

    // Cyclic `extends` must terminate safely without infinite recursion.
    let cyc_dir = TempDirGuard::new("resolve-tsconfig-cycle");
    cyc_dir.write("tsconfig.json", r#"{ "extends": "./tsconfig.b.json" }"#);
    cyc_dir.write("tsconfig.b.json", r#"{ "extends": "./tsconfig.json" }"#);
    let cyc_ctx = ImportResolver::build(cyc_dir.path(), HashSet::new());
    assert_eq!(
        cyc_ctx.resolve("src/a.ts", &imp("react")),
        ResolvedImport::External("react".to_string())
    );
}

#[test]
fn resolves_rust_without_sibling_hijack_and_supports_2018_nested_submodules() {
    let dir = TempDirGuard::new("resolve-rust-2018");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );

    let known: HashSet<String> = [
        "src/lib.rs",
        "src/child.rs",
        "src/foo.rs",
        "src/foo/bar.rs",
        "src/foo/baz/mod.rs",
        "src/scan/mod.rs",
        "src/scan/engine.rs",
        "src/scan/git.rs",
        "src/scan/regex.rs",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), known);
    let rust_use = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "use".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };
    let rust_mod = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "mod".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    // Bare `use` in a non-root file must NOT be hijacked by a same-directory sibling `.rs` file.
    assert_eq!(
        ctx.resolve("src/scan/engine.rs", &rust_use("regex::Regex")),
        ResolvedImport::External("regex::Regex".to_string())
    );
    assert_eq!(
        ctx.resolve("src/scan/engine.rs", &rust_use("git::Repository")),
        ResolvedImport::External("git::Repository".to_string())
    );
    // Explicit `super::git` still resolves sibling cleanly.
    assert_eq!(
        ctx.resolve("src/scan/engine.rs", &rust_use("super::git::run")),
        ResolvedImport::Local(vec!["src/scan/git.rs".to_string()])
    );
    // Root `lib.rs` / `mod.rs` resolves its direct child module, while `::child` stays external.
    assert_eq!(
        ctx.resolve("src/lib.rs", &rust_use("child::Item")),
        ResolvedImport::Local(vec!["src/child.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/lib.rs", &rust_use("::child::Item")),
        ResolvedImport::External("::child::Item".to_string())
    );
    // Rust 2018 non-`mod.rs` submodule layout: `src/foo.rs` -> `src/foo/bar.rs` & `src/foo/baz/mod.rs`.
    assert_eq!(
        ctx.resolve("src/foo.rs", &rust_mod("bar")),
        ResolvedImport::Local(vec!["src/foo/bar.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/foo.rs", &rust_mod("baz")),
        ResolvedImport::Local(vec!["src/foo/baz/mod.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/foo.rs", &rust_use("self::bar::helper")),
        ResolvedImport::Local(vec!["src/foo/bar.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve("src/foo.rs", &rust_use("bar::helper")),
        ResolvedImport::Local(vec!["src/foo/bar.rs".to_string()])
    );
}

#[test]
fn resolves_python_submodule_qualified_imports_and_normalizes_externals() {
    let dir = TempDirGuard::new("resolve-python-submod");
    let known: HashSet<String> = [
        "pkg/__init__.py",
        "pkg/submod.py",
        "pkg/nested/__init__.py",
        "pkg/views.py",
        "pkg/foo/__init__.py",
        "pkg/foo/bar.py",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), known);
    let py_imp = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "import".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    // `from pkg import submod` -> `pkg.submod` hits `pkg/submod.py`.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp("pkg.submod")),
        ResolvedImport::Local(vec!["pkg/submod.py".to_string()])
    );
    // `from pkg import nested` -> `pkg.nested` hits `pkg/nested/__init__.py`.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp("pkg.nested")),
        ResolvedImport::Local(vec!["pkg/nested/__init__.py".to_string()])
    );
    // `from pkg import SomeClass` -> `pkg.SomeClass` falls back to `pkg/__init__.py`.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp("pkg.SomeClass")),
        ResolvedImport::Local(vec!["pkg/__init__.py".to_string()])
    );
    // `from .foo import bar` -> `.foo.bar` hits `pkg/foo/bar.py`; `.foo.SomeClass` falls back to `pkg/foo/__init__.py`.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp(".foo.bar")),
        ResolvedImport::Local(vec!["pkg/foo/bar.py".to_string()])
    );
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp(".foo.SomeClass")),
        ResolvedImport::Local(vec!["pkg/foo/__init__.py".to_string()])
    );
    // `from . import VERSION` falls back to `pkg/__init__.py`.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp(".VERSION")),
        ResolvedImport::Local(vec!["pkg/__init__.py".to_string()])
    );
    // External symbol-qualified imports normalize to top-level package name.
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp("typing.Optional")),
        ResolvedImport::External("typing".to_string())
    );
    assert_eq!(
        ctx.resolve("pkg/views.py", &py_imp("collections.defaultdict")),
        ResolvedImport::External("collections".to_string())
    );
}

#[tokio::test]
async fn dep_graph_resolves_js_ts_monorepo_workspaces_and_pnpm_workspace() {
    // 1. `package.json` workspaces (object form) + dist->src fallback + exports subpath.
    let npm_dir = TempDirGuard::new("resolve-js-workspaces-npm");
    npm_dir.write(
        "package.json",
        r#"{ "name": "mono", "workspaces": { "packages": ["packages/*", "apps/*"] } }"#,
    );
    npm_dir.write(
        "packages/shared/package.json",
        r#"{
  "name": "@org/shared",
  "main": "./dist/index.js",
  "exports": {
    ".": {
      "import": "./dist/index.mjs",
      "types": "./dist/index.d.ts"
    },
    "./utils": "./src/utils/index.ts",
    "./*": "./src/*.ts"
  }
}"#,
    );
    npm_dir.write(
        "packages/shared/src/index.ts",
        "export const VERSION = '1.0';\n",
    );
    npm_dir.write(
        "packages/shared/src/utils/index.ts",
        "export function fmt(x: number): string { return String(x); }\n",
    );
    npm_dir.write(
        "packages/shared/src/math.ts",
        "export function add(a: number, b: number): number { return a + b; }\n",
    );
    npm_dir.write("apps/web/package.json", r#"{ "name": "@org/web" }"#);
    npm_dir.write(
        "apps/web/src/main.ts",
        "\
import { VERSION } from '@org/shared';
import { fmt } from '@org/shared/utils';
import { add } from '@org/shared/math';
export const out = fmt(add(1, 2)) + VERSION;
",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({
            "paths": ["apps/web/src/main.ts"],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": false
        }),
        npm_dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    for expected in [
        "packages/shared/src/index.ts",
        "packages/shared/src/utils/index.ts",
        "packages/shared/src/math.ts",
    ] {
        assert!(
            out.text.contains(expected),
            "expected workspace target {expected:?} in:\n{}",
            out.text
        );
    }

    // 2. `pnpm-workspace.yaml` with `libs/**` and `!` exclusion.
    let pnpm_dir = TempDirGuard::new("resolve-js-workspaces-pnpm");
    pnpm_dir.write(
        "pnpm-workspace.yaml",
        "\
packages:
  - 'apps/*'
  - 'libs/**'
  - '!libs/ignored/**'
",
    );
    pnpm_dir.write(
        "libs/core/ui/package.json",
        r#"{ "name": "@acme/ui", "source": "./src/entry.ts" }"#,
    );
    pnpm_dir.write("libs/core/ui/src/entry.ts", "export const Button = 1;\n");
    pnpm_dir.write(
        "libs/ignored/old/package.json",
        r#"{ "name": "@acme/old", "main": "./src/index.ts" }"#,
    );
    pnpm_dir.write("libs/ignored/old/src/index.ts", "export const Old = 0;\n");
    pnpm_dir.write("apps/site/package.json", r#"{ "name": "@acme/site" }"#);
    pnpm_dir.write(
        "apps/site/src/app.ts",
        "import { Button } from '@acme/ui';\nimport { Old } from '@acme/old';\nexport const x = [Button, Old];\n",
    );
    let pnpm_out = run_dep_graph(
        json!({
            "paths": ["apps/site/src/app.ts"],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": false,
            "include_external": true
        }),
        pnpm_dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!pnpm_out.is_error, "unexpected error: {}", pnpm_out.text);
    assert!(
        pnpm_out.text.contains("libs/core/ui/src/entry.ts"),
        "expected pnpm libs/** workspace package resolved:\n{}",
        pnpm_out.text
    );
    assert!(
        !pnpm_out.text.contains("libs/ignored/old/src/index.ts")
            && pnpm_out.text.contains("External (1): @acme/old"),
        "expected `!libs/ignored/**` excluded package to remain external:\n{}",
        pnpm_out.text
    );

    // 3. `package.json` workspaces (array form) + reverse deps across packages.
    let arr_dir = TempDirGuard::new("resolve-js-workspaces-array");
    arr_dir.write(
        "package.json",
        r#"{ "name": "mono-arr", "workspaces": ["packages/*"] }"#,
    );
    arr_dir.write(
        "packages/core/package.json",
        r#"{ "name": "core-pkg", "main": "./dist/bundle.cjs" }"#,
    );
    arr_dir.write("packages/core/src/index.ts", "export const CORE = 1;\n");
    arr_dir.write("packages/cli/package.json", r#"{ "name": "cli-pkg" }"#);
    arr_dir.write(
        "packages/cli/src/run.ts",
        "import { CORE } from 'core-pkg';\nexport const v = CORE;\n",
    );
    let arr_rdeps = run_dep_graph(
        json!({
            "paths": ["packages/core/src/index.ts"],
            "direction": "rdeps",
            "depth": 1,
            "detect_cycles": false
        }),
        arr_dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!arr_rdeps.is_error, "unexpected error: {}", arr_rdeps.text);
    assert!(
        arr_rdeps.text.contains("packages/cli/src/run.ts"),
        "expected array-form workspace rdep across packages:\n{}",
        arr_rdeps.text
    );
}

#[test]
fn resolves_rust_qualified_path_imports_without_polluting_externals() {
    let dir = TempDirGuard::new("resolve-rust-path-kind");
    dir.write(
        "Cargo.toml",
        r#"[workspace]
members = [
    "crates/agyrs-core",
    "crates/agyrs-search",
]
"#,
    );
    dir.write(
        "crates/agyrs-core/Cargo.toml",
        "[package]\nname = \"agyrs-core\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "crates/agyrs-search/Cargo.toml",
        "[package]\nname = \"agyrs-search\"\nversion = \"0.1.0\"\n",
    );

    let known: HashSet<String> = [
        "crates/agyrs-core/src/lib.rs",
        "crates/agyrs-core/src/paths.rs",
        "crates/agyrs-search/src/lib.rs",
        "crates/agyrs-search/src/foo.rs",
        "crates/agyrs-search/src/error.rs",
        "crates/agyrs-search/src/scan/mod.rs",
        "crates/agyrs-search/src/scan/engine.rs",
        "crates/agyrs-search/src/scan/helper.rs",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), known);
    let rust_path = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "path".to_string(),
        line: 10,
        end_line: 10,
        is_reexport: false,
    };

    assert_eq!(
        ctx.resolve(
            "crates/agyrs-search/src/scan/engine.rs",
            &rust_path("agyrs_core::paths::rel_posix_under")
        ),
        ResolvedImport::Local(vec!["crates/agyrs-core/src/paths.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve(
            "crates/agyrs-search/src/scan/engine.rs",
            &rust_path("crate::foo::bar")
        ),
        ResolvedImport::Local(vec!["crates/agyrs-search/src/foo.rs".to_string()])
    );
    assert_eq!(
        ctx.resolve(
            "crates/agyrs-search/src/scan/engine.rs",
            &rust_path("super::helper::run")
        ),
        ResolvedImport::Local(vec!["crates/agyrs-search/src/scan/helper.rs".to_string()])
    );
    // Unresolved external/local/type paths must return empty Local instead of polluting External.
    assert_eq!(
        ctx.resolve(
            "crates/agyrs-search/src/scan/engine.rs",
            &rust_path("std::fs::read_to_string")
        ),
        ResolvedImport::Local(Vec::new())
    );
    assert_eq!(
        ctx.resolve(
            "crates/agyrs-search/src/scan/engine.rs",
            &rust_path("unknown_alias::call")
        ),
        ResolvedImport::Local(Vec::new())
    );
    assert_eq!(
        ctx.resolve("crates/agyrs-search/src/lib.rs", &rust_path("Error::new")),
        ResolvedImport::Local(Vec::new())
    );
}

#[tokio::test]
async fn dep_graph_resolves_subdirectory_and_multi_module_go_mod() {
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. Polyglot repository with `backend/go.mod` and NO root `go.mod`.
    let poly = TempDirGuard::new("dep-graph-polyglot-go-mod");
    poly.write("frontend/src/app.ts", "export const ok = true;\n");
    poly.write(
        "backend/go.mod",
        "module example.com/polyglot/backend\n\ngo 1.22\n",
    );
    poly.write(
        "backend/internal/auth/auth.go",
        "package auth\n\nfunc Check() bool { return true }\n",
    );
    poly.write(
        "backend/cmd/server/main.go",
        "\
package main

import \"example.com/polyglot/backend/internal/auth\"

func main() {
	_ = auth.Check()
}
",
    );

    let poly_out = run_dep_graph(
        json!({
            "paths": ["backend/cmd/server/main.go"],
            "direction": "deps",
            "include_external": true
        }),
        poly.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!poly_out.is_error, "unexpected error: {}", poly_out.text);
    assert!(
        poly_out
            .text
            .contains("Upstream (deps) (1): backend/internal/auth/auth.go"),
        "expected backend/go.mod internal import to resolve:\n{}",
        poly_out.text
    );
    assert!(
        poly_out.text.contains("External (0): (none)"),
        "backend/go.mod import must not fall back to External:\n{}",
        poly_out.text
    );

    // 2. Multi-module Go repository combining root `go.mod` + nested sibling `services/*/go.mod`.
    let multi = TempDirGuard::new("dep-graph-multi-go-mod");
    multi.write("go.mod", "module example.com/acme\n\ngo 1.22\n");
    multi.write(
        "pkg/shared/shared.go",
        "package shared\n\nfunc Tag() string { return \"ok\" }\n",
    );
    multi.write(
        "services/auth/go.mod",
        "module example.com/acme/auth\n\ngo 1.22\n",
    );
    multi.write(
        "services/auth/token/token.go",
        "package token\n\nfunc Issue() string { return \"tok\" }\n",
    );
    multi.write(
        "services/billing/go.mod",
        "module example.com/acme/billing\n\ngo 1.22\n",
    );
    multi.write(
        "services/billing/internal/calc/calc.go",
        "package calc\n\nfunc Sum() int { return 1 }\n",
    );
    multi.write(
        "services/billing/cmd/main.go",
        "\
package main

import (
	\"fmt\"
	\"example.com/acme/auth/token\"
	\"example.com/acme/billing/internal/calc\"
	\"example.com/acme/pkg/shared\"
)

func main() {
	fmt.Println(token.Issue(), calc.Sum(), shared.Tag())
}
",
    );

    let multi_out = run_dep_graph(
        json!({
            "paths": ["services/billing/cmd/main.go"],
            "direction": "deps",
            "include_external": true
        }),
        multi.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!multi_out.is_error, "unexpected error: {}", multi_out.text);
    for expected in [
        "pkg/shared/shared.go",
        "services/auth/token/token.go",
        "services/billing/internal/calc/calc.go",
        "External (1): fmt",
    ] {
        assert!(
            multi_out.text.contains(expected),
            "missing {expected:?} in multi-module Go dep_graph:\n{}",
            multi_out.text
        );
    }
}

#[test]
fn resolves_python_monorepo_subpackages_and_incremental_refresh() {
    let dir = TempDirGuard::new("resolve-python-monorepo");
    let base_files: Vec<String> = [
        "backend/pyproject.toml",
        "backend/app/__init__.py",
        "backend/app/main.py",
        "backend/app/utils.py",
        "services/pyproject.toml",
        "services/worker.py",
        "services/core/helper.py",
        "services/api/pyproject.toml",
        "services/api/src/api/__init__.py",
        "services/api/src/api/main.py",
        "services/api/src/api/models.py",
        "services/api/src/core/helper.py",
        "legacy/pkg_cfg/setup.cfg",
        "legacy/pkg_cfg/legacy_mod.py",
        "legacy/pkg_cfg/entry.py",
        "tools/cli/setup.py",
        "tools/cli/src/cli/run.py",
        "tools/cli/src/cli/entry.py",
        "shared/config.py",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ctx = ImportResolver::build(dir.path(), base_files.iter().cloned().collect());
    let py_imp = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "import".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    // Flat subpackage (`backend/pyproject.toml`)
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("app.utils")),
        ResolvedImport::Local(vec!["backend/app/utils.py".to_string()])
    );
    // `src/`-layout subpackage (`services/api/pyproject.toml`)
    assert_eq!(
        ctx.resolve("services/api/src/api/main.py", &py_imp("api.models")),
        ResolvedImport::Local(vec!["services/api/src/api/models.py".to_string()])
    );
    // `setup.cfg` and `setup.py` subpackage root discovery
    assert_eq!(
        ctx.resolve("legacy/pkg_cfg/entry.py", &py_imp("legacy_mod")),
        ResolvedImport::Local(vec!["legacy/pkg_cfg/legacy_mod.py".to_string()])
    );
    assert_eq!(
        ctx.resolve("tools/cli/src/cli/entry.py", &py_imp("cli.run")),
        ResolvedImport::Local(vec!["tools/cli/src/cli/run.py".to_string()])
    );
    // Longest-prefix enclosing package wins over ancestor package (`services/api` vs `services`).
    assert_eq!(
        ctx.resolve("services/api/src/api/main.py", &py_imp("core.helper")),
        ResolvedImport::Local(vec!["services/api/src/core/helper.py".to_string()])
    );
    assert_eq!(
        ctx.resolve("services/worker.py", &py_imp("core.helper")),
        ResolvedImport::Local(vec!["services/core/helper.py".to_string()])
    );
    // Sibling cross-subpackage and repo-root imports
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("api.models")),
        ResolvedImport::Local(vec!["services/api/src/api/models.py".to_string()])
    );
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("shared.config")),
        ResolvedImport::Local(vec!["shared/config.py".to_string()])
    );
    // External stdlib / third-party fallback
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("typing.Optional")),
        ResolvedImport::External("typing".to_string())
    );
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("fastapi.FastAPI")),
        ResolvedImport::External("fastapi".to_string())
    );

    // `with_updated_known_files` refreshes Python roots purely from `known_files`.
    assert_eq!(
        ctx.resolve("backend/app/main.py", &py_imp("billing.tax")),
        ResolvedImport::External("billing".to_string())
    );
    let mut added_files: HashSet<String> = base_files.iter().cloned().collect();
    added_files.insert("services/billing/pyproject.toml".to_string());
    added_files.insert("services/billing/billing/tax.py".to_string());
    let refreshed = ctx.with_updated_known_files(added_files);
    assert_eq!(
        refreshed.resolve("backend/app/main.py", &py_imp("billing.tax")),
        ResolvedImport::Local(vec!["services/billing/billing/tax.py".to_string()])
    );

    let mut removed_manifest: HashSet<String> = base_files.into_iter().collect();
    removed_manifest.insert("services/billing/billing/tax.py".to_string());
    let after_removal = refreshed.with_updated_known_files(removed_manifest);
    assert_eq!(
        after_removal.resolve("backend/app/main.py", &py_imp("billing.tax")),
        ResolvedImport::External("billing".to_string())
    );
}

#[tokio::test]
async fn dep_graph_discovers_python_monorepo_subpackages_end_to_end() {
    use agyrs_core::workspace::WorkspaceEngine;

    let dir = TempDirGuard::new("dep-graph-python-monorepo");
    dir.write("backend/pyproject.toml", "[project]\nname = \"backend\"\n");
    dir.write("backend/app/__init__.py", "");
    dir.write(
        "backend/app/utils.py",
        "def fmt(s: str) -> str:\n    return s\n",
    );
    dir.write(
        "backend/app/main.py",
        "import typing\nimport app.utils\nfrom api.models import User\n",
    );
    dir.write("services/api/pyproject.toml", "[project]\nname = \"api\"\n");
    dir.write("services/api/src/api/__init__.py", "");
    dir.write("services/api/src/api/models.py", "class User:\n    pass\n");
    dir.write(
        "services/api/src/api/main.py",
        "from api.models import User\n",
    );

    static ENGINE: std::sync::OnceLock<WorkspaceEngine> = std::sync::OnceLock::new();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);

    for (label, cfg) in [
        ("uncached", ToolRuntimeConfig::default()),
        (
            "cached",
            ToolRuntimeConfig {
                workspace_engine: Some(engine),
                ..ToolRuntimeConfig::default()
            },
        ),
    ] {
        let out = run_dep_graph(
            json!({
                "paths": ["backend/app/main.py", "services/api/src/api/main.py"],
                "direction": "both",
                "include_external": true
            }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!out.is_error, "{label} unexpected error: {}", out.text);
        for expected in [
            "backend/app/utils.py",
            "services/api/src/api/models.py",
            "External (1): typing",
        ] {
            assert!(
                out.text.contains(expected),
                "{label}: missing {expected:?} in Python monorepo dep_graph:\n{}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn dep_graph_resolves_rust_inline_mod_prefixes_and_path_attributes() {
    let dir = TempDirGuard::new("dep-graph-rust-inline-mod");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"inline-demo\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "src/lib.rs",
        "\
mod outer {
    pub mod inner;
    pub mod deep {
        pub mod leaf;
    }
}
#[path = \"custom_dir\"]
mod aliased {
    pub mod child;
}
#[path = \"alt/platform.rs\"]
mod plat;
",
    );
    dir.write("src/outer/inner.rs", "pub fn f() -> u32 { 1 }\n");
    dir.write("src/outer/deep/leaf/mod.rs", "pub fn g() -> u32 { 2 }\n");
    dir.write("src/custom_dir/child.rs", "pub fn h() -> u32 { 3 }\n");
    dir.write("src/alt/platform.rs", "pub fn p() -> u32 { 4 }\n");
    dir.write("src/foo.rs", "mod nested {\n    pub mod sub;\n}\n");
    dir.write("src/foo/nested/sub.rs", "pub fn s() -> u32 { 5 }\n");

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let lib_out = run_dep_graph(
        json!({
            "paths": ["src/lib.rs"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!lib_out.is_error, "unexpected error: {}", lib_out.text);
    for expected in [
        "src/outer/inner.rs",
        "src/outer/deep/leaf/mod.rs",
        "src/custom_dir/child.rs",
        "src/alt/platform.rs",
        "External (0): (none)",
    ] {
        assert!(
            lib_out.text.contains(expected),
            "missing {expected:?} in inline-mod dep_graph:\n{}",
            lib_out.text
        );
    }

    let foo_out = run_dep_graph(
        json!({
            "paths": ["src/foo.rs"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!foo_out.is_error, "unexpected error: {}", foo_out.text);
    assert!(
        foo_out.text.contains("src/foo/nested/sub.rs")
            && foo_out.text.contains("External (0): (none)"),
        "expected non-root file inline mod to resolve under src/foo/nested/sub.rs:\n{}",
        foo_out.text
    );

    // Unresolved `outer/missing` must NOT falsely fall back to `src/outer.rs`.
    let known: HashSet<String> = ["src/lib.rs", "src/outer.rs"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let resolver = ImportResolver::build(dir.path(), known);
    assert_eq!(
        resolver.resolve(
            "src/lib.rs",
            &ImportedModule {
                alias: None,
                specifier: "outer/missing".to_string(),
                kind: "mod".to_string(),
                line: 2,
                end_line: 2,
                is_reexport: false,
            },
        ),
        ResolvedImport::External("outer/missing".to_string())
    );
}

#[test]
fn root_tsconfig_base_url_dot_resolves_bare_imports_without_paths() {
    let imp = |spec: &str| ImportedModule {
        alias: None,
        specifier: spec.to_string(),
        kind: "import".to_string(),
        line: 1,
        end_line: 1,
        is_reexport: false,
    };

    // 1. Root tsconfig.json with `"baseUrl": "."` and NO `"paths"` resolves root-relative bare imports.
    let ts_dir = TempDirGuard::new("resolve-root-baseurl-dot");
    ts_dir.write(
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": "." } }"#,
    );
    let known: HashSet<String> = [
        "src/app.ts",
        "src/db.ts",
        "components/Button.tsx",
        "packages/app/src/page.ts",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let ts_ctx = ImportResolver::build(ts_dir.path(), known.clone());
    assert_eq!(
        ts_ctx.resolve("src/app.ts", &imp("src/db")),
        ResolvedImport::Local(vec!["src/db.ts".to_string()])
    );
    assert_eq!(
        ts_ctx.resolve("packages/app/src/page.ts", &imp("components/Button")),
        ResolvedImport::Local(vec!["components/Button.tsx".to_string()])
    );
    assert_eq!(
        ts_ctx.resolve("src/app.ts", &imp("react")),
        ResolvedImport::External("react".to_string())
    );

    // 2. Root jsconfig.json with `"baseUrl": "./"` and subpackage extending a root base config.
    let js_dir = TempDirGuard::new("resolve-root-jsconfig-extends");
    js_dir.write(
        "jsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": "./" } }"#,
    );
    js_dir.write(
        "tsconfig.base.json",
        r#"{ "compilerOptions": { "baseUrl": "." } }"#,
    );
    js_dir.write(
        "packages/app/tsconfig.json",
        r#"{ "extends": "../../tsconfig.base.json" }"#,
    );
    let js_ctx = ImportResolver::build(js_dir.path(), known.clone());
    assert_eq!(
        js_ctx.resolve("packages/app/src/page.ts", &imp("src/db")),
        ResolvedImport::Local(vec!["src/db.ts".to_string()])
    );
    assert_eq!(
        js_ctx.resolve("src/app.ts", &imp("lodash")),
        ResolvedImport::External("lodash".to_string())
    );

    // 3. Literal empty `"baseUrl": ""` must STILL be ignored.
    let empty_dir = TempDirGuard::new("resolve-root-baseurl-empty");
    empty_dir.write(
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": "" } }"#,
    );
    let empty_ctx = ImportResolver::build(empty_dir.path(), known);
    assert_eq!(
        empty_ctx.resolve("src/app.ts", &imp("src/db")),
        ResolvedImport::External("src/db".to_string())
    );
}
