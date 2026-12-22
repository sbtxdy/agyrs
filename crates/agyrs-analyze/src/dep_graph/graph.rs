//! Dependency graph edge extraction, BFS traversal, and iterative Tarjan SCC cycle detection.

use super::resolve::js_ts::is_ts_source;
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
    project_imports: Vec<ImportedModule>,
}

pub(super) struct BuiltDependencyGraph {
    pub projects: ProjectScopes,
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
    pub projects: ProjectScopes,
    pub forward_edges: BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: BTreeMap<String, BTreeSet<String>>,
    pub all_files: Vec<String>,
    pub scanned_files: usize,
    pub scan_truncated: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DepGraphView<'a> {
    pub projects: &'a ProjectScopes,
    pub forward_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub cycle_forward_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub reverse_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub external_edges: &'a BTreeMap<String, BTreeSet<String>>,
    pub scanned_files: usize,
}

impl BuiltDependencyGraph {
    pub(super) fn as_view(&self) -> DepGraphView<'_> {
        DepGraphView {
            projects: &self.projects,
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
    collect_edges(imports, collect_external, |imp| {
        resolver.resolve(rel_path, imp)
    })
}

fn collect_edges(
    imports: &[ImportedModule],
    collect_external: bool,
    resolve: impl Fn(&ImportedModule) -> ResolvedImport,
) -> ResolvedFileEdges {
    let mut out = ResolvedFileEdges::default();
    for imp in imports {
        let counts_for_cycle = imp.kind != "mod";
        match resolve(imp) {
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

/// A shared module may resolve one specifier to different files in different
/// projects. Keep the union for the repository snapshot, and carry the incoming
/// project set across shared modules when following a particular path.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectScopes {
    owners: HashMap<String, u128>,
    targets: HashMap<String, HashMap<String, u128>>,
}

impl ProjectScopes {
    pub(super) fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    fn follow(&self, from: &str, to: &str, active: u128, reverse: bool) -> u128 {
        if self.is_empty() {
            return u128::MAX;
        }
        let (source, target) = if reverse { (to, from) } else { (from, to) };
        let edge = self
            .targets
            .get(source)
            .and_then(|targets| targets.get(target))
            .or_else(|| self.owners.get(source))
            .copied()
            .unwrap_or(u128::MAX);
        let possible = active & edge;
        if possible == 0
            || self
                .owners
                .get(to)
                .is_some_and(|mask| mask.count_ones() > 1)
        {
            possible
        } else {
            // A file with a unique owner starts its own resolution context.
            u128::MAX
        }
    }
}

#[derive(Default)]
pub(crate) struct ProjectResolution {
    pub updates: HashMap<String, ResolvedFileEdges>,
    pub scopes: ProjectScopes,
}

impl ProjectResolution {
    fn record(&mut self, source: String, previous: u128, project: u128, edges: ResolvedFileEdges) {
        let Some(existing) = self.updates.get_mut(&source) else {
            self.updates.insert(source, edges);
            return;
        };
        let targets = self.scopes.targets.entry(source).or_insert_with(|| {
            existing
                .locals
                .iter()
                .map(|t| (t.clone(), previous))
                .collect()
        });
        for target in &edges.locals {
            *targets.entry(target.clone()).or_default() |= project;
        }
        existing.locals.extend(edges.locals);
        existing.cycle_locals.extend(edges.cycle_locals);
        existing.externals.extend(edges.externals);
    }
}

/// files/include identify roots. Propagate their projects to non-root modules,
/// revisiting a shared module once per project, including through relative hops.
pub(crate) fn indirect_ts_edges<'a>(
    resolver: &ImportResolver,
    files: impl Iterator<Item = (&'a str, &'a ResolvedFileEdges, &'a [ImportedModule])>,
) -> ProjectResolution {
    let mut owners = HashMap::new();
    let mut pending = HashMap::new();
    let mut roots = Vec::new();
    let mut queue = VecDeque::new();
    for (source, edges, imports) in files {
        if !is_ts_source(source) {
            continue;
        }
        let eligible = match resolver.ts_projects(source) {
            Some((project, mask)) if mask.is_power_of_two() => {
                owners.insert(source, mask);
                roots.push((project, &edges.locals));
                continue;
            }
            Some((project, mask)) => {
                // Resolve the default root, but let an importing entry select
                // another equally applicable project for this shared source.
                queue.push_back((source.to_owned(), project));
                Some(mask)
            }
            None => None,
        };
        pending.insert(source, (edges, imports, eligible));
    }
    let mut result = ProjectResolution::default();
    if !pending.values().any(|(_, imports, _)| !imports.is_empty()) {
        return result;
    }
    for (project, targets) in roots {
        queue.extend(targets.iter().map(|target| (target.clone(), project)));
    }
    while let Some((path, project)) = queue.pop_front() {
        let Some((&source, &(edges, imports, eligible))) = pending.get_key_value(path.as_str())
        else {
            continue;
        };
        let reached = owners.entry(source).or_default();
        let mask = project.mask();
        if *reached & mask != 0
            || !eligible.map_or_else(
                || project.accepts_dependency(source),
                |allowed| allowed & mask != 0,
            )
        {
            continue;
        }
        let previous = *reached;
        *reached |= mask;
        let resolved = (!imports.is_empty()).then(|| {
            collect_edges(imports, true, |imp| {
                resolver.resolve_js_ts(source, &imp.specifier, Some(project))
            })
        });
        let targets = &resolved.as_ref().unwrap_or(edges).locals;
        queue.extend(targets.iter().map(|target| (target.clone(), project)));
        if let Some(resolved) = resolved {
            result.record(path, previous, mask, resolved);
        }
    }
    // Removing the last importing edge must also clear previously cached aliases.
    for (source, (_, imports, _)) in pending {
        if !imports.is_empty() && !result.updates.contains_key(source) {
            result.updates.insert(
                source.to_owned(),
                resolve_imports_to_edges(source, imports, resolver, true),
            );
        }
    }
    if !result.scopes.targets.is_empty() {
        result.scopes.owners = owners
            .into_iter()
            .filter(|(_, mask)| *mask != 0)
            .map(|(source, mask)| (source.to_owned(), mask))
            .collect();
    }
    result
}

fn extract_edges_for_file(
    rel_path: &str,
    abs_path: &Path,
    ast_analyzer: &dyn AstAnalyzer,
    resolver: &ImportResolver,
    collect_external: bool,
) -> ExtractedFileEdges {
    let mut project_imports = Vec::new();
    let edges = read_bounded_text(abs_path, MAX_SOURCE_FILE_BYTES).map(|raw_content| {
        let normalized = agyrs_core::encoding::normalize_crlf_cow(&raw_content);
        let imports = ast_analyzer.extract_imports(abs_path, &normalized);
        let edges = resolve_imports_to_edges(rel_path, &imports, resolver, collect_external);
        if resolver.needs_ts_project(rel_path, &imports) {
            project_imports = imports;
        }
        edges
    });

    ExtractedFileEdges {
        rel_path: rel_path.to_string(),
        unreadable: edges.is_none(),
        edges: edges.unwrap_or_default(),
        project_imports,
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
    let mut projects = ProjectResolution::default();
    let mut scan_truncated = resolver.manifest_io_error;
    let mut scanned_files = 0usize;

    let mut full_scan = opts.direction != DepDirection::Deps;
    if !full_scan {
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
            if extracted
                .iter()
                .any(|file| !file.project_imports.is_empty())
            {
                // The source's project can only be established from its importers.
                full_scan = true;
                break;
            }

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
    }
    if full_scan {
        let mut all_targets = supported_list;
        if opts.direction == DepDirection::Deps {
            forward_edges.clear();
            cycle_forward_edges.clear();
            external_edges.clear();
            let mut paths: Vec<_> = supported_abs_map.keys().collect();
            paths.sort_unstable();
            scan_truncated |= paths.len() > MAX_SCAN_FILES;
            all_targets.extend(
                paths
                    .into_iter()
                    .take(MAX_SCAN_FILES)
                    .map(|rel| (rel.clone(), supported_abs_map[rel].clone())),
            );
        }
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
        if extracted
            .iter()
            .any(|item| !item.project_imports.is_empty())
        {
            projects = indirect_ts_edges(
                resolver,
                extracted.iter().map(|item| {
                    (
                        item.rel_path.as_str(),
                        &item.edges,
                        item.project_imports.as_slice(),
                    )
                }),
            );
        }
        for mut item in extracted {
            if let Some(edges) = projects.updates.remove(&item.rel_path) {
                item.edges = edges;
            }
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
        projects: projects.scopes,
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
    graph: DepGraphView<'_>,
    direction: DepDirection,
    max_depth: usize,
) -> Vec<Vec<String>> {
    let mut layers: Vec<Vec<String>> = Vec::new();
    bfs_visit(
        [start],
        direction.include_deps().then_some(graph.forward_edges),
        direction.include_rdeps().then_some(graph.reverse_edges),
        graph.projects,
        max_depth,
        |path, depth| {
            if depth > 0 {
                if depth > layers.len() {
                    layers.resize_with(depth, Vec::new);
                }
                layers[depth - 1].push(path.to_owned());
            }
        },
    );
    for layer in &mut layers {
        layer.sort_unstable();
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

/// A path can reach a shared module again through a different project. Expand
/// only the new project bits, and report the shortest distance just once.
pub(super) fn bfs_visit<'a>(
    seeds: impl IntoIterator<Item = &'a str>,
    forward: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    reverse: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    projects: &ProjectScopes,
    max_depth: usize,
    mut visit: impl FnMut(&str, usize),
) -> HashMap<&'a str, u128> {
    let mut visited = HashMap::new();
    let mut frontier = Vec::new();
    for seed in seeds {
        if visited.insert(seed, u128::MAX).is_none() {
            visit(seed, 0);
            frontier.push((seed, u128::MAX));
        }
    }
    for depth in 1..=max_depth {
        let mut next_frontier = Vec::new();
        for (current, active) in frontier {
            for (edges, reversed) in [(forward, false), (reverse, true)] {
                let Some(neighbors) = edges.and_then(|map| map.get(current)) else {
                    continue;
                };
                for neighbor in neighbors {
                    let possible = projects.follow(current, neighbor, active, reversed);
                    if possible == 0 {
                        continue;
                    }
                    let seen = visited.entry(neighbor.as_str()).or_default();
                    let fresh = possible & !*seen;
                    if fresh != 0 {
                        if *seen == 0 {
                            visit(neighbor, depth);
                        }
                        *seen |= fresh;
                        next_frontier.push((neighbor.as_str(), fresh));
                    }
                }
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }
    visited
}

pub(crate) fn reverse_distances(
    seeds: &[String],
    edges: &BTreeMap<String, BTreeSet<String>>,
    projects: &ProjectScopes,
    depth: usize,
) -> HashMap<String, usize> {
    let mut distances = HashMap::new();
    bfs_visit(
        seeds.iter().map(String::as_str),
        None,
        Some(edges),
        projects,
        depth,
        |path, hops| {
            distances.insert(path.to_owned(), hops);
        },
    );
    distances
}

pub(super) fn collect_relevant_nodes<'a>(
    focus_files: &'a [String],
    direction: DepDirection,
    graph: DepGraphView<'a>,
) -> HashMap<&'a str, u128> {
    let mut relevant = HashMap::new();
    let seeds = focus_files.iter().map(String::as_str);
    if direction.include_deps() {
        relevant = bfs_visit(
            seeds.clone(),
            Some(graph.forward_edges),
            None,
            graph.projects,
            usize::MAX,
            |_, _| {},
        );
    }
    if direction.include_rdeps() {
        let reverse = bfs_visit(
            seeds,
            None,
            Some(graph.reverse_edges),
            graph.projects,
            usize::MAX,
            |_, _| {},
        );
        for (path, projects) in reverse {
            *relevant.entry(path).or_default() |= projects;
        }
    }
    relevant
}

/// Keep each entry's closure separate so multiple focus paths cannot combine
/// partial reachability into a cycle that lies beyond every entry's depth.
pub(super) fn collect_deps_within_depth(
    focus_files: &[String],
    direction: DepDirection,
    depth: usize,
    graph: DepGraphView<'_>,
) -> Vec<HashSet<String>> {
    focus_files
        .iter()
        .map(|focus| {
            let mut out = HashSet::new();
            let seed = std::iter::once(focus.as_str());
            bfs_visit(
                seed,
                direction.include_deps().then_some(graph.forward_edges),
                None,
                graph.projects,
                depth,
                |path, hops| {
                    if hops > 0 {
                        out.insert(path.to_owned());
                    }
                },
            );
            out
        })
        .collect()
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

/// A shared source needs one vertex per reachable project. Otherwise SCCs
/// can splice mutually exclusive edges from two different compilations.
fn cycle_adjacency(
    graph: DepGraphView<'_>,
    relevant: &HashMap<&str, u128>,
) -> (Vec<String>, Vec<Vec<usize>>) {
    let mut names = BTreeSet::new();
    for (src, targets) in graph.cycle_forward_edges {
        if relevant.contains_key(src.as_str()) {
            for dst in targets {
                if relevant.contains_key(dst.as_str()) {
                    names.insert(src.as_str());
                    names.insert(dst.as_str());
                }
            }
        }
    }
    let mut nodes = Vec::with_capacity(names.len());
    let mut active = Vec::with_capacity(names.len());
    let mut indices = HashMap::with_capacity(names.len());
    for name in names {
        let start = nodes.len();
        if let Some(owners) = graph
            .projects
            .owners
            .get(name)
            .filter(|mask| mask.count_ones() > 1)
        {
            let mut projects = relevant[name] & owners;
            while projects != 0 {
                let project = 1u128 << projects.trailing_zeros();
                nodes.push(name.to_owned());
                active.push(project);
                projects ^= project;
            }
        } else {
            nodes.push(name.to_owned());
            active.push(u128::MAX);
        }
        indices.insert(name, start..nodes.len());
    }
    let mut adj = vec![Vec::new(); nodes.len()];
    for (u, source) in nodes.iter().enumerate() {
        let Some(targets) = graph.cycle_forward_edges.get(source) else {
            continue;
        };
        for target in targets {
            if let Some(range) = indices.get(target.as_str()) {
                let allowed = graph.projects.follow(source, target, active[u], false);
                adj[u].extend(range.clone().filter(|&v| allowed & active[v] != 0));
            }
        }
    }
    (nodes, adj)
}

pub(super) fn detect_graph_cycles(
    graph: DepGraphView<'_>,
    focus_set: &HashSet<String>,
    relevant_nodes: &HashMap<&str, u128>,
    deps_within_depth: &[HashSet<String>],
) -> Vec<DetectedCycle> {
    let (nodes, adj) = cycle_adjacency(graph, relevant_nodes);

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
                || deps_within_depth
                    .iter()
                    .any(|reachable| reachable.contains(&nodes[v]))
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
            let within_focus_deps = deps_within_depth
                .iter()
                .any(|reachable| path_nodes.iter().all(|n| reachable.contains(n)));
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
    out.dedup_by(|a, b| a.nodes == b.nodes);
    out
}
