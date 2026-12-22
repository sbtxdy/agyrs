use super::{TempDirGuard, run_git_sync};
use crate::dep_graph::graph::is_rust_direct_parent_child;
use crate::dep_graph::{DepDirection, FullDepGraphSnapshot, expand_dep_closure};
use crate::run_dep_graph;
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use proptest::prelude::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;

#[tokio::test]
async fn dep_graph_high_fan_in_hub_stays_non_empty_and_depth_one_hint_omits_set_depth_one() {
    let dir = TempDirGuard::new("dep-graph-b10-hub");
    dir.write("src/leaf.ts", "export const LEAF = 1;\n");
    dir.write(
        "src/hub.ts",
        "import { LEAF } from './leaf';\nexport const HUB = LEAF + 1;\n",
    );
    for i in 0..180 {
        dir.write(
            &format!("src/consumers/c_{i:03}.ts"),
            "import { HUB } from '../hub';\nexport const v = HUB;\n",
        );
    }

    let cap = 1_400usize;
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({
            "paths": ["src/hub.ts"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": false,
            "max_chars": cap
        }),
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: cap,
            call_timeout_secs: 30,
            ..ToolRuntimeConfig::default()
        },
        Arc::clone(&analyzer),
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
        out.text.contains("## Focus Nodes\n### src/hub.ts"),
        "high-fan-in hub node must never be dropped into blank Focus Nodes:\n{}",
        out.text
    );
    assert!(
        out.text.contains("Upstream (deps) (1): src/leaf.ts")
            && out.text.contains("Downstream (rdeps) (180):")
            && out.text.contains("src/consumers/c_000.ts")
            && out.text.contains("... (+"),
        "expected capped d1 list with `... (+K more)` for 180-rdep hub:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("set depth=1"),
        "depth=1 output must never recommend setting depth=1:\n{}",
        out.text
    );

    // Multi-focus at depth=1 under tight budget must also avoid suggesting `set depth=1`.
    let multi = run_dep_graph(
        json!({
            "paths": ["src/consumers"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": false,
            "max_chars": 900
        }),
        dir.path(),
        ToolRuntimeConfig {
            inline_max_bytes: 900,
            call_timeout_secs: 30,
            ..ToolRuntimeConfig::default()
        },
        analyzer,
    )
    .await;
    assert!(!multi.is_error, "unexpected error: {}", multi.text);
    assert!(
        !multi.text.contains("set depth=1"),
        "multi-focus depth=1 footer must not advise `set depth=1`:\n{}",
        multi.text
    );
}

#[tokio::test]
async fn dep_graph_probes_upward_to_git_or_workspace_root_when_cwd_is_leaf_dir() {
    // 1. Git repository: base_cwd narrowed to leaf `crates/core-lib/src` with absolute path.
    let git_dir = TempDirGuard::new("dep-graph-b10-upward-git");
    run_git_sync(git_dir.path(), &["init"]);
    git_dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core-lib\", \"crates/app-bin\"]\n",
    );
    git_dir.write(
        "crates/core-lib/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
    );
    git_dir.write("crates/core-lib/src/lib.rs", "pub mod util;\n");
    git_dir.write("crates/core-lib/src/util.rs", "pub fn val() -> i32 { 1 }\n");
    git_dir.write(
        "crates/app-bin/Cargo.toml",
        "[package]\nname = \"app-bin\"\nversion = \"0.1.0\"\n",
    );
    git_dir.write(
        "crates/app-bin/src/main.rs",
        "use core_lib::util::val;\nfn main() { let _ = val(); }\n",
    );

    let leaf_cwd = git_dir.path().join("crates/core-lib/src");
    let abs_util = leaf_cwd.join("util.rs").to_string_lossy().into_owned();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_dep_graph(
        json!({
            "paths": [abs_util],
            "direction": "rdeps",
            "depth": 1,
            "detect_cycles": false
        }),
        &leaf_cwd,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("crates/app-bin/src/main.rs"),
        "expected upward git root probe to find cross-crate rdep:\n{}",
        out.text
    );

    // 2. Non-git workspace: base_cwd narrowed to leaf `crates/core-lib/src`, upward probe hits `[workspace]`.
    let ws_dir = TempDirGuard::new("dep-graph-b10-upward-ws");
    ws_dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core-lib\", \"crates/app-bin\"]\n",
    );
    ws_dir.write(
        "crates/core-lib/Cargo.toml",
        "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\n",
    );
    ws_dir.write("crates/core-lib/src/lib.rs", "pub mod util;\n");
    ws_dir.write("crates/core-lib/src/util.rs", "pub fn val() -> i32 { 1 }\n");
    ws_dir.write(
        "crates/app-bin/Cargo.toml",
        "[package]\nname = \"app-bin\"\nversion = \"0.1.0\"\n",
    );
    ws_dir.write(
        "crates/app-bin/src/main.rs",
        "use core_lib::util::val;\nfn main() { let _ = val(); }\n",
    );

    let ws_leaf_cwd = ws_dir.path().join("crates/core-lib/src");
    let ws_abs_util = ws_leaf_cwd.join("util.rs").to_string_lossy().into_owned();
    let ws_out = run_dep_graph(
        json!({
            "paths": [ws_abs_util],
            "direction": "rdeps",
            "depth": 1,
            "detect_cycles": false
        }),
        &ws_leaf_cwd,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!ws_out.is_error, "unexpected error: {}", ws_out.text);
    assert!(
        ws_out.text.contains("crates/app-bin/src/main.rs"),
        "expected non-git workspace probe to find cross-crate rdep:\n{}",
        ws_out.text
    );
}

#[tokio::test]
async fn dep_graph_deps_scans_only_reachable_subgraph_and_filters_unrelated_cycles() {
    let dir = TempDirGuard::new("dep-graph-u1-scope");
    // Focus subgraph (clean, acyclic, 2 files).
    dir.write(
        "packages/clean/src/entry.ts",
        "import { helper } from './helper';\nexport const x = helper();\n",
    );
    dir.write(
        "packages/clean/src/helper.ts",
        "export function helper(): number { return 1; }\n",
    );
    // Unrelated package with a cycle + 10 extra files.
    dir.write(
        "packages/dirty/src/cyc_a.ts",
        "import { b } from './cyc_b';\nexport const a = b + 1;\n",
    );
    dir.write(
        "packages/dirty/src/cyc_b.ts",
        "import { a } from './cyc_a';\nexport const b = a + 1;\n",
    );
    for i in 0..10 {
        dir.write(
            &format!("packages/dirty/src/extra_{i:02}.ts"),
            &format!("export const extra_{i} = {i};\n"),
        );
    }

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. `direction: "deps"` with `detect_cycles: true` must only parse the 2 reachable files!
    let deps_out = run_dep_graph(
        json!({
            "paths": ["packages/clean/src/entry.ts"],
            "direction": "deps",
            "depth": 2,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!deps_out.is_error, "unexpected error: {}", deps_out.text);
    assert!(
        deps_out.text.contains("Scanned: 2 files"),
        "direction=deps must only parse reachable forward subgraph, not all 14 repo files:\n{}",
        deps_out.text
    );
    assert!(
        deps_out.text.contains("Cycles: none"),
        "unrelated package cycle must not appear in deps output:\n{}",
        deps_out.text
    );

    // 2. `direction: "both"` must also exclude unrelated package cycles.
    let both_out = run_dep_graph(
        json!({
            "paths": ["packages/clean/src/entry.ts"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!both_out.is_error, "unexpected error: {}", both_out.text);
    assert!(
        both_out.text.contains("Cycles: none") && !both_out.text.contains("cyc_a.ts"),
        "unrelated package cycle must be filtered out in both mode:\n{}",
        both_out.text
    );
}

#[tokio::test]
async fn dep_graph_filters_rust_parent_child_structural_cycles_but_keeps_sibling_and_3node_cycles()
{
    // Direct helper coverage for all Rust parent-child layouts.
    assert!(is_rust_direct_parent_child("src/mod.rs", "src/child.rs"));
    assert!(is_rust_direct_parent_child("src/mod.rs", "src/sub/mod.rs"));
    assert!(is_rust_direct_parent_child("src/lib.rs", "src/child.rs"));
    assert!(is_rust_direct_parent_child("src/main.rs", "src/child.rs"));
    assert!(is_rust_direct_parent_child("src/foo.rs", "src/foo/bar.rs"));
    assert!(is_rust_direct_parent_child(
        "src/foo.rs",
        "src/foo/bar/mod.rs"
    ));
    assert!(!is_rust_direct_parent_child("src/a.rs", "src/b.rs"));
    assert!(!is_rust_direct_parent_child("src/index.ts", "src/child.ts"));

    let dir = TempDirGuard::new("dep-graph-u1-rust-parent-child");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    dir.write(
        "src/lib.rs",
        "\
pub mod foo;
pub mod sub;
pub mod sib_a;
pub mod sib_b;
pub mod tri_a;
pub mod tri_b;
pub use sub::SubType;
pub use sib_a::a_fn;
pub use sib_b::b_fn;
pub use tri_a::tri_a_fn;
pub struct RootCfg;
",
    );
    // Rust 2018 non-mod.rs parent <-> child mutual re-export + super::
    dir.write(
        "src/foo.rs",
        "pub mod bar;\npub use bar::Bar;\npub struct FooCfg;\n",
    );
    dir.write(
        "src/foo/bar.rs",
        "use super::FooCfg;\npub struct Bar(pub FooCfg);\n",
    );
    // Classic mod.rs <-> child.rs AND lib.rs <-> sub/mod.rs mutual re-export + super::
    dir.write(
        "src/sub/mod.rs",
        "use super::RootCfg;\npub mod child;\npub use child::Child;\npub struct SubType(pub RootCfg);\n",
    );
    dir.write(
        "src/sub/child.rs",
        "use super::SubType;\npub struct Child(pub SubType);\n",
    );
    // Genuine 2-node sibling cycle (even when lib.rs also re-exports both!).
    dir.write(
        "src/sib_a.rs",
        "use crate::RootCfg;\nuse crate::sib_b::b_fn;\npub fn a_fn(_: RootCfg) { b_fn(); }\n",
    );
    dir.write(
        "src/sib_b.rs",
        "use crate::RootCfg;\nuse crate::sib_a::a_fn;\npub fn b_fn() { a_fn(RootCfg); }\n",
    );
    // Genuine 3-node cycle: lib.rs -> tri_a.rs -> tri_b.rs -> lib.rs.
    dir.write(
        "src/tri_a.rs",
        "use crate::tri_b::tri_b_fn;\npub fn tri_a_fn() { tri_b_fn(); }\n",
    );
    dir.write(
        "src/tri_b.rs",
        "use crate::RootCfg;\npub fn tri_b_fn() { let _ = RootCfg; }\n",
    );

    let out = run_dep_graph(
        json!({
            "paths": ["src/lib.rs", "src/foo.rs", "src/sub/mod.rs"],
            "direction": "both",
            "depth": 2,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    // Structural 2-node parent-child pairs must be filtered out.
    assert!(
        !out.text
            .contains("src/foo.rs -> src/foo/bar.rs -> src/foo.rs")
            && !out
                .text
                .contains("src/sub/mod.rs -> src/sub/child.rs -> src/sub/mod.rs")
            && !out
                .text
                .contains("src/lib.rs -> src/sub/mod.rs -> src/lib.rs"),
        "2-node Rust parent-child structural cycles must be filtered:\n{}",
        out.text
    );
    // Genuine sibling cycle and 3-node cycle must remain reported.
    assert!(
        out.text
            .contains("src/sib_a.rs -> src/sib_b.rs -> src/sib_a.rs"),
        "genuine sibling cycle must still be reported:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("src/lib.rs -> src/tri_a.rs -> src/tri_b.rs -> src/lib.rs"),
        "3-node cycle must still be reported:\n{}",
        out.text
    );
}

#[tokio::test]
async fn dep_graph_scopes_cycles_to_focus_and_renders_focus_before_cycles() {
    let dir = TempDirGuard::new("dep-graph-b16-cycle-scope");
    dir.write(
        "src/paths.ts",
        "export function norm(p: string): string { return p; }\n",
    );
    dir.write(
        "src/a.ts",
        "import { norm } from './paths';\nimport { b } from './b';\nexport const a = norm('a') + b;\n",
    );
    dir.write(
        "src/b.ts",
        "import { norm } from './paths';\nimport { a } from './a';\nexport const b = norm('b') + a;\n",
    );
    dir.write(
        "src/entry.ts",
        "import { mid } from './mid';\nexport const entry = mid;\n",
    );
    dir.write(
        "src/mid.ts",
        "import { farX } from './far_x';\nexport const mid = farX;\n",
    );
    dir.write(
        "src/far_x.ts",
        "import { farY } from './far_y';\nexport const farX = farY;\n",
    );
    dir.write(
        "src/far_y.ts",
        "import { farX } from './far_x';\nexport const farY = farX;\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // 1. `rdeps` of `paths.ts` must NOT report cycles among downstream consumers that do not pass through `paths.ts`.
    let rdeps_out = run_dep_graph(
        json!({
            "paths": ["src/paths.ts"],
            "direction": "rdeps",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!rdeps_out.is_error, "unexpected error: {}", rdeps_out.text);
    assert!(
        rdeps_out
            .text
            .contains("Downstream (rdeps) (2): src/a.ts, src/b.ts"),
        "expected direct rdeps of paths.ts:\n{}",
        rdeps_out.text
    );
    assert!(
        rdeps_out.text.contains("Cycles: none") && !rdeps_out.text.contains("src/a.ts -> src/b.ts"),
        "rdeps must not report downstream consumer cycles that do not pass through focus:\n{}",
        rdeps_out.text
    );

    // 2. `deps` at depth=1 must NOT report cycles beyond depth=1 that do not pass through focus.
    let deps_out = run_dep_graph(
        json!({
            "paths": ["src/entry.ts"],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!deps_out.is_error, "unexpected error: {}", deps_out.text);
    assert!(
        deps_out.text.contains("Cycles: none") && !deps_out.text.contains("far_x.ts -> far_y.ts"),
        "deps depth=1 must not report distant non-focus cycle:\n{}",
        deps_out.text
    );

    // 3. When focus participates in a cycle, Focus Nodes must appear BEFORE Cycles.
    let focus_cyc = run_dep_graph(
        json!({
            "paths": ["src/a.ts"],
            "direction": "both",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!focus_cyc.is_error, "unexpected error: {}", focus_cyc.text);
    let focus_pos = focus_cyc
        .text
        .find("## Focus Nodes")
        .expect("missing Focus Nodes section");
    let cycles_pos = focus_cyc
        .text
        .find("## Cycles (1 detected)")
        .expect("missing Cycles section");
    assert!(
        focus_pos < cycles_pos,
        "expected Focus Nodes to be rendered before Cycles:\n{}",
        focus_cyc.text
    );
    assert!(
        focus_cyc
            .text
            .contains("- [focus] src/a.ts -> src/b.ts -> src/a.ts"),
        "expected focus cycle reported:\n{}",
        focus_cyc.text
    );
}

#[tokio::test]
async fn dep_graph_multi_focus_cycle_depth_is_checked_per_entry() {
    let dir = TempDirGuard::new("dep-graph-cycle-depth-per-entry");
    dir.write(
        "src/entry_a.ts",
        "import { a } from './a';\nexport const entryA = a;\n",
    );
    dir.write(
        "src/entry_b.ts",
        "import { b } from './b';\nexport const entryB = b;\n",
    );
    dir.write(
        "src/a.ts",
        "import { b } from './b';\nexport const a = b;\n",
    );
    dir.write(
        "src/b.ts",
        "import { a } from './a';\nexport const b = a;\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let shallow = run_dep_graph(
        json!({
            "paths": ["src/entry_a.ts", "src/entry_b.ts"],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!shallow.is_error, "unexpected error: {}", shallow.text);
    assert!(
        shallow.text.contains("Cycles: none"),
        "separate entries must not combine their depth-limited reachability to include a cycle:\n{}",
        shallow.text
    );

    let deeper = run_dep_graph(
        json!({
            "paths": ["src/entry_a.ts", "src/entry_b.ts"],
            "direction": "deps",
            "depth": 2,
            "detect_cycles": true
        }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!deeper.is_error, "unexpected error: {}", deeper.text);
    assert!(
        deeper.text.contains("src/a.ts -> src/b.ts -> src/a.ts"),
        "the same cycle must be visible once each entry reaches it within depth:\n{}",
        deeper.text
    );
}

#[tokio::test]
async fn dep_graph_accepts_absolute_paths_outside_base_cwd_and_hints_on_cross_repo() {
    let repo_a = TempDirGuard::new("dep-graph-b17-repo-a");
    run_git_sync(repo_a.path(), &["init"]);
    repo_a.write("src/a.ts", "export const a = 1;\n");

    let repo_b = TempDirGuard::new("dep-graph-b17-repo-b");
    run_git_sync(repo_b.path(), &["init"]);
    repo_b.write(
        "src/entry.ts",
        "import { helper } from './util';\nexport const out = helper();\n",
    );
    repo_b.write(
        "src/util.ts",
        "export function helper(): number { return 7; }\n",
    );

    let abs_a = repo_a
        .path()
        .join("src/a.ts")
        .to_string_lossy()
        .into_owned();
    let abs_b = repo_b
        .path()
        .join("src/entry.ts")
        .to_string_lossy()
        .into_owned();
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    // Base cwd is repo_a, target path is an absolute path inside repo_b.
    let ok = run_dep_graph(
        json!({
            "paths": [&abs_b],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": false
        }),
        repo_a.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!ok.is_error, "unexpected error: {}", ok.text);
    assert!(
        ok.text.contains("Upstream (deps) (1): src/util.ts"),
        "expected dep_graph to infer repo_b root from absolute path:\n{}",
        ok.text
    );

    // Mixing paths from two separate repositories must fail with an actionable cwd hint.
    let cross = run_dep_graph(
        json!({
            "paths": [&abs_a, &abs_b],
            "direction": "deps",
            "depth": 1,
            "detect_cycles": false
        }),
        repo_a.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        cross.is_error,
        "expected cross-repo error, got:\n{}",
        cross.text
    );
    assert!(
        cross.text.contains("outside workspace root")
            && cross
                .text
                .contains("Pass 'cwd' pointing to the target repository root."),
        "expected actionable cwd hint in outside-root error:\n{}",
        cross.text
    );
}

proptest! {
    #[test]
    fn prop_expand_dep_closure_excludes_seeds_and_respects_hop_bounds(
        n in 1usize..=16,
        edges in proptest::collection::vec((0usize..16, 0usize..16), 0..48),
        seed_indices in proptest::collection::vec(0usize..16, 0..6),
        dir_idx in 0usize..3,
        depth in 0usize..=6,
    ) {
        let nodes: Vec<String> = (0..n).map(|i| format!("n{i:02}.ts")).collect();
        let mut forward_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut reverse_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (u_raw, v_raw) in edges {
            let u = &nodes[u_raw % n];
            let v = &nodes[v_raw % n];
            forward_edges.entry(u.clone()).or_default().insert(v.clone());
            reverse_edges.entry(v.clone()).or_default().insert(u.clone());
        }
        let seeds: Vec<String> = seed_indices.into_iter().map(|i| nodes[i % n].clone()).collect();
        let seed_set: HashSet<String> = seeds.iter().cloned().collect();
        let direction = match dir_idx {
            0 => DepDirection::Deps,
            1 => DepDirection::Rdeps,
            _ => DepDirection::Both,
        };
        let snap = FullDepGraphSnapshot {
            projects: Default::default(),
            forward_edges,
            reverse_edges,
            all_files: nodes,
            scanned_files: n,
            scan_truncated: false,
        };

        let closure = expand_dep_closure(&seeds, direction, depth, &snap);

        // Reference BFS to verify shortest-hop distances and exact node set.
        let mut expected: BTreeMap<String, usize> = BTreeMap::new();
        let mut visited: HashSet<String> = seed_set.clone();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        for s in &seed_set {
            queue.push_back((s.clone(), 0));
        }
        while let Some((cur, d)) = queue.pop_front() {
            if d >= depth {
                continue;
            }
            let next_hop = d + 1;
            let mut neighbors = BTreeSet::new();
            if matches!(direction, DepDirection::Deps | DepDirection::Both)
                && let Some(fwd) = snap.forward_edges.get(&cur)
            {
                neighbors.extend(fwd.iter().cloned());
            }
            if matches!(direction, DepDirection::Rdeps | DepDirection::Both)
                && let Some(rev) = snap.reverse_edges.get(&cur)
            {
                neighbors.extend(rev.iter().cloned());
            }
            for nb in neighbors {
                if visited.insert(nb.clone()) {
                    expected.insert(nb.clone(), next_hop);
                    queue.push_back((nb, next_hop));
                }
            }
        }

        for (node, hop) in &closure {
            prop_assert!(!seed_set.contains(node), "closure must never return seed {node}");
            prop_assert!((1..=depth).contains(hop), "hop {hop} outside 1..={depth}");
        }
        prop_assert_eq!(closure, expected);
    }
}
