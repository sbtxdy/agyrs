use super::TempDirGuard;
use crate::dep_graph::FullDepGraphSnapshot;
use crate::repo_map::format::{RenderedMapEntry, RepoMapRenderInput, render_repo_map};
use crate::repo_map::pagerank::{
    DAMPING, FOCUS_REVERSE_EDGE_WEIGHT, FOCUS_TELEPORT_WEIGHT, RankedNode, UNIFORM_TELEPORT_WEIGHT,
    rank_files_pagerank,
};
use crate::workspace_io::DualBudget;
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use proptest::prelude::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::Arc;
use tokio::runtime::Runtime;

use crate::{RepoMapMode, RepoMapRequest, parse_repo_map_from_json, run_repo_map_request};

fn analyzer() -> Arc<dyn AstAnalyzer> {
    Arc::new(TreeSitterAstAnalyzer)
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    Runtime::new().expect("tokio runtime").block_on(fut)
}

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn repo_map_global_and_focus_ranking_orders_core_hubs_and_seeds() {
    let dir = TempDirGuard::new("repomap_rank");
    dir.write(
        "package.json",
        "{\n  \"name\": \"repomap-test\",\n  \"private\": true\n}\n",
    );
    dir.write(
        "src/hub.ts",
        "export interface HubConfig { retries: number; }\nexport function initHub(cfg: HubConfig): void {}\n",
    );
    dir.write(
        "src/a.ts",
        "import { initHub } from './hub';\nexport function runA() { initHub({ retries: 1 }); }\n",
    );
    dir.write(
        "src/b.ts",
        "import { initHub } from './hub';\nexport function runB() { initHub({ retries: 2 }); }\n",
    );
    dir.write(
        "src/leaf.ts",
        "export function isolatedLeaf(x: string): string { return x; }\n",
    );
    dir.write(
        "tests/hub.test.ts",
        "import { initHub } from '../src/hub';\nexport function testHub() { initHub({ retries: 0 }); }\n",
    );

    let global_out = block_on(run_repo_map_request(
        RepoMapRequest {
            exclude_tests: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!global_out.is_error, "{}", global_out.text);
    let hub_pos = global_out.text.find("## src/hub.ts").expect("hub present");
    let leaf_pos = global_out
        .text
        .find("## src/leaf.ts")
        .expect("leaf present");
    assert!(
        hub_pos < leaf_pos,
        "global PageRank should rank imported hub before isolated leaf:\n{}",
        global_out.text
    );
    assert!(
        !global_out.text.contains("tests/hub.test.ts"),
        "exclude_tests must drop test files:\n{}",
        global_out.text
    );

    // Focus on src/leaf.ts promotes it to top seed even though in-degree is 0.
    let focus_out = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/leaf.ts".to_string()],
            exclude_tests: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!focus_out.is_error, "{}", focus_out.text);
    let f_leaf_pos = focus_out
        .text
        .find("## src/leaf.ts [seed")
        .expect("leaf marked as seed");
    let f_hub_pos = focus_out.text.find("## src/hub.ts").expect("hub present");
    assert!(
        f_leaf_pos < f_hub_pos,
        "focused PageRank should rank seed before unrelated hub:\n{}",
        focus_out.text
    );
}

#[test]
fn repo_map_auto_mode_degrades_gracefully_under_tight_budget_and_supports_diff_seeds() {
    let dir = TempDirGuard::new("repomap_budget_diff");
    dir.write(
        "package.json",
        "{\n  \"name\": \"repomap-diff\",\n  \"private\": true\n}\n",
    );
    for i in 0..8 {
        dir.write(
            &format!("src/mod_{i}.ts"),
            &format!(
                "export function alpha_{i}(firstArg: string, secondArg: number): boolean {{ return true; }}\n\
                 export function beta_{i}(payload: Record<string, unknown>): void {{}}\n\
                 export class Service_{i} {{ handle(req: Request): Response {{ return new Response(); }} }}\n"
            ),
        );
    }
    run_git(dir.path(), &["init"]);
    run_git(dir.path(), &["config", "user.email", "test@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Test User"]);
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "init"]);

    // Modify one file so --diff picks it up as a seed.
    dir.write(
        "src/mod_7.ts",
        "export function alpha_7(firstArg: string, secondArg: number): boolean { return false; }\n\
         export function beta_7(payload: Record<string, unknown>): void {}\n",
    );

    let tight_out = block_on(run_repo_map_request(
        RepoMapRequest {
            diff: true,
            mode: RepoMapMode::Auto,
            max_chars: Some(900),
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!tight_out.is_error, "{}", tight_out.text);
    assert!(
        tight_out.text.contains("## src/mod_7.ts [seed"),
        "diff changed file must become top seed:\n{}",
        tight_out.text
    );
    assert!(
        tight_out.text.contains("auto/adaptive") || tight_out.text.contains("auto/names"),
        "tight budget should trigger adaptive or names fallback:\n{}",
        tight_out.text
    );

    let bad = parse_repo_map_from_json(&json!({
        "max_files": 10,
        "exportedOnly": false
    }))
    .unwrap_err();
    assert!(
        bad.text.contains("did you mean 'exported_only'"),
        "{}",
        bad.text
    );

    // Non-graph diff (README.md only) must fall back to global PageRank without claiming `1 seed(s)`.
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-m", "clean"]);
    dir.write("README.md", "# Updated readme\n");
    let non_graph_diff = block_on(run_repo_map_request(
        RepoMapRequest {
            diff: true,
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    assert!(!non_graph_diff.is_error, "{}", non_graph_diff.text);
    assert!(
        non_graph_diff.text.contains("global PageRank")
            && !non_graph_diff.text.contains("personalized;"),
        "non-graph diff file must not claim personalized seeds:\n{}",
        non_graph_diff.text
    );

    // Cold vs warm WorkspaceEngine parity check.
    static MAP_TEST_ENGINE: std::sync::OnceLock<agyrs_core::workspace::WorkspaceEngine> =
        std::sync::OnceLock::new();
    let static_engine =
        MAP_TEST_ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
    let cold_map = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/mod_7.ts".to_string()],
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer(),
    ));
    let warm_map = block_on(run_repo_map_request(
        RepoMapRequest {
            focus: vec!["src/mod_7.ts".to_string()],
            ..RepoMapRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(static_engine)),
        analyzer(),
    ));
    assert!(!cold_map.is_error && !warm_map.is_error);
    assert_eq!(cold_map.text, warm_map.text);
}

fn empty_snapshot(files: &[&str]) -> FullDepGraphSnapshot {
    FullDepGraphSnapshot {
        forward_edges: BTreeMap::new(),
        reverse_edges: BTreeMap::new(),
        all_files: files.iter().map(|s| (*s).to_string()).collect(),
        scanned_files: files.len(),
        scan_truncated: false,
    }
}

fn score_of(ranked: &[RankedNode], path: &str) -> f64 {
    ranked
        .iter()
        .find(|n| n.rel_path == path)
        .unwrap_or_else(|| panic!("missing ranked node {path}"))
        .score
}

#[test]
fn pagerank_handles_empty_inputs_dedup_and_unknown_seeds() {
    let empty_all = empty_snapshot(&[]);
    let eligible_only = BTreeSet::from(["a.ts".to_string()]);
    assert!(rank_files_pagerank(&empty_all, &BTreeSet::new(), &eligible_only).is_empty());

    let non_empty = empty_snapshot(&["a.ts", "b.ts"]);
    assert!(rank_files_pagerank(&non_empty, &BTreeSet::new(), &BTreeSet::new()).is_empty());

    // Duplicate entries in `all_files` are deduplicated and unknown seeds fall back to global mode.
    let dup_snap = empty_snapshot(&["b.ts", "a.ts", "a.ts"]);
    let unknown_seeds = BTreeSet::from(["missing_seed.ts".to_string()]);
    let eligible = BTreeSet::from(["a.ts".to_string(), "b.ts".to_string()]);
    let ranked = rank_files_pagerank(&dup_snap, &unknown_seeds, &eligible);
    assert_eq!(ranked.len(), 2);
    assert!(ranked.iter().all(|n| !n.is_seed));
    assert!((ranked[0].score - 0.5).abs() < 1e-9);
    assert!((ranked[1].score - 0.5).abs() < 1e-9);
}

#[test]
fn pagerank_chain_matches_exact_damping_dangling_self_loops_and_tie_breakers() {
    // Unidirectional chain: a.ts -> b.ts -> c.ts (c.ts is dangling).
    let mut fwd: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut rev: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    fwd.insert("a.ts".into(), BTreeSet::from(["b.ts".to_string()]));
    fwd.insert("b.ts".into(), BTreeSet::from(["c.ts".to_string()]));
    // Unknown target outside `all_files` must be ignored and keep c.ts dangling.
    fwd.insert("c.ts".into(), BTreeSet::from(["outside.ts".to_string()]));
    rev.insert("b.ts".into(), BTreeSet::from(["a.ts".to_string()]));
    rev.insert("c.ts".into(), BTreeSet::from(["b.ts".to_string()]));

    let snap = FullDepGraphSnapshot {
        forward_edges: fwd.clone(),
        reverse_edges: rev.clone(),
        all_files: vec!["a.ts".into(), "b.ts".into(), "c.ts".into()],
        scanned_files: 3,
        scan_truncated: false,
    };
    let eligible: BTreeSet<String> = snap.all_files.iter().cloned().collect();
    let ranked = rank_files_pagerank(&snap, &BTreeSet::new(), &eligible);

    // Exact stationary values for DAMPING=0.85 on a->b->c:
    // r[b]=(1+d)*r[a], r[c]=(1+d+d^2)*r[a], sum = 1 + (1+d) + (1+d+d^2).
    let d = DAMPING;
    let denom = 1.0 + (1.0 + d) + (1.0 + d + d * d);
    let exp_a = 1.0 / denom;
    let exp_b = (1.0 + d) / denom;
    let exp_c = (1.0 + d + d * d) / denom;

    assert_eq!(
        ranked
            .iter()
            .map(|n| n.rel_path.as_str())
            .collect::<Vec<_>>(),
        vec!["c.ts", "b.ts", "a.ts"]
    );
    assert!((score_of(&ranked, "a.ts") - exp_a).abs() < 1e-5);
    assert!((score_of(&ranked, "b.ts") - exp_b).abs() < 1e-5);
    assert!((score_of(&ranked, "c.ts") - exp_c).abs() < 1e-5);
    let total_sum: f64 = ranked.iter().map(|n| n.score).sum();
    assert!((total_sum - 1.0).abs() < 1e-6);

    // Self-loops must leave PageRank scores identical.
    let mut loop_fwd = fwd;
    let mut loop_rev = rev;
    for node in ["a.ts", "b.ts", "c.ts"] {
        loop_fwd
            .entry(node.to_string())
            .or_default()
            .insert(node.to_string());
        loop_rev
            .entry(node.to_string())
            .or_default()
            .insert(node.to_string());
    }
    let loop_snap = FullDepGraphSnapshot {
        forward_edges: loop_fwd,
        reverse_edges: loop_rev,
        ..snap.clone()
    };
    let loop_ranked = rank_files_pagerank(&loop_snap, &BTreeSet::new(), &eligible);
    for node in ["a.ts", "b.ts", "c.ts"] {
        assert!(
            (score_of(&loop_ranked, node) - score_of(&ranked, node)).abs() < 1e-12,
            "self-loop altered score for {node}"
        );
    }

    // Eligible subset hides `a.ts` from output while preserving its mass contribution to `b.ts`/`c.ts`.
    let sub_eligible = BTreeSet::from(["b.ts".to_string(), "c.ts".to_string()]);
    let sub_ranked = rank_files_pagerank(&snap, &BTreeSet::new(), &sub_eligible);
    assert_eq!(sub_ranked.len(), 2);
    assert!((score_of(&sub_ranked, "c.ts") - exp_c).abs() < 1e-5);

    // Tie-breakers: equal score -> higher `in_degree` first -> lexicographical `rel_path` ascending.
    let tie_snap = FullDepGraphSnapshot {
        forward_edges: BTreeMap::from([("b.ts".to_string(), BTreeSet::from(["b.ts".to_string()]))]),
        reverse_edges: BTreeMap::from([("b.ts".to_string(), BTreeSet::from(["b.ts".to_string()]))]),
        all_files: vec!["z.ts".into(), "b.ts".into(), "a.ts".into()],
        scanned_files: 3,
        scan_truncated: false,
    };
    let tie_eligible: BTreeSet<String> = tie_snap.all_files.iter().cloned().collect();
    let tie_ranked = rank_files_pagerank(&tie_snap, &BTreeSet::new(), &tie_eligible);
    assert_eq!(
        tie_ranked
            .iter()
            .map(|n| n.rel_path.as_str())
            .collect::<Vec<_>>(),
        vec!["b.ts", "a.ts", "z.ts"]
    );
}

#[test]
fn pagerank_multi_seed_focus_reverse_edges_and_long_chain_convergence() {
    // 4-node multi-seed graph: s1 -> dep, importer -> s1, s2 isolated; seeds = {s1, s2}.
    let fwd = BTreeMap::from([
        ("s1.ts".to_string(), BTreeSet::from(["dep.ts".to_string()])),
        (
            "importer.ts".to_string(),
            BTreeSet::from(["s1.ts".to_string()]),
        ),
    ]);
    let rev = BTreeMap::from([
        ("dep.ts".to_string(), BTreeSet::from(["s1.ts".to_string()])),
        (
            "s1.ts".to_string(),
            BTreeSet::from(["importer.ts".to_string()]),
        ),
    ]);
    let snap = FullDepGraphSnapshot {
        forward_edges: fwd,
        reverse_edges: rev,
        all_files: vec![
            "s1.ts".into(),
            "s2.ts".into(),
            "dep.ts".into(),
            "importer.ts".into(),
        ],
        scanned_files: 4,
        scan_truncated: false,
    };
    let seeds = BTreeSet::from(["s1.ts".to_string(), "s2.ts".to_string()]);
    let eligible: BTreeSet<String> = snap.all_files.iter().cloned().collect();
    let ranked = rank_files_pagerank(&snap, &seeds, &eligible);

    // Exact multi-seed personalized PageRank with FOCUS_TELEPORT_WEIGHT=0.85, UNIFORM=0.15, REV=0.40:
    let uni = UNIFORM_TELEPORT_WEIGHT / 4.0;
    let t_s = uni + FOCUS_TELEPORT_WEIGHT / 2.0;
    let jump = (1.0 - DAMPING) / (1.0 - DAMPING * t_s);
    let exp_s2 = jump * t_s;
    let exp_s1 = (1.0 - exp_s2 - 2.0 * uni * jump) / (1.0 + DAMPING);
    let exp_dep = (DAMPING / (1.0 + FOCUS_REVERSE_EDGE_WEIGHT)) * exp_s1 + uni * jump;
    let exp_imp = (DAMPING * FOCUS_REVERSE_EDGE_WEIGHT / (1.0 + FOCUS_REVERSE_EDGE_WEIGHT))
        * exp_s1
        + uni * jump;

    // After 30 power iterations on the coupled s1 <-> {dep, importer} bipartite subgraph
    // (0.85^30 ~ 7.6e-3), scores converge within 5e-3 of the stationary solution while any
    // perturbation to DAMPING/FOCUS_TELEPORT_WEIGHT/UNIFORM_TELEPORT_WEIGHT/FOCUS_REVERSE_EDGE_WEIGHT
    // shifts scores by >= 2e-2.
    assert!((score_of(&ranked, "s1.ts") - exp_s1).abs() < 5e-3);
    assert!((score_of(&ranked, "s2.ts") - exp_s2).abs() < 1e-6);
    assert!((score_of(&ranked, "dep.ts") - exp_dep).abs() < 5e-3);
    assert!((score_of(&ranked, "importer.ts") - exp_imp).abs() < 5e-3);
    assert!(ranked.iter().filter(|n| n.is_seed).count() == 2);

    // Importer of seed must strictly outrank an unrelated node with equal global degrees.
    let cmp_snap = FullDepGraphSnapshot {
        forward_edges: BTreeMap::from([
            ("s.ts".to_string(), BTreeSet::from(["dep.ts".to_string()])),
            (
                "importer.ts".to_string(),
                BTreeSet::from(["s.ts".to_string()]),
            ),
            (
                "unrelated.ts".to_string(),
                BTreeSet::from(["other.ts".to_string()]),
            ),
        ]),
        reverse_edges: BTreeMap::from([
            ("dep.ts".to_string(), BTreeSet::from(["s.ts".to_string()])),
            (
                "s.ts".to_string(),
                BTreeSet::from(["importer.ts".to_string()]),
            ),
            (
                "other.ts".to_string(),
                BTreeSet::from(["unrelated.ts".to_string()]),
            ),
        ]),
        all_files: vec![
            "s.ts".into(),
            "dep.ts".into(),
            "importer.ts".into(),
            "unrelated.ts".into(),
            "other.ts".into(),
        ],
        scanned_files: 5,
        scan_truncated: false,
    };
    let cmp_eligible: BTreeSet<String> = cmp_snap.all_files.iter().cloned().collect();
    let cmp_ranked = rank_files_pagerank(
        &cmp_snap,
        &BTreeSet::from(["s.ts".to_string()]),
        &cmp_eligible,
    );
    assert!(
        score_of(&cmp_ranked, "importer.ts") > score_of(&cmp_ranked, "unrelated.ts"),
        "reverse-edge weight must boost seed importer over unrelated equal-degree node"
    );

    // Long 12-node directed chain strictly requires >10 iterations to produce monotonic order.
    let mut long_fwd = BTreeMap::new();
    let mut long_rev = BTreeMap::new();
    let mut long_files = Vec::new();
    for i in 0..12 {
        long_files.push(format!("n{i:02}.ts"));
    }
    for i in 0..11 {
        long_fwd.insert(
            format!("n{i:02}.ts"),
            BTreeSet::from([format!("n{:02}.ts", i + 1)]),
        );
        long_rev.insert(
            format!("n{:02}.ts", i + 1),
            BTreeSet::from([format!("n{i:02}.ts")]),
        );
    }
    let long_snap = FullDepGraphSnapshot {
        forward_edges: long_fwd,
        reverse_edges: long_rev,
        all_files: long_files.clone(),
        scanned_files: 12,
        scan_truncated: false,
    };
    let long_eligible: BTreeSet<String> = long_files.into_iter().collect();
    let long_ranked = rank_files_pagerank(&long_snap, &BTreeSet::new(), &long_eligible);
    for i in 0..11 {
        let prev = score_of(&long_ranked, &format!("n{i:02}.ts"));
        let next = score_of(&long_ranked, &format!("n{:02}.ts", i + 1));
        assert!(
            next > prev + 1e-6,
            "12-node chain failed convergence order at step {i}: {prev} vs {next}"
        );
    }
}

fn arb_extreme_map_budget() -> impl Strategy<Value = DualBudget> {
    prop_oneof![
        Just(DualBudget::new(0, 0)),
        Just(DualBudget::new(0, 64)),
        Just(DualBudget::new(64, 0)),
        (1usize..=64, 1usize..=64).prop_map(|(c, b)| DualBudget::new(c, b)),
        (8usize..=120, 200usize..=1200).prop_map(|(c, b)| DualBudget::new(c, b)),
        (200usize..=1200, 8usize..=120).prop_map(|(c, b)| DualBudget::new(c, b)),
        (120usize..=1600, 120usize..=1600).prop_map(|(c, b)| DualBudget::new(c, b)),
    ]
}

proptest! {
    #[test]
    fn prop_pagerank_invariants_finite_normalized_symmetric_and_deterministic(
        n_base in 1usize..=16,
        edges in proptest::collection::vec((0usize..18, 0usize..18), 0..48),
        seed_mask in proptest::collection::vec(any::<bool>(), 1..=18),
        include_extra_invalid_edge in any::<bool>(),
        include_unknown_seed in any::<bool>(),
    ) {
        // Construct `n_base` nodes plus 2 isomorphic twin nodes (`twin_a`, `twin_b`) sharing
        // identical connectivity and seed status (total up to 18 nodes).
        let mut all_files: Vec<String> = (0..n_base).map(|i| format!("m_{i:02}.ts")).collect();
        let twin_a = "twin_a.ts".to_string();
        let twin_b = "twin_b.ts".to_string();
        all_files.push(twin_a.clone());
        all_files.push(twin_b.clone());

        let mut fwd: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut rev: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let total_n = all_files.len();
        for (u_raw, v_raw) in edges {
            let u = u_raw % n_base;
            let v = v_raw % n_base;
            let u_name = all_files[u].clone();
            let v_name = all_files[v].clone();
            fwd.entry(u_name.clone()).or_default().insert(v_name.clone());
            rev.entry(v_name).or_default().insert(u_name);
        }
        // Connect twin_a and twin_b symmetrically to node 0 (and each other if n_base > 1).
        let hub = all_files[0].clone();
        for twin in [&twin_a, &twin_b] {
            fwd.entry(twin.clone()).or_default().insert(hub.clone());
            rev.entry(hub.clone()).or_default().insert(twin.clone());
            fwd.entry(hub.clone()).or_default().insert(twin.clone());
            rev.entry(twin.clone()).or_default().insert(hub.clone());
        }
        if include_extra_invalid_edge {
            fwd.entry(all_files[0].clone())
                .or_default()
                .insert("dangling_missing.ts".to_string());
        }

        let mut seeds = BTreeSet::new();
        for (i, &flag) in seed_mask.iter().take(n_base).enumerate() {
            if flag {
                seeds.insert(all_files[i].clone());
            }
        }
        if seed_mask.last().copied().unwrap_or(false) {
            seeds.insert(twin_a.clone());
            seeds.insert(twin_b.clone());
        }
        if include_unknown_seed {
            seeds.insert("missing_seed.ts".to_string());
        }

        let eligible: BTreeSet<String> = all_files.iter().cloned().collect();
        let snap = FullDepGraphSnapshot {
            forward_edges: fwd,
            reverse_edges: rev,
            all_files,
            scanned_files: total_n,
            scan_truncated: false,
        };

        let first = rank_files_pagerank(&snap, &seeds, &eligible);
        let second = rank_files_pagerank(&snap, &seeds, &eligible);

        prop_assert_eq!(first.len(), total_n);
        let sum: f64 = first.iter().map(|r| r.score).sum();
        prop_assert!(
            (0.999..=1.001).contains(&sum),
            "PageRank mass sum out of [0.999, 1.001]: {sum}"
        );
        for item in &first {
            prop_assert!(item.score.is_finite() && item.score >= 0.0);
        }

        // Twin symmetry check.
        let s_a = score_of(&first, &twin_a);
        let s_b = score_of(&first, &twin_b);
        prop_assert!(
            (s_a - s_b).abs() < 1e-9,
            "isomorphic twins diverged: {s_a} vs {s_b}"
        );

        // Strict deterministic sort & repeatable bit-exact output.
        for pair in first.windows(2) {
            let ord = pair[1]
                .score
                .total_cmp(&pair[0].score)
                .then_with(|| pair[1].in_degree.cmp(&pair[0].in_degree))
                .then_with(|| pair[0].rel_path.cmp(&pair[1].rel_path));
            prop_assert!(ord != std::cmp::Ordering::Greater);
        }
        let sig1: Vec<(String, u64)> = first
            .iter()
            .map(|r| (r.rel_path.clone(), r.score.to_bits()))
            .collect();
        let sig2: Vec<(String, u64)> = second
            .iter()
            .map(|r| (r.rel_path.clone(), r.score.to_bits()))
            .collect();
        prop_assert_eq!(sig1, sig2);
    }

    #[test]
    fn prop_render_repo_map_respects_extreme_dual_budgets(
        specs in proptest::collection::vec(
            (
                prop_oneof![
                    Just("fn 中文函数() -> bool".to_string()),
                    Just("export class 服务🚀 {}".to_string()),
                    any::<String>(),
                ],
                prop_oneof![
                    Just("中文函数".to_string()),
                    Just("服务🚀".to_string()),
                    any::<String>(),
                ],
                any::<bool>(),
            ),
            0..6
        ),
        mode_idx in 0usize..3,
        exported_only in any::<bool>(),
        scan_truncated in any::<bool>(),
        git_incomplete in any::<bool>(),
        budget in arb_extreme_map_budget(),
    ) {
        let entries: Vec<RenderedMapEntry> = specs
            .into_iter()
            .enumerate()
            .map(|(i, (sig, names, is_seed))| RenderedMapEntry {
                node: RankedNode {
                    rel_path: format!("src/模块_{i}.rs"),
                    score: 1.0 / ((i + 1) as f64),
                    in_degree: i,
                    out_degree: i + 1,
                    is_seed,
                },
                signatures: sig,
                names,
            })
            .collect();
        let mode = match mode_idx {
            0 => RepoMapMode::Auto,
            1 => RepoMapMode::Signatures,
            _ => RepoMapMode::Names,
        };
        let seed_count = entries.iter().filter(|e| e.node.is_seed).count();
        let out = render_repo_map(
            &RepoMapRenderInput {
                total_graph_files: entries.len() + 2,
                eligible_files: entries.len(),
                seed_count,
                mode,
                exported_only,
                scan_truncated,
                git_incomplete,
                entries: &entries,
            },
            budget,
        ).text;
        prop_assert!(
            out.chars().count() <= budget.chars && out.len() <= budget.bytes,
            "repo_map budget violated: chars={} > {} or bytes={} > {}",
            out.chars().count(),
            budget.chars,
            out.len(),
            budget.bytes
        );
    }
}
