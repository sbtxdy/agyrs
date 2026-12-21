//! Dependency graph edge extraction, BFS traversal, and iterative Tarjan SCC cycle detection.

use super::resolve::{ImportResolver, ResolvedImport};
use super::{DepDirection, DepGraphOpts, MAX_SCAN_FILES};
use crate::workspace_io::{read_bounded_text, rust_child_module_dir, rust_file_name_and_stem};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::parent_posix;
use agyrs_core::{AstAnalyzer, ImportedModule};
use rayon::prelude::*;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SEEDS_PER_SCC: usize = 5;

#[derive(Default, PartialEq, Eq)]
pub(crate) struct ResolvedFileEdges {
    pub locals: BTreeSet<String>,
    /// Local edges excluding structural Rust `mod` parent-to-child declarations, used for cycle detection.
    pub cycle_locals: BTreeSet<String>,
    pub externals: BTreeSet<String>,
}

struct ExtractedFileEdges {
    rel_path: String,
    edges: ResolvedFileEdges,
    unreadable: bool,
}

pub(super) struct BuiltDependencyGraph {
    pub forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub cycle_forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: BTreeMap<String, BTreeSet<String>>,
    pub external_edges: BTreeMap<String, BTreeSet<String>>,
    pub scanned_files: usize,
    pub scan_truncated: bool,
}

/// Shared by graph readers and `pack`. Writers use copy-on-write while readers exist.
#[derive(Debug, Clone, Default)]
pub(crate) struct FullDepGraphSnapshot {
    pub forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: BTreeMap<String, BTreeSet<String>>,
    pub all_files: Vec<String>,
    pub scanned_files: usize,
    pub scan_truncated: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DepGraphView<'a> {
    pub forward_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub cycle_forward_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub external_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub scanned_files: usize,
}

impl BuiltDependencyGraph {
    pub(super) fn as_view(&self) -> DepGraphView<'_> {
        DepGraphView {
            forward_edges: &self.forward_edges,
            cycle_forward_edges: &self.cycle_forward_edges,
            reverse_edges: &self.reverse_edges,
            external_edges: &self.external_edges,
            scanned_files: self.scanned_files,
        }
    }
}

pub(super) struct DetectedCycle {
    pub nodes: Vec<String>,
    pub touches_focus: bool,
}

pub(crate) fn resolve_imports_to_edges(
    rel_path: &str,
    imports: &[ImportedModule],
    resolver: &ImportResolver,
    collect_external: bool,
) -> ResolvedFileEdges {
    let mut out = ResolvedFileEdges::default();
    for imp in imports {
        let counts_for_cycle = imp.kind != "mod";
        match resolver.resolve(rel_path, imp) {
            ResolvedImport::Local(targets) => {
                for t in targets {
                    if counts_for_cycle {
                        out.cycle_locals.insert(t.clone());
                    }
                    out.locals.insert(t);
                }
            }
            ResolvedImport::External(ext) if collect_external && !ext.is_empty() => {
                out.externals.insert(ext);
            }
            ResolvedImport::External(_) => {}
        }
    }
    out
}

fn extract_edges_for_file(
    rel_path: &str,
    abs_path: &Path,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    collect_external: bool,
) -> ExtractedFileEdges {
    let edges = read_bounded_text(abs_path, MAX_SOURCE_FILE_BYTES).map(|raw_content| {
        let normalized = agyrs_core::encoding::normalize_crlf_cow(&raw_content);
        let imports = ast_analyzer.extract_imports(abs_path, &normalized);
        resolve_imports_to_edges(rel_path, &imports, resolver, collect_external)
    });

    ExtractedFileEdges {
        rel_path: rel_path.to_string(),
        unreadable: edges.is_none(),
        edges: edges.unwrap_or_default(),
    }
}

fn extract_batch_parallel(
    batch: &[(String, PathBuf)],
    focus_set: &HashSet<String>,
    include_external: bool,
    deadline: Instant,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
) -> (Vec<ExtractedFileEdges>, bool) {
    let extracted: Vec<ExtractedFileEdges> = batch
        .par_iter()
        .filter_map(|(rel, abs)| {
            if Instant::now() >= deadline {
                return None;
            }
            Some(extract_edges_for_file(
                rel,
                abs,
                ast_analyzer,
                resolver,
                include_external && focus_set.contains(rel),
            ))
        })
        .collect();
    let truncated = extracted.len() < batch.len() || extracted.iter().any(|file| file.unreadable);
    (extracted, truncated)
}

pub(super) fn build_dependency_graph(
    opts: &DepGraphOpts,
    focus_files: &[String],
    focus_set: &HashSet<String>,
    supported_list: Vec<(String, PathBuf)>,
    supported_abs_map: &HashMap<String, PathBuf>,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
) -> BuiltDependencyGraph {
    let mut forward_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut cycle_forward_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reverse_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut external_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut scan_truncated = resolver.manifest_io_error;
    let mut scanned_files = 0usize;

    if opts.direction == DepDirection::Deps {
        let mut parsed: HashSet<String> = HashSet::new();
        let mut frontier: Vec<String> = focus_files.to_vec();
        let max_hops = if opts.detect_cycles {
            usize::MAX
        } else {
            opts.depth
        };

        for _ in 0..max_hops {
            if frontier.is_empty() {
                break;
            }
            if Instant::now() >= opts.deadline || scanned_files >= MAX_SCAN_FILES {
                scan_truncated = true;
                break;
            }
            let remaining_cap = MAX_SCAN_FILES.saturating_sub(scanned_files);
            let mut batch: Vec<(String, PathBuf)> = Vec::new();
            for rel in &frontier {
                if !parsed.insert(rel.clone()) {
                    continue;
                }
                if let Some(abs) = supported_abs_map.get(rel) {
                    if batch.len() >= remaining_cap {
                        scan_truncated = true;
                        break;
                    }
                    batch.push((rel.clone(), abs.clone()));
                }
            }
            if batch.is_empty() {
                break;
            }

            let (extracted, trunc) = extract_batch_parallel(
                &batch,
                focus_set,
                opts.include_external,
                opts.deadline,
                ast_analyzer,
                resolver,
            );
            scan_truncated |= trunc;
            scanned_files += extracted.len();

            let mut next_frontier = Vec::new();
            for item in extracted {
                for dst in &item.edges.locals {
                    if !parsed.contains(dst)
                        && (!opts.exclude_tests || !is_test_path(Path::new(dst)))
                    {
                        next_frontier.push(dst.clone());
                    }
                }
                if opts.include_external && !item.edges.externals.is_empty() {
                    external_edges.insert(item.rel_path.clone(), item.edges.externals);
                }
                if opts.detect_cycles && !item.edges.cycle_locals.is_empty() {
                    cycle_forward_edges.insert(item.rel_path.clone(), item.edges.cycle_locals);
                }
                if !item.edges.locals.is_empty() {
                    forward_edges.insert(item.rel_path, item.edges.locals);
                }
            }
            frontier = next_frontier;
        }
    } else {
        let mut all_targets = supported_list;
        let mut in_list: HashSet<String> = all_targets.iter().map(|(r, _)| r.clone()).collect();
        for f in focus_files {
            if in_list.insert(f.clone())
                && let Some(abs) = supported_abs_map.get(f)
            {
                all_targets.push((f.clone(), abs.clone()));
            }
        }

        let (extracted, trunc) = extract_batch_parallel(
            &all_targets,
            focus_set,
            opts.include_external,
            opts.deadline,
            ast_analyzer,
            resolver,
        );
        scan_truncated |= trunc;
        scanned_files = extracted.len();

        for item in extracted {
            if opts.include_external && !item.edges.externals.is_empty() {
                external_edges.insert(item.rel_path.clone(), item.edges.externals);
            }
            for dst in &item.edges.locals {
                reverse_edges
                    .entry(dst.clone())
                    .or_default()
                    .insert(item.rel_path.clone());
            }
            if !item.edges.cycle_locals.is_empty() {
                cycle_forward_edges.insert(item.rel_path.clone(), item.edges.cycle_locals);
            }
            if !item.edges.locals.is_empty() {
                forward_edges.insert(item.rel_path, item.edges.locals);
            }
        }
    }

    BuiltDependencyGraph {
        forward_edges,
        cycle_forward_edges,
        reverse_edges,
        external_edges,
        scanned_files,
        scan_truncated,
    }
}

pub(super) fn bfs_layers(
    start: &str,
    adj: &BTreeMap<String, BTreeSet<String>>,
    max_depth: usize,
) -> Vec<Vec<String>> {
    let mut visited: HashSet<String> = HashSet::from([start.to_string()]);
    let mut frontier: Vec<String> = vec![start.to_string()];
    let mut layers: Vec<Vec<String>> = Vec::new();

    for _ in 0..max_depth {
        let mut next_set: BTreeSet<String> = BTreeSet::new();
        for node in &frontier {
            if let Some(neighbors) = adj.get(node) {
                for nb in neighbors {
                    if visited.insert(nb.clone()) {
                        next_set.insert(nb.clone());
                    }
                }
            }
        }
        if next_set.is_empty() {
            break;
        }
        let next_vec: Vec<String> = next_set.into_iter().collect();
        frontier = next_vec.clone();
        layers.push(next_vec);
    }

    layers
}

/// Iterative Tarjan's strongly connected components algorithm (stack-overflow-safe on deep graphs).
pub(crate) fn tarjan_scc(n: usize, adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut next_index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack = Vec::new();
    let mut sccs = Vec::new();

    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        let mut frames: Vec<(usize, usize)> = vec![(start, 0)];
        indices[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;

        while let Some(&(v, edge_idx)) = frames.last() {
            if edge_idx < adj[v].len() {
                let w = adj[v][edge_idx];
                if let Some(top) = frames.last_mut() {
                    top.1 += 1;
                }
                if indices[w] == usize::MAX {
                    indices[w] = next_index;
                    lowlink[w] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                if lowlink[v] == indices[v] {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    sccs.push(comp);
                }
                frames.pop();
                if let Some(&(parent, _)) = frames.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
            }
        }
    }

    sccs
}

fn canonical_rotate_cycle(mut cycle: Vec<usize>) -> Vec<usize> {
    if let Some((min_pos, _)) = cycle.iter().enumerate().min_by_key(|&(_, &v)| v) {
        cycle.rotate_left(min_pos);
    }
    cycle
}

fn bfs_visit(
    seeds: &[String],
    adj: &BTreeMap<String, BTreeSet<String>>,
    max_depth: usize,
    mut visit: impl FnMut(&str, usize),
) {
    let mut visited = HashSet::new();
    let mut frontier = Vec::new();
    for seed in seeds {
        if visited.insert(seed) {
            visit(seed, 0);
            frontier.push(seed);
        }
    }
    for depth in 1..=max_depth {
        let mut next_frontier = Vec::new();
        for cur in frontier {
            if let Some(neighbors) = adj.get(cur) {
                for nb in neighbors {
                    if visited.insert(nb) {
                        visit(nb, depth);
                        next_frontier.push(nb);
                    }
                }
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }
}

pub(crate) fn reverse_distances(
    seeds: &[String],
    edges: &BTreeMap<String, BTreeSet<String>>,
    depth: usize,
) -> HashMap<String, usize> {
    let mut distances = HashMap::new();
    bfs_visit(seeds, edges, depth, |path, hops| {
        distances.insert(path.to_owned(), hops);
    });
    distances
}

pub(super) fn collect_relevant_nodes(
    focus_files: &[String],
    direction: DepDirection,
    graph: DepGraphView<'_>,
) -> HashSet<String> {
    let mut relevant = HashSet::new();
    let mut collect = |path: &str, _| {
        relevant.insert(path.to_owned());
    };
    if direction.include_deps() {
        bfs_visit(focus_files, graph.forward_edges, usize::MAX, &mut collect);
    }
    if direction.include_rdeps() {
        bfs_visit(focus_files, graph.reverse_edges, usize::MAX, collect);
    }
    relevant
}

pub(super) fn collect_deps_within_depth(
    focus_files: &[String],
    direction: DepDirection,
    depth: usize,
    graph: DepGraphView<'_>,
) -> HashSet<String> {
    let mut out = HashSet::new();
    if direction.include_deps() {
        bfs_visit(focus_files, graph.forward_edges, depth, |path, _| {
            out.insert(path.to_owned());
        });
    }
    out
}

/// Returns true if `child` is a direct Rust child submodule of `parent`.
pub(crate) fn is_rust_direct_parent_child(parent: &str, child: &str) -> bool {
    if parent == child || !parent.ends_with(".rs") || !child.ends_with(".rs") {
        return false;
    }
    let Some(expected_child_dir) = rust_child_module_dir(parent) else {
        return false;
    };
    let c_dir = parent_posix(child);
    let (c_name, _) = rust_file_name_and_stem(child);
    if c_dir == expected_child_dir && !matches!(c_name, "lib.rs" | "main.rs" | "mod.rs") {
        return true;
    }
    c_name == "mod.rs" && !c_dir.is_empty() && parent_posix(c_dir) == expected_child_dir
}

fn is_rust_structural_parent_child_pair(a: &str, b: &str) -> bool {
    is_rust_direct_parent_child(a, b) || is_rust_direct_parent_child(b, a)
}

fn shortest_cycle_from(
    seed: usize,
    comp_set: &HashSet<usize>,
    adj: &[Vec<usize>],
    nodes: &[String],
) -> Option<Vec<usize>> {
    let mut parent: HashMap<usize, usize> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();

    for &nb in &adj[seed] {
        if !comp_set.contains(&nb) {
            continue;
        }
        if nb == seed {
            return Some(vec![seed]);
        }
        if let Entry::Vacant(e) = parent.entry(nb) {
            e.insert(seed);
            queue.push_back(nb);
        }
    }

    while let Some(cur) = queue.pop_front() {
        for &nb in &adj[cur] {
            if !comp_set.contains(&nb) {
                continue;
            }
            if nb == seed {
                let mut rev_path = vec![cur];
                let mut back = cur;
                while let Some(&p) = parent.get(&back) {
                    if p == seed {
                        break;
                    }
                    rev_path.push(p);
                    back = p;
                }
                rev_path.push(seed);
                rev_path.reverse();
                if rev_path.len() == 2
                    && is_rust_structural_parent_child_pair(
                        &nodes[rev_path[0]],
                        &nodes[rev_path[1]],
                    )
                {
                    continue;
                }
                return Some(canonical_rotate_cycle(rev_path));
            }
            if let Entry::Vacant(e) = parent.entry(nb) {
                e.insert(cur);
                queue.push_back(nb);
            }
        }
    }
    None
}

pub(super) fn detect_graph_cycles(
    forward_edges: &BTreeMap<String, BTreeSet<String>>,
    focus_set: &HashSet<String>,
    relevant_nodes: &HashSet<String>,
    deps_within_depth: &HashSet<String>,
) -> Vec<DetectedCycle> {
    let mut all_nodes_set: BTreeSet<String> = BTreeSet::new();
    for (src, targets) in forward_edges {
        if !relevant_nodes.contains(src) {
            continue;
        }
        let mut has_relevant_dst = false;
        for dst in targets {
            if relevant_nodes.contains(dst) {
                all_nodes_set.insert(dst.clone());
                has_relevant_dst = true;
            }
        }
        if has_relevant_dst {
            all_nodes_set.insert(src.clone());
        }
    }
    if all_nodes_set.is_empty() {
        return Vec::new();
    }

    let nodes: Vec<String> = all_nodes_set.into_iter().collect();
    let idx_map: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), i))
        .collect();

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (src, targets) in forward_edges {
        let Some(&u) = idx_map.get(src.as_str()) else {
            continue;
        };
        for dst in targets {
            if let Some(&v) = idx_map.get(dst.as_str()) {
                adj[u].push(v);
            }
        }
        adj[u].sort_unstable();
        adj[u].dedup();
    }

    let mut canonical_cycles: BTreeSet<Vec<usize>> = BTreeSet::new();
    for mut comp in tarjan_scc(nodes.len(), &adj) {
        if comp.len() == 1 {
            let v = comp[0];
            if adj[v].contains(&v) {
                canonical_cycles.insert(vec![v]);
            }
            continue;
        }
        comp.sort_unstable();
        let in_scope = comp.iter().any(|&v| {
            focus_set.contains(&nodes[v])
                || (!deps_within_depth.is_empty() && deps_within_depth.contains(&nodes[v]))
        });
        if !in_scope {
            continue;
        }
        let comp_set: HashSet<usize> = comp.iter().copied().collect();

        let mut seeds: Vec<usize> = comp
            .iter()
            .copied()
            .filter(|&v| focus_set.contains(&nodes[v]))
            .take(MAX_SEEDS_PER_SCC - 1)
            .collect();
        if !seeds.contains(&comp[0]) {
            seeds.push(comp[0]);
        }
        if comp.len() > 2 && seeds.len() < MAX_SEEDS_PER_SCC {
            for &v in &comp {
                let (fname, _) = rust_file_name_and_stem(&nodes[v]);
                if !seeds.contains(&v) && !matches!(fname, "lib.rs" | "main.rs" | "mod.rs") {
                    seeds.push(v);
                    if seeds.len() >= MAX_SEEDS_PER_SCC {
                        break;
                    }
                }
            }
        }

        for seed in seeds {
            if let Some(cyc) = shortest_cycle_from(seed, &comp_set, &adj, &nodes) {
                canonical_cycles.insert(cyc);
            }
        }
    }

    let mut out: Vec<DetectedCycle> = canonical_cycles
        .into_iter()
        .filter_map(|indices| {
            let path_nodes: Vec<String> = indices.iter().map(|&i| nodes[i].clone()).collect();
            if path_nodes.len() == 2
                && is_rust_structural_parent_child_pair(&path_nodes[0], &path_nodes[1])
            {
                return None;
            }
            let touches_focus = path_nodes.iter().any(|n| focus_set.contains(n));
            let within_focus_deps = !deps_within_depth.is_empty()
                && path_nodes.iter().all(|n| deps_within_depth.contains(n));
            (touches_focus || within_focus_deps).then_some(DetectedCycle {
                nodes: path_nodes,
                touches_focus,
            })
        })
        .collect();

    out.sort_by(|a, b| {
        b.touches_focus
            .cmp(&a.touches_focus)
            .then_with(|| a.nodes.len().cmp(&b.nodes.len()))
            .then_with(|| a.nodes.cmp(&b.nodes))
    });
    out
}
