use super::TempDirGuard;
use crate::dep_graph::MAX_DEP_GRAPH_PATHS;
use crate::dep_graph::graph::tarjan_scc;
use crate::{
    DepDirection, DepGraphRequest, MAX_DEP_GRAPH_DEPTH, run_dep_graph, run_dep_graph_request,
};
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

#[test]
fn tarjan_scc_identifies_cycles_and_singletons() {
    // 0 -> 1 -> 2 -> 0 (cycle), 2 -> 3 (acyclic tail), 4 -> 4 (self-loop)
    let adj = vec![vec![1], vec![2], vec![0, 3], vec![], vec![4]];
    let mut sccs = tarjan_scc(5, &adj);
    for c in &mut sccs {
        c.sort_unstable();
    }
    sccs.sort();
    assert_eq!(sccs, vec![vec![0, 1, 2], vec![3], vec![4]]);
}

#[tokio::test]
async fn dep_graph_recovers_cargo_dependents_and_tests_after_manifest_unlock() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TempDirGuard::new("dep-cargo-unlock");
    dir.write("Cargo.toml", "[workspace]\nmembers = ['api', 'client']\n");
    dir.write(
        "api/Cargo.toml",
        "[package]\nname='my-api'\nversion='0.1.0'\nedition='2021'\n",
    );
    dir.write(
        "api/src/lib.rs",
        "pub fn answer() -> u8 { 41 }\n#[test] fn positive() { assert!(answer() > 0); }\n",
    );
    dir.write(
        "client/Cargo.toml",
        "[package]\nname='client'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmy-api={path='../api'}\n",
    );
    dir.write(
        "client/src/lib.rs",
        "use my_api::answer;\npub fn value() -> u8 { answer() }\n",
    );
    dir.write(
        "client/tests/contract.rs",
        "use my_api::answer;\n#[test] fn contract() { assert_eq!(answer(), 42); }\n",
    );

    let config = ToolRuntimeConfig {
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..Default::default()
    };
    let graph = |cfg| {
        run_dep_graph(
            json!({"paths": ["api/src/lib.rs"], "direction": "rdeps"}),
            dir.path(),
            cfg,
            Arc::new(TreeSitterAstAnalyzer),
        )
    };
    // The metadata probe still succeeds while a reader is denied the file contents.
    let lock = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(dir.path().join("api/Cargo.toml"))
        .unwrap();
    let locked = graph(config).await;
    drop(lock);

    let cold = graph(ToolRuntimeConfig::default()).await;
    assert!(
        cold.text
            .contains("Downstream (rdeps) (2): client/src/lib.rs, client/tests/contract.rs"),
        "{}",
        cold.text
    );
    let warm = graph(config).await;
    let checks = crate::run_affected_tests(
        vec!["api/src/lib.rs".into()],
        None,
        dir.path(),
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert_eq!(warm.text, cold.text, "{}", checks.text);
    assert!(
        checks.text.contains("cargo test -p my-api --lib"),
        "{}",
        checks.text
    );
    assert!(
        checks.text.contains("cargo test -p client --test contract"),
        "{}",
        checks.text
    );
    assert_eq!(locked.structured_content.unwrap()["scan_complete"], false);
}

#[tokio::test]
async fn dep_graph_recovers_go_and_js_workspaces_after_manifest_unlock() {
    use std::os::windows::fs::OpenOptionsExt;

    for manifest in [
        "go.mod",
        "package.json",
        "ui/package.json",
        "pnpm-workspace.yaml",
    ] {
        let dir = TempDirGuard::new("dep-workspace-unlock");
        if manifest == "pnpm-workspace.yaml" {
            dir.write("pnpm-workspace.yaml", "packages:\n  - ui\n");
        } else {
            dir.write("package.json", r#"{"workspaces":["ui"]}"#);
        }
        dir.write("ui/package.json", r#"{"name":"@app/ui","main":"index.js"}"#);
        dir.write("ui/index.js", "export const value = 1;\n");
        dir.write("main.js", "import { value } from '@app/ui';\n");
        dir.write("go.mod", "module example.com/demo\n");
        dir.write("model/item.go", "package model\n");
        dir.write(
            "main.go",
            "package main\nimport _ \"example.com/demo/model\"\n",
        );
        let graph = || {
            run_dep_graph(
                json!({"paths": ["main.go", "main.js"], "direction": "deps"}),
                dir.path(),
                ToolRuntimeConfig {
                    workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                    ..Default::default()
                },
                Arc::new(TreeSitterAstAnalyzer),
            )
        };
        let lock = std::fs::File::options()
            .read(true)
            .share_mode(0)
            .open(dir.path().join(manifest))
            .unwrap();
        let locked = graph().await;
        drop(lock);
        let warm = graph().await;
        assert!(
            warm.text.contains("ui/index.js") && warm.text.contains("model/item.go"),
            "{manifest}\n{}",
            warm.text
        );
        assert_eq!(locked.structured_content.unwrap()["scan_complete"], false);
        assert_eq!(warm.structured_content.unwrap()["scan_complete"], true);
    }
}

#[tokio::test]
async fn dep_graph_resolves_same_alias_from_last_tsconfig_parent_or_local_override() {
    let dir = TempDirGuard::new("dep-ts-parent-precedence");
    for name in ["left", "right"] {
        dir.write(
            &format!("{name}/parent.json"),
            r#"{"compilerOptions":{"paths":{"@app/*":["./*"]}}}"#,
        );
        dir.write(&format!("{name}/item.ts"), "export const value = 1;\n");
    }
    dir.write("local/item.ts", "export const value = 2;\n");
    dir.write("main.ts", "import { value } from '@app/item';\n");
    let config = ToolRuntimeConfig {
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..Default::default()
    };
    for (left, right, local, expected) in [
        ("left", "right", None, "Upstream (deps) (1): right/item.ts"),
        ("right", "left", None, "Upstream (deps) (1): left/item.ts"),
        (
            "left",
            "right",
            Some("local"),
            "Upstream (deps) (1): local/item.ts",
        ),
        ("left", "right", Some("missing"), "External (1): @app/item"),
    ] {
        let mut tsconfig = json!({
            "extends": [format!("./{left}/parent.json"), format!("./{right}/parent.json")]
        });
        if let Some(local) = local {
            tsconfig["compilerOptions"] = json!({"paths": {"@app/*": [format!("./{local}/*")]}});
        }
        dir.write("tsconfig.json", &tsconfig.to_string());
        let out = run_dep_graph(
            json!({"paths": ["main.ts"], "direction": "deps", "include_external": true}),
            dir.path(),
            config,
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(out.text.contains(expected), "{tsconfig}\n{}", out.text);
    }
}

#[tokio::test]
async fn dep_graph_replaces_the_whole_paths_table_and_uses_the_final_base_url() {
    let dir = TempDirGuard::new("dep-ts-paths-replacement");
    dir.write(
        "frontend.json",
        r#"{"compilerOptions":{"paths":{"@app/item":["./frontend/item.ts"],"@old/*":["./frontend/*"]}}}"#,
    );
    dir.write(
        "backend/paths.json",
        r#"{"compilerOptions":{"paths":{"@app/*":["./*"]}}}"#,
    );
    for folder in ["frontend", "backend", "local"] {
        dir.write(&format!("{folder}/item.ts"), "export const value = 1;\n");
    }
    dir.write("main.ts", "import '@app/item';\nimport '@old/item';\n");
    for (options, expected, external) in [
        (json!({}), "(1): backend/item.ts", "(1): @old/item"),
        (
            json!({"baseUrl": "./local"}),
            "(1): local/item.ts",
            "(1): @old/item",
        ),
        (
            json!({"paths": {}}),
            "(0): (none)",
            "(2): @app/item, @old/item",
        ),
        (
            json!({"paths": null}),
            "(0): (none)",
            "(2): @app/item, @old/item",
        ),
        (
            json!({"paths": {"@app/item": ["./missing.ts"], "@app/*": ["./frontend/*"]}}),
            "(0): (none)",
            "(2): @app/item, @old/item",
        ),
    ] {
        dir.write(
            "tsconfig.json",
            &json!({
                "extends": ["./frontend.json", "./backend/paths.json"],
                "compilerOptions": options
            })
            .to_string(),
        );
        let out = run_dep_graph(
            json!({"paths": ["main.ts"], "direction": "deps", "include_external": true}),
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.text.contains(&format!("Upstream (deps) {expected}"))
                && out.text.contains(&format!("External {external}")),
            "{options}\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn dep_graph_keeps_paths_for_indirect_imports_outside_the_root_file_list() {
    let dir = TempDirGuard::new("dep-ts-indirect");
    dir.write("src/main.ts", "import './worker';\n");
    dir.write("src/unused.ts", "import '@app/item';\n");
    dir.write("frontend.ts", "export {};\n");
    dir.write("frontend/item.ts", "export const item = 2;\n");
    dir.write("src/worker.ts", "import '@app/item';\n");
    dir.write("lib/item.ts", "export const item = 1;\n");
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    let backend =
        json!({"files": ["src/main.ts"], "compilerOptions": {"paths": {"@app/*": ["./lib/*"]}}});
    dir.write("back.json", &backend.to_string());
    dir.write(
        "front.json",
        r#"{"files":["frontend.ts"],"compilerOptions":{"paths":{"@app/*":["./frontend/*"]}}}"#,
    );
    for config in [
        backend,
        json!({"include": ["src/main.ts"], "compilerOptions": {"paths": {"@app/*": ["./lib/*"]}}}),
        json!({"files": [], "references": [{"path":"./front.json"}, {"path":"./back.json"}]}),
    ] {
        dir.write("tsconfig.json", &config.to_string());
        for workspace_engine in [None, Some(engine)] {
            for (start, direction, destination) in [
                ("src/main.ts", "deps", "lib/item.ts"),
                ("lib/item.ts", "rdeps", "src/main.ts"),
            ] {
                let graph = run_dep_graph(
                    json!({"paths": [start], "direction": direction, "depth": 3}),
                    dir.path(),
                    ToolRuntimeConfig {
                        workspace_engine,
                        ..Default::default()
                    },
                    Arc::new(TreeSitterAstAnalyzer),
                )
                .await;
                assert!(
                    graph.text.contains(&format!("[d2] {destination}"))
                        && !graph.text.contains("unused.ts")
                        && !graph.text.contains("frontend/item.ts"),
                    "{config}\n{}",
                    graph.text
                );
            }
        }
    }
}

#[tokio::test]
async fn dep_graph_preserves_each_project_through_shared_indirect_modules() {
    let dir = TempDirGuard::new("dep-ts-shared");
    dir.write(
        "tsconfig.json",
        r#"{"files":[],"references":[{"path":"./front.json"},{"path":"./back.json"}]}"#,
    );
    for name in ["front", "back"] {
        dir.write(&format!("{name}.ts"), "import './shared';\n");
        dir.write(&format!("{name}/item.ts"), "export {};\n");
    }
    dir.write("shared.ts", "import './worker';\n");
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for (prefix, include) in [
        ("@app", json!([])),
        (".lib", json!(["shared.ts"])),
        ("/lib", json!(["shared.ts", "worker.ts"])),
    ] {
        for name in ["front", "back"] {
            dir.write(
                &format!("{name}.json"),
                &json!({
                    "files": [format!("{name}.ts")],
                    "include": include,
                    "compilerOptions": {"paths": {(format!("{prefix}/*")): [format!("./{name}/*")]}}
                })
                .to_string(),
            );
        }
        dir.write("worker.ts", &format!("import '{prefix}/item';\n"));
        for workspace_engine in [None, Some(engine)] {
            for (project, other) in [("back", "front"), ("front", "back")] {
                let entry = format!("{project}.ts");
                let item = format!("{project}/item.ts");
                for (start, direction, target) in [
                    (&entry, "deps", &item),
                    (&item, "rdeps", &entry),
                    (&entry, "both", &item),
                ] {
                    let graph = run_dep_graph(
                        json!({"paths": [start], "direction": direction, "depth": 3}),
                        dir.path(),
                        ToolRuntimeConfig {
                            workspace_engine,
                            ..Default::default()
                        },
                        Arc::new(TreeSitterAstAnalyzer),
                    )
                    .await;
                    assert!(
                        graph.text.contains(&format!("[d3] {target}"))
                            && !graph.text.contains(other),
                        "{prefix}: {}",
                        graph.text
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn dep_graph_cycles_require_compatible_project_edges() {
    let dir = TempDirGuard::new("dep-ts-cycles");
    dir.write(
        "tsconfig.json",
        r#"{"files":[],"references":[{"path":"./front.json"},{"path":"./back.json"}]}"#,
    );
    for name in ["front", "back"] {
        dir.write(&format!("{name}.ts"), "import './a'; import './b';\n");
    }
    dir.write("a.ts", "import '@nextA';\n");
    dir.write("b.ts", "import '@nextB';\n");
    dir.write("end.ts", "export {};\n");
    let config = |entry: &str, a: &str, b: &str| {
        json!({"files": [entry], "compilerOptions": {"paths": {"@nextA": [a], "@nextB": [b]}}})
            .to_string()
    };
    dir.write("back.json", &config("back.ts", "./end.ts", "./a.ts"));
    for (target, cycles) in [("./end.ts", 0), ("./a.ts", 1)] {
        dir.write("front.json", &config("front.ts", "./b.ts", target));
        for (paths, expected) in [
            (json!(["front.ts"]), cycles),
            (json!(["back.ts"]), 0),
            (json!(["front.ts", "back.ts"]), cycles),
        ] {
            let result = run_dep_graph(
                json!({"paths": paths, "direction":"deps", "depth":3, "detect_cycles":true}),
                dir.path(),
                ToolRuntimeConfig::default(),
                Arc::new(TreeSitterAstAnalyzer),
            )
            .await;
            assert!(
                result.text.contains(&format!("| Cycles: {expected}")),
                "{}",
                result.text
            );
        }
    }
}

#[tokio::test]
async fn dep_graph_scopes_same_dir_tsconfig_references_by_source() {
    let dir = TempDirGuard::new("dep-ts-project-files");
    dir.write(
        "tsconfig.json",
        r#"{
            "files": [],
            "references": [{"path": "./frontend.json"}, {"path": "./backend.json"}],
            "compilerOptions": {"paths": {"@app/*": ["./frontend/*"]}}
        }"#,
    );
    dir.write(
        "frontend.json",
        r#"{
            "include": ["src/**/*.ts"],
            "exclude": ["src/backend", "src/entry.ts"],
            "compilerOptions": {"paths": {"@app/item": ["./frontend/item.ts"]}}
        }"#,
    );
    dir.write(
        "configs/backend.json",
        r#"{
            "include": ["../src/backend/**/*.ts"],
            "files": ["../src/entry.ts"],
            "exclude": ["../src/entry.ts"]
        }"#,
    );
    dir.write(
        "backend.json",
        r#"{
            "extends": "./configs/backend.json",
            "compilerOptions": {"paths": {"@app/*": ["./backend/*"]}}
        }"#,
    );
    dir.write("frontend/item.ts", "export const value = 1;\n");
    dir.write("backend/item.ts", "export const value = 2;\n");
    let cases = [
        ("src/frontend/main.ts", "(1): frontend/item.ts"),
        ("src/backend/main.ts", "(1): backend/item.ts"),
        // A direct files entry is independent of include and exclude.
        ("src/entry.ts", "(1): backend/item.ts"),
        ("other.ts", "(0): (none)"),
    ];
    for (source, _) in cases {
        dir.write(source, "import '@app/item';\n");
    }
    let graph = |source: &str| {
        run_dep_graph(
            json!({"paths": [source], "direction": "deps"}),
            dir.path(),
            ToolRuntimeConfig {
                workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                ..Default::default()
            },
            Arc::new(TreeSitterAstAnalyzer),
        )
    };
    for (source, expected) in cases {
        let out = graph(source).await;
        assert!(
            out.text.contains(&format!("Upstream (deps) {expected}")),
            "{source}\n{}",
            out.text
        );
    }

    // Changing only a nonstandard base config must refresh project membership.
    dir.write("configs/backend.json", r#"{"include":["../other.ts"]}"#);
    let moved = graph("other.ts").await;
    assert!(
        moved.text.contains("Upstream (deps) (1): backend/item.ts"),
        "{}",
        moved.text
    );
}

#[tokio::test]
async fn dep_graph_selects_tsconfig_after_inherited_filters_and_js_defaults() {
    let dir = TempDirGuard::new("dep-ts-source-filters");
    dir.write(
        "tsconfig.json",
        r#"{"files":[],"references":[{"path":"./frontend.json"},{"path":"./backend.json"}]}"#,
    );
    dir.write(
        "backend.json",
        r#"{
            "include": ["src/backend"],
            "compilerOptions": {"allowJs": true, "paths": {"@app/*": ["./backend/*"]}}
        }"#,
    );
    dir.write("frontend/item.ts", "export const value = 1;\n");
    dir.write("backend/item.ts", "export const value = 2;\n");
    dir.write("src/backend/main.ts", "import '@app/item';\n");
    dir.write("src/backend/entry.js", "import '@app/item';\n");
    dir.write("src/other.ts", "export {};\n");
    let output = json!({"include": ["../src"], "compilerOptions": {"outDir": "../src/backend"}});
    let src = json!({"include": ["../src"]});
    for (base, mut child, file, project) in [
        (output.clone(), json!({}), "main.ts", "backend"),
        (
            output.clone(),
            json!({"exclude": []}),
            "main.ts",
            "frontend",
        ),
        (
            output,
            json!({"compilerOptions": {"outDir": "./dist"}}),
            "main.ts",
            "frontend",
        ),
        (
            json!({"include": ["../src"], "compilerOptions": {"declarationDir": "../src/backend"}}),
            json!({}),
            "main.ts",
            "backend",
        ),
        (
            src.clone(),
            json!({"include": null, "files": ["src/other.ts"]}),
            "main.ts",
            "backend",
        ),
        (
            json!({"files": ["../src/backend/main.ts"]}),
            json!({"files": null, "include": ["src/other.ts"]}),
            "main.ts",
            "backend",
        ),
        (
            json!({"exclude": ["../src/backend"]}),
            json!({"exclude": null, "include": ["src"]}),
            "main.ts",
            "frontend",
        ),
        (src.clone(), json!({}), "entry.js", "backend"),
        (
            src.clone(),
            json!({"compilerOptions": {"allowJs": false, "checkJs": true}}),
            "entry.js",
            "backend",
        ),
        (
            src.clone(),
            json!({"files": ["src/backend/entry.js"], "exclude": ["src/backend"]}),
            "entry.js",
            "frontend",
        ),
        (
            src,
            json!({"compilerOptions": {"checkJs": true}}),
            "entry.js",
            "frontend",
        ),
    ] {
        dir.write("configs/base.json", &base.to_string());
        child["extends"] = json!("./configs/base.json");
        child["compilerOptions"]["paths"] = json!({"@app/*": ["./frontend/*"]});
        dir.write("frontend.json", &child.to_string());
        let out = run_dep_graph(
            json!({"paths": [format!("src/backend/{file}")], "direction": "deps"}),
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.text
                .contains(&format!("Upstream (deps) (1): {project}/item.ts")),
            "{base} {child} {file}\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn dep_graph_does_not_retry_a_shadowed_alias_from_an_indexed_parent() {
    let dir = TempDirGuard::new("dep-ts-indexed-parent");
    dir.write("old/item.ts", "export const value = 1;\n");
    dir.write("old/util.ts", "export const util = 2;\n");
    dir.write(
        "pkg/tsconfig.json",
        r#"{"extends":"../tsconfig.json","compilerOptions":{"paths":{"@app/*":["./missing/*"]}}}"#,
    );
    dir.write(
        "pkg/main.ts",
        "import '@app/item';\nimport '@shared/util';\n",
    );
    let mut root = json!({
        "compilerOptions": {"paths": {"@app/*": ["./old/*"], "@shared/*": ["./old/*"]}}
    });
    for referenced in [false, true] {
        if referenced {
            root["references"] = json!([{"path": "./pkg"}]);
        }
        dir.write("tsconfig.json", &root.to_string());
        let out = run_dep_graph(
            json!({"paths": ["pkg/main.ts"], "direction": "deps", "include_external": true}),
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            out.text.contains("External (2): @app/item, @shared/util")
                && out.text.contains("Upstream (deps) (0): (none)"),
            "{root}\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn dep_graph_recovers_tsconfig_and_extends_after_manifest_unlock() {
    use crate::dep_graph::cache::CachedRepoDepGraph;
    use std::os::windows::fs::OpenOptionsExt;

    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for locked_file in ["tsconfig.json", "tsconfig.base.json"] {
        let dir = TempDirGuard::new("dep-tsconfig-unlock");
        dir.write(
            "tsconfig.base.json",
            r#"{"compilerOptions":{"paths":{"@shared/*":["./shared/*"],"@app/*":["./src/*"]}}}"#,
        );
        dir.write("tsconfig.json", r#"{"extends":"./tsconfig.base.json"}"#);
        dir.write("shared/util.ts", "export const util = 1;\n");
        dir.write("src/item.ts", "export const item = 2;\n");
        dir.write(
            "src/main.ts",
            "import { item } from '@app/item';\nimport { util } from '@shared/util';\nexport const total = item + util;\n",
        );

        let cached_cfg = ToolRuntimeConfig {
            workspace_engine: Some(engine),
            ..Default::default()
        };
        let graph = |cfg| {
            run_dep_graph(
                json!({"paths": ["src/main.ts"], "direction": "deps", "include_external": true}),
                dir.path(),
                cfg,
                Arc::new(TreeSitterAstAnalyzer),
            )
        };

        let lock = std::fs::File::options()
            .read(true)
            .share_mode(0)
            .open(dir.path().join(locked_file))
            .unwrap();
        let locked = graph(cached_cfg).await;
        let repo = engine.get_or_create_repo(dir.path());
        let (cat_gen, man_gen) = {
            let st = repo.read_state();
            (st.catalog_generation, st.manifest_generation)
        };
        let cache_ext = repo.dep_graph_extension(CachedRepoDepGraph::new);
        assert!(
            cache_ext
                .cached_resolver_if_fresh(cat_gen, man_gen)
                .is_none(),
            "{locked_file}: locked tsconfig must not publish a cached resolver"
        );
        drop(lock);

        let cold = graph(ToolRuntimeConfig::default()).await;
        let warm = graph(cached_cfg).await;
        assert!(!locked.is_error, "{locked_file}\n{}", locked.text);
        assert_eq!(
            locked.structured_content.unwrap()["scan_complete"],
            false,
            "{locked_file}\n{}",
            locked.text
        );
        assert!(
            warm.text
                .contains("Upstream (deps) (2): shared/util.ts, src/item.ts")
                && warm.text.contains("External (0): (none)"),
            "{locked_file}\n{}",
            warm.text
        );
        assert_eq!(warm.text, cold.text, "{locked_file}");
        assert_eq!(
            warm.structured_content.unwrap()["scan_complete"],
            true,
            "{locked_file}\n{}",
            warm.text
        );
    }
}

#[tokio::test]
async fn dep_graph_applies_same_dir_referenced_tsconfig_overrides_over_extended_parent() {
    let dir = TempDirGuard::new("dep-ts-same-dir-override");
    dir.write(
        "tsconfig.json",
        r#"{
  "references": [{ "path": "./tsconfig.app.json" }],
  "compilerOptions": {
    "paths": {
      "@app/*": ["./old/*"],
      "@shared/*": ["./shared/*"]
    }
  }
}"#,
    );
    dir.write("old/item.ts", "export const item = 1;\n");
    dir.write("new/item.ts", "export const item = 2;\n");
    dir.write("shared/util.ts", "export const util = 3;\n");
    dir.write(
        "src/main.ts",
        "import '@app/item';\nimport '@shared/util';\n",
    );

    let config = ToolRuntimeConfig {
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..Default::default()
    };

    for (target, expected_upstream, expected_external) in [
        (
            "./new/*",
            "Upstream (deps) (1): new/item.ts",
            "External (1): @shared/util",
        ),
        (
            "./missing/*",
            "Upstream (deps) (0): (none)",
            "External (2): @app/item, @shared/util",
        ),
    ] {
        dir.write(
            "tsconfig.app.json",
            &json!({
                "extends": "./tsconfig.json",
                "compilerOptions": {
                    "paths": {
                        "@app/*": [target]
                    }
                }
            })
            .to_string(),
        );
        let out = run_dep_graph(
            json!({"paths": ["src/main.ts"], "direction": "deps", "include_external": true}),
            dir.path(),
            config,
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{target}\n{}", out.text);
        assert!(
            out.text.contains(expected_upstream)
                && out.text.contains(expected_external)
                && !out.text.contains("old/item.ts"),
            "{target}\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn dep_graph_prefers_referenced_tsconfig_files_over_another_projects_include() {
    let dir = TempDirGuard::new("dep-ts-files-over-include");
    dir.write(
        "tsconfig.json",
        r#"{
  "files": [],
  "references": [
    { "path": "./tsconfig.files.json" },
    { "path": "./tsconfig.include.json" }
  ]
}"#,
    );
    dir.write(
        "tsconfig.files.json",
        r#"{
  "files": ["src/main.ts"],
  "compilerOptions": { "paths": { "@item": ["./files/item.ts"] } }
}"#,
    );
    dir.write(
        "tsconfig.include.json",
        r#"{
  "include": ["src/**/*.ts"],
  "compilerOptions": { "paths": { "@item": ["./include/item.ts"] } }
}"#,
    );
    dir.write("src/main.ts", "import '@item';\n");
    dir.write("files/item.ts", "export const fromFiles = 1;\n");
    dir.write("include/item.ts", "export const fromInclude = 2;\n");

    let out = run_dep_graph(
        json!({
            "paths": ["src/main.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Upstream (deps) (1): files/item.ts")
            && !out.text.contains("include/item.ts")
            && !out.text.contains("@item"),
        "explicit files must own the source over another referenced project's include:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_ignores_jsconfig_in_same_dir_as_tsconfig() {
    let dir = TempDirGuard::new("dep-ts-over-jsconfig");
    dir.write(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@app/*":["./missing/*"],"@ts/*":["./ts/*"]}}}"#,
    );
    dir.write(
        "jsconfig.json",
        r#"{"compilerOptions":{"paths":{"@app/*":["./legacy/*"],"@ts/good":["./legacy/good.ts"],"@js/*":["./legacy/*"]}}}"#,
    );
    dir.write("ts/good.ts", "export const good = 1;\n");
    dir.write("legacy/good.ts", "export const legacyGood = 0;\n");
    dir.write("legacy/item.ts", "export const item = 2;\n");
    dir.write("legacy/only_js.ts", "export const onlyJs = 3;\n");
    dir.write(
        "src/main.ts",
        "import '@ts/good';\nimport '@app/item';\nimport '@js/only_js';\n",
    );

    dir.write(
        "pkg/tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@pkg/*":["./missing/*"],"@pkg-ts/*":["./ts/*"]}}}"#,
    );
    dir.write(
        "pkg/jsconfig.json",
        r#"{"compilerOptions":{"paths":{"@pkg/*":["./legacy/*"],"@pkg-ts/good":["./legacy/good.ts"],"@pkg-js/*":["./legacy/*"]}}}"#,
    );
    dir.write("pkg/ts/good.ts", "export const pkgGood = 1;\n");
    dir.write("pkg/legacy/good.ts", "export const pkgLegacyGood = 0;\n");
    dir.write("pkg/legacy/item.ts", "export const pkgItem = 2;\n");
    dir.write("pkg/legacy/only_js.ts", "export const pkgOnlyJs = 3;\n");
    dir.write(
        "pkg/src/main.ts",
        "import '@pkg-ts/good';\nimport '@pkg/item';\nimport '@pkg-js/only_js';\n",
    );

    let out = run_dep_graph(
        json!({
            "paths": ["src/main.ts", "pkg/src/main.ts"],
            "direction": "deps",
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("Upstream (deps) (1): ts/good.ts")
            && out.text.contains("External (2): @app/item, @js/only_js"),
        "root jsconfig.json must not override or backfill root tsconfig.json:\n{}",
        out.text
    );
    assert!(
        out.text.contains("Upstream (deps) (1): pkg/ts/good.ts")
            && out
                .text
                .contains("External (2): @pkg-js/only_js, @pkg/item"),
        "subpackage jsconfig.json must not override or backfill pkg/tsconfig.json:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("legacy/"),
        "no legacy jsconfig target may resolve when tsconfig.json is present in the same dir:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_handles_ts_cycles_paths_depth_and_external_deps() {
    let dir = TempDirGuard::new("dep-graph-ts");
    dir.write(
        "tsconfig.json",
        r#"{
  // JSONC comment with trailing comma
  "compilerOptions": {
    "baseUrl": ".",
    "paths": {
      "@/*": ["src/*"],
    },
  },
}
"#,
    );
    dir.write(
        "src/a.ts",
        "\
import { bVal } from './b';
import React from 'react';
export const aVal = bVal + 1;
export const view = React;
",
    );
    dir.write(
        "src/b.ts",
        "\
import { aVal } from './a.js';
import { helper } from '@/utils/helper';
export const bVal = aVal + helper();
",
    );
    dir.write(
        "src/utils/helper.ts",
        "export function helper(): number { return 42; }\n",
    );
    dir.write(
        "src/entry.ts",
        "import { aVal } from './a';\nconsole.log(aVal);\n",
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    let both = run_dep_graph(
        json!({
            "paths": ["src/a.ts"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true,
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!both.is_error, "unexpected error: {}", both.text);
    assert!(
        both.text.contains("Upstream (deps) (1): src/b.ts"),
        "expected upstream src/b.ts, got:\n{}",
        both.text
    );
    assert!(
        both.text
            .contains("Downstream (rdeps) (2): src/b.ts, src/entry.ts"),
        "expected downstream src/b.ts and src/entry.ts, got:\n{}",
        both.text
    );
    assert!(
        both.text.contains("External (1): react"),
        "expected external react, got:\n{}",
        both.text
    );
    assert!(
        both.text
            .contains("[focus] src/a.ts -> src/b.ts -> src/a.ts"),
        "expected focus cycle a -> b -> a, got:\n{}",
        both.text
    );

    // Multi-hop `deps` without cycle detection (exercises lazy BFS path).
    let deps_deep = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "depth": 3,
            "detect_cycles": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!deps_deep.is_error, "unexpected error: {}", deps_deep.text);
    assert!(
        deps_deep.text.contains("[d1] src/a.ts"),
        "{}",
        deps_deep.text
    );
    assert!(
        deps_deep.text.contains("[d2] src/b.ts"),
        "{}",
        deps_deep.text
    );
    assert!(
        deps_deep.text.contains("[d3] src/utils/helper.ts"),
        "{}",
        deps_deep.text
    );
    assert!(!deps_deep.text.contains("Downstream (rdeps)"));
    assert!(deps_deep.text.contains("Cycles: skipped"));

    // Multi-hop `rdeps` back from helper.ts -> b.ts -> a.ts -> entry.ts.
    let rdeps = run_dep_graph(
        json!({
            "paths": ["src/utils/helper.ts"],
            "direction": "rdeps",
            "depth": 3,
            "detect_cycles": false
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!rdeps.is_error, "unexpected error: {}", rdeps.text);
    assert!(rdeps.text.contains("[d1] src/b.ts"), "{}", rdeps.text);
    assert!(rdeps.text.contains("[d2] src/a.ts"), "{}", rdeps.text);
    assert!(rdeps.text.contains("[d3] src/entry.ts"), "{}", rdeps.text);
    assert!(!rdeps.text.contains("Upstream (deps)"));

    // Budget enforcement check.
    let tight = ToolRuntimeConfig {
        inline_max_bytes: 1_024,
        call_timeout_secs: 30,
        ..ToolRuntimeConfig::default()
    };
    let budgeted = run_dep_graph(
        json!({
            "paths": ["src"],
            "direction": "both",
            "depth": 2,
            "max_chars": 1_000
        }),
        dir.path(),
        tight,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!budgeted.is_error);
    assert!(budgeted.text.len() <= 1_024);
    assert!(budgeted.text.chars().count() <= 1_000);

    // Corrupted argument & invalid direction checks.
    let corrupted = run_dep_graph(
        json!({ "paths": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(corrupted.is_error);
    assert!(corrupted.text.contains("serialization corruption"));

    let bad_dir = run_dep_graph(
        json!({ "paths": ["src/a.ts"], "direction": "sideways" }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(bad_dir.is_error);
}

#[tokio::test]
async fn dep_graph_excludes_rust_mod_tree_and_inline_test_super_from_false_cycles() {
    let dir = TempDirGuard::new("dep-graph-rust-cycles");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "src/lib.rs",
        "\
pub mod child;
pub mod leaf;
pub mod peer_a;
pub mod peer_b;

pub struct SharedCfg;
",
    );
    dir.write(
        "src/child.rs",
        "\
use crate::SharedCfg;

pub fn make_cfg() -> SharedCfg {
    SharedCfg
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ok() { let _ = make_cfg(); }
}
",
    );
    dir.write(
        "src/leaf.rs",
        "\
pub fn val() -> i32 { 42 }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ok() { assert_eq!(val(), 42); }
}
",
    );
    dir.write(
        "src/peer_a.rs",
        "use crate::peer_b::b_val;\npub fn a_val() -> i32 { b_val() + 1 }\n",
    );
    dir.write(
        "src/peer_b.rs",
        "use crate::peer_a::a_val;\npub fn b_val() -> i32 { a_val() - 1 }\n",
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({
            "paths": ["src/lib.rs", "src/leaf.rs"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true,
            "include_external": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    // `lib.rs` still shows its declared `mod` children in Upstream (deps),
    // but `leaf.rs` (only `mod tests { use super::*; }`) must NOT appear as a downstream dep of `lib.rs`.
    assert!(
        out.text.contains(
            "Upstream (deps) (4): src/child.rs, src/leaf.rs, src/peer_a.rs, src/peer_b.rs"
        ),
        "expected mod declarations in lib.rs upstream deps, got:\n{}",
        out.text
    );
    assert!(
        out.text.contains("Downstream (rdeps) (1): src/child.rs"),
        "only child.rs explicitly imports from lib.rs (leaf.rs inline super::* must not), got:\n{}",
        out.text
    );
    // Genuine sibling mutual `use` cycle is still reported, while parent `mod` <-> child `use crate::` is not.
    assert!(
        out.text.contains("## Cycles (1 detected)")
            && out
                .text
                .contains("src/peer_a.rs -> src/peer_b.rs -> src/peer_a.rs"),
        "expected exactly the real sibling use cycle, got:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("src/child.rs -> src/lib.rs")
            && !out.text.contains("src/leaf.rs -> src/lib.rs"),
        "must not report Rust mod tree or inline super::* as cycles, got:\n{}",
        out.text
    );
    // Same-file `self::` / `super::*` must not pollute External deps.
    assert!(
        !out.text.contains("self::") && !out.text.contains("super::"),
        "internal Rust paths must not leak into External deps, got:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_request_enforces_constraints_and_runs_typed_request() {
    let dir = TempDirGuard::new("dep-graph-typed-req");
    dir.write(
        "src/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );
    dir.write("src/b.ts", "export const b = 1;\n");

    let cfg = ToolRuntimeConfig::default();
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // Empty paths and oversized path lists must be rejected even when bypassing JSON parsing.
    let empty = run_dep_graph_request(
        DepGraphRequest::default(),
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(empty.is_error);

    let too_many = run_dep_graph_request(
        DepGraphRequest {
            paths: (0..=MAX_DEP_GRAPH_PATHS)
                .map(|i| format!("src/f{i}.ts"))
                .collect(),
            ..Default::default()
        },
        dir.path(),
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(too_many.is_error && too_many.text.contains("limit exceeded"));

    // Depth outside [MIN_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_DEPTH] must be clamped cleanly.
    let ok = run_dep_graph_request(
        DepGraphRequest {
            paths: vec!["src/a.ts".to_string()],
            direction: DepDirection::Deps,
            depth: 99,
            detect_cycles: false,
            include_external: false,
            exclude_tests: false,
            max_chars: None,
        },
        dir.path(),
        cfg,
        analyzer,
    )
    .await;
    assert!(!ok.is_error, "unexpected error: {}", ok.text);
    assert!(
        ok.text.contains(&format!("depth: {MAX_DEP_GRAPH_DEPTH}")),
        "expected depth clamped to {MAX_DEP_GRAPH_DEPTH}, got:\n{}",
        ok.text
    );
    assert!(
        ok.text.contains("Upstream (deps) (1): src/b.ts"),
        "{}",
        ok.text
    );
}

#[tokio::test]
async fn dep_graph_skips_non_code_and_lockfiles_in_scan_and_dir_focus() {
    let dir = TempDirGuard::new("dep-graph-skip-non-code");
    dir.write(
        "src/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );
    dir.write("src/b.ts", "export const b = 1;\n");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    dir.write("Cargo.lock", "version = 3\n");
    dir.write("package-lock.json", "{\"name\":\"demo\"}\n");
    dir.write("README.md", "# Demo\n");
    dir.write("config.json", "{\"ok\":true}\n");
    dir.write("settings.yaml", "key: value\n");

    let out = run_dep_graph(
        json!({
            "paths": ["."],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("Scanned: 2 files | Focus: 2 files"),
        "expected only 2 TS files scanned and focused, got:\n{}",
        out.text
    );
    for noise in [
        "Cargo.lock",
        "Cargo.toml",
        "package-lock.json",
        "README.md",
        "config.json",
        "settings.yaml",
    ] {
        assert!(
            !out.text.contains(noise),
            "non-code/lockfile '{noise}' must not pollute dep_graph output:\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn dep_graph_preserves_cycles_and_compacts_deep_hops_under_tight_budget() {
    let dir = TempDirGuard::new("dep-graph-budget-cycles");
    dir.write(
        "packages/mod/src/cycle_a.ts",
        "import { b } from './cycle_b';\nexport const a = b + 1;\n",
    );
    dir.write(
        "packages/mod/src/cycle_b.ts",
        "import { a } from './cycle_a';\nexport const b = a + 1;\n",
    );
    for i in 0..16 {
        let next = if i + 1 < 16 {
            format!("import {{ v{} }} from './node_{:02}';\n", i + 1, i + 1)
        } else {
            "import { a } from './cycle_a';\n".to_string()
        };
        let body = if i + 1 < 16 {
            format!("export const v{i} = v{} + 1;\n", i + 1)
        } else {
            format!("export const v{i} = a + 1;\n")
        };
        dir.write(
            &format!("packages/mod/src/node_{i:02}.ts"),
            &format!("{next}{body}"),
        );
    }

    let cap = 1_400usize;
    let out = run_dep_graph(
        json!({
            "paths": ["packages/mod/src"],
            "direction": "both",
            "depth": 2,
            "detect_cycles": true,
            "max_chars": cap
        }),
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: cap,
            call_timeout_secs: 30,
            ..ToolRuntimeConfig::default()
        },
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.len() <= cap && out.text.chars().count() <= cap,
        "output exceeded cap {cap}: len={}, chars={}\n{}",
        out.text.len(),
        out.text.chars().count(),
        out.text
    );
    assert!(
        out.text.contains("## Cycles (1 detected)")
            && out.text.contains("packages/mod/src/cycle_a.ts -> packages/mod/src/cycle_b.ts -> packages/mod/src/cycle_a.ts"),
        "expected Cycles section preserved under tight budget:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("## Focus Nodes\n[Base: \"packages/mod/src\"]"),
        "expected compact common base header in Focus Nodes:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_respects_antigravityignore() {
    let dir = TempDirGuard::new("dep-graph-agyignore");
    dir.write(".antigravityignore", "generated/\n");
    dir.write("src/core.ts", "export const coreVal = 1;\n");
    dir.write(
        "src/app.ts",
        "import { coreVal } from './core';\nexport const appVal = coreVal;\n",
    );
    dir.write(
        "generated/auto.ts",
        "import { coreVal } from '../src/core';\nexport const autoVal = coreVal;\n",
    );

    let out = run_dep_graph(
        json!({
            "paths": ["src/core.ts"],
            "direction": "rdeps",
            "depth": 2
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("src/app.ts"),
        "expected src/app.ts rdep:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("generated/auto.ts"),
        ".antigravityignore file leaked into rdeps:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_ignores_rust_cfg_test_imports_when_detecting_cycles() {
    let dir = TempDirGuard::new("dep-graph-rust-cfg-test");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    dir.write("src/lib.rs", "pub mod compactor;\npub mod template_fold;\n");
    dir.write(
        "src/compactor.rs",
        "use crate::template_fold::fold;\npub fn run() -> usize { fold() }\n",
    );
    dir.write(
        "src/template_fold.rs",
        "\
pub fn fold() -> usize { 1 }

#[cfg(test)]
mod tests {
    use crate::compactor::run;

    #[test]
    fn t() {
        assert_eq!(run(), 1);
    }
}
",
    );

    let out = run_dep_graph(
        json!({
            "paths": ["src/compactor.rs", "src/template_fold.rs"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("Cycles: 0") && out.text.contains("Cycles: none"),
        "cfg(test) test import must not create false cycle:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("### src/template_fold.rs\n- Upstream (deps) (0): (none)"),
        "template_fold.rs must not depend on compactor.rs in prod graph:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_exclude_tests_filters_test_files_across_disk_and_engine_cache() {
    let dir = TempDirGuard::new("dep-graph-exclude-tests");
    dir.write(
        "src/prod.ts",
        "import { util } from './util';\nexport const prod = util();\n",
    );
    dir.write("src/util.ts", "export const util = () => 1;\n");
    dir.write(
        "src/prod.test.ts",
        "import { prod } from './prod';\nimport { cycleB } from './cycle_b.test';\nexport const t = () => prod + cycleB;\n",
    );
    dir.write(
        "src/cycle_b.test.ts",
        "import { t } from './prod.test';\nexport const cycleB = () => t;\n",
    );

    static ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let engine = ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let cached_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    for (label, cfg) in [
        ("disk", ToolRuntimeConfig::default()),
        ("cached", cached_cfg),
    ] {
        let with_tests = run_dep_graph(
            json!({ "paths": ["src"], "direction": "both", "detect_cycles": true }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!with_tests.is_error, "{label}: {}", with_tests.text);
        assert!(
            with_tests.text.contains("src/prod.test.ts")
                && with_tests.text.contains("## Cycles (1 detected)"),
            "{label}: expected test files and test cycle without exclude_tests:\n{}",
            with_tests.text
        );

        let without_tests = run_dep_graph(
            json!({
                "paths": ["src"],
                "direction": "both",
                "detect_cycles": true,
                "exclude_tests": true
            }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(!without_tests.is_error, "{label}: {}", without_tests.text);
        assert!(
            without_tests.text.contains("exclude_tests: true")
                && without_tests.text.contains("### src/prod.ts")
                && without_tests.text.contains("Cycles: 0"),
            "{label}: expected prod focus and zero cycles with exclude_tests:\n{}",
            without_tests.text
        );
        assert!(
            !without_tests.text.contains("prod.test.ts")
                && !without_tests.text.contains("cycle_b.test.ts"),
            "{label}: test files leaked into exclude_tests output:\n{}",
            without_tests.text
        );

        // Verify cached render_key keeps exclude_tests=false and exclude_tests=true isolated.
        let again_with_tests = run_dep_graph(
            json!({ "paths": ["src"], "direction": "both", "detect_cycles": true }),
            dir.path(),
            cfg,
            Arc::clone(&analyzer),
        )
        .await;
        assert!(
            again_with_tests.text.contains("src/prod.test.ts"),
            "{label}: render cache collided across exclude_tests:\n{}",
            again_with_tests.text
        );
    }
}

#[tokio::test]
async fn dep_graph_cached_exclude_tests_handles_outside_catalog_dir_with_test_and_prod_files() {
    let dir = TempDirGuard::new("dep-graph-outside-catalog-exclude-tests");
    dir.write(".gitignore", "ignored_mod/\n");
    dir.write("src/lib.rs", "pub fn root_fn() -> i32 { 1 }\n");
    // Lexicographically first file inside gitignored dir is a test file.
    dir.write(
        "ignored_mod/a_tests.rs",
        "use super::b::helper;\n#[test]\nfn it_works() { assert_eq!(helper(), 1); }\n",
    );
    dir.write("ignored_mod/b.rs", "pub fn helper() -> i32 { 1 }\n");

    static ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let engine = ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // Warm the WorkspaceEngine catalog (which excludes gitignored `ignored_mod/`).
    let warm = run_dep_graph(
        json!({ "paths": ["src/lib.rs"], "direction": "both" }),
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!warm.is_error, "{}", warm.text);

    let disk_out = run_dep_graph(
        json!({
            "paths": ["ignored_mod"],
            "direction": "both",
            "exclude_tests": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let cached_out = run_dep_graph(
        json!({
            "paths": ["ignored_mod"],
            "direction": "both",
            "exclude_tests": true
        }),
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        analyzer,
    )
    .await;

    for (label, out) in [("disk", &disk_out), ("cached", &cached_out)] {
        assert!(!out.is_error, "{label}: {}", out.text);
        assert!(
            out.text.contains("### ignored_mod/b.rs"),
            "{label}: outside-catalog prod file missing:\n{}",
            out.text
        );
        assert!(
            !out.text.contains("No supported source files")
                && !out.text.contains("ignored_mod/a_tests.rs"),
            "{label}: unexpected empty result or leaked test file:\n{}",
            out.text
        );
    }
}
