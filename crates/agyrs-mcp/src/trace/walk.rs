use super::{Graph, Instant, LspManager, Request, ToolOutput, label};
use crate::ipc::broker::{self, Semantic};
use crate::lsp_tools::read_text_for_lsp;
use agyrs_analyze::trace::Edge;
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::rev::content_rev;
use agyrs_lsp::{CallTarget, LspError};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

const LSP_REQUESTS: usize = 12;

#[derive(Clone, Copy)]
struct Step {
    source: usize,
    target: usize,
    line: Option<usize>,
    via_closure: bool,
    depth: usize,
}

impl Step {
    fn render(self, graph: &Graph, reverse: bool, suffix: &str) -> String {
        let (from, to) = if reverse {
            (self.target, self.source)
        } else {
            (self.source, self.target)
        };
        let evidence = match self.line {
            Some(line) => format!("[static] L{line}"),
            None => "[semantic]".into(),
        };
        let deferred = if self.via_closure {
            " [via_closure]"
        } else {
            ""
        };
        format!(
            "{} {evidence}{deferred} {} -> {}{suffix}",
            self.depth,
            label(graph, from),
            label(graph, to)
        )
    }
}

fn path_key(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    path.to_ascii_lowercase()
}

struct Evidence<'graph> {
    graph: &'graph Graph,
    files: HashMap<String, usize>,
    locations: BTreeMap<(usize, bool, usize, usize), Option<usize>>,
    remaining: Option<usize>,
    issues: BTreeSet<&'static str>,
    semantic: bool,
}

impl<'graph> Evidence<'graph> {
    fn new(graph: &'graph Graph, request: &Request) -> Self {
        let mut files = HashMap::new();
        let mut locations = BTreeMap::new();
        if request.semantic {
            for (index, file) in graph.sources.iter().enumerate() {
                files.insert(path_key(&file.path), index);
            }
            for (index, function) in graph.functions.iter().enumerate() {
                let def = &function.definition;
                for (utf16, col) in [(false, def.byte_column0), (true, function.utf16_column0)] {
                    locations
                        .entry((function.file, utf16, def.line, col))
                        .and_modify(|location| *location = None)
                        .or_insert(Some(index));
                }
            }
        }
        let mut issues = BTreeSet::new();
        if graph.partial {
            issues.insert(if graph.missing_grammars.is_empty() {
                "workspace scan incomplete (unowned callbacks, read, syntax or size limit)"
            } else {
                "workspace scan incomplete"
            });
        }
        if request.reverse {
            issues.extend(&graph.reverse_issues);
        }
        Self {
            graph,
            files,
            locations,
            remaining: request.semantic.then_some(LSP_REQUESTS),
            issues,
            semantic: false,
        }
    }

    fn match_target(&self, target: &CallTarget) -> Option<usize> {
        let file = *self.files.get(&path_key(&target.path))?;
        let start = (file, target.utf16, target.line, target.column0);
        let Some((line, column)) = target
            .selection_end
            .filter(|end| *end > (target.line, target.column0))
        else {
            return self.locations.get(&start).copied().flatten();
        };
        let mut matches = self
            .locations
            .range(start..(file, target.utf16, line, column));
        let (_, found) = matches.next()?;
        matches.next().is_none().then_some(*found).flatten()
    }

    async fn hierarchy(
        &mut self,
        request: &Request,
        index: usize,
        manager: &LspManager,
    ) -> BTreeSet<usize> {
        let mut targets = BTreeSet::new();
        let Some(remaining) = self.remaining.take() else {
            return targets;
        };
        if remaining == 0 {
            self.issues.insert("Call Hierarchy budget exhausted");
            return targets;
        }
        let function = &self.graph.functions[index];
        let source = &self.graph.sources[function.file];
        let def = &function.definition;
        let position = ((def.line - 1) as u32, def.byte_column0 as u32);
        let timeout = request.deadline.saturating_duration_since(Instant::now());
        let query = async {
            let op = Semantic::Hierarchy {
                position,
                revision: source.revision.clone(),
                incoming: request.reverse,
                budget: timeout,
            };
            match broker::semantic(manager, &source.root, &source.path, op).await {
                Some(reply) => reply,
                None => {
                    manager
                        .call_hierarchy_at(
                            &source.path,
                            (position, &source.revision),
                            &source.root,
                            request.reverse,
                            timeout,
                        )
                        .await
                }
            }
        };
        match tokio::time::timeout(timeout, query).await {
            Ok(Ok(hierarchy)) => {
                self.remaining = Some(remaining - 1);
                self.semantic = true;
                if hierarchy.partial {
                    self.issues.insert("incomplete Call Hierarchy response");
                }
                for target in hierarchy.targets {
                    if let Some(target) = self.match_target(&target) {
                        targets.insert(target);
                    } else {
                        self.issues
                            .insert("unmatched or external LSP calls skipped");
                    }
                }
            }
            Ok(Err(LspError::Disabled)) => {
                self.issues.insert("LSP disabled; static fallback");
            }
            Ok(Err(LspError::Timeout { .. })) | Err(_) => {
                self.issues
                    .insert("Call Hierarchy timed out; static fallback");
            }
            Ok(Err(_)) => {
                self.issues
                    .insert("Call Hierarchy unavailable; static fallback");
            }
        }
        targets
    }
}

/// Call Hierarchy identifies targets, while the AST distinguishes direct and
/// deferred call sites. Keep each observed kind once, in direct-first order.
fn semantic_edges(targets: &BTreeSet<usize>, edges: &[Edge]) -> BTreeSet<(usize, bool)> {
    let mut confirmed = BTreeSet::new();
    if targets.is_empty() {
        return confirmed;
    }
    let mut unmatched = targets.clone();
    for edge in edges {
        if targets.contains(&edge.target) {
            confirmed.insert((edge.target, edge.via_closure));
            unmatched.remove(&edge.target);
        }
    }
    confirmed.extend(unmatched.into_iter().map(|target| (target, false)));
    confirmed
}

fn ancestor(parents: &HashMap<usize, Step>, mut node: usize, target: usize) -> bool {
    loop {
        if node == target {
            return true;
        }
        let Some(step) = parents.get(&node) else {
            return false;
        };
        node = step.source;
    }
}

/// Expand one complete BFS layer at a time. The first intersection of the
/// two visited sets is a shortest path. Both frontiers spend the same budget.
fn static_path(
    graph: &Graph,
    request: &Request,
    start: usize,
    end: usize,
    visited: &mut HashSet<usize>,
    parents: &mut HashMap<usize, Step>,
    issues: &mut BTreeSet<&'static str>,
) {
    if start == end {
        return;
    }
    let mut left = vec![start];
    let mut right = vec![end];
    let mut reached = HashSet::from([end]);
    let mut successors = HashMap::<usize, Step>::new();
    let mut examined = 0;
    for level in 0..request.depth {
        if left.is_empty() || right.is_empty() {
            return;
        }
        // The shared max_results budget charges edges. A single popular target
        // can have more incoming edges than the entire forward layer.
        let outgoing: usize = left
            .iter()
            .map(|&id| graph.functions[id].outgoing.len())
            .sum();
        let incoming: usize = right
            .iter()
            .map(|&id| graph.functions[id].incoming.len())
            .sum();
        let reverse = incoming < outgoing || (incoming == outgoing && level % 2 == 1);
        let frontier = if reverse { &mut right } else { &mut left };
        for current in std::mem::take(frontier) {
            if Instant::now() >= request.deadline {
                issues.insert("trace timed out");
                return;
            }
            let node = &graph.functions[current];
            let edges = if reverse {
                &node.incoming
            } else {
                issues.extend(&node.issues);
                &node.outgoing
            };
            for edge in edges {
                if examined == request.limit {
                    issues.insert("max_results reached");
                    return;
                }
                examined += 1;
                let next = edge.target;
                let (source, target) = if reverse {
                    (next, current)
                } else {
                    (current, next)
                };
                let step = Step {
                    source,
                    target,
                    line: Some(edge.line),
                    via_closure: edge.via_closure,
                    depth: level + 1,
                };
                if reverse {
                    if !reached.insert(next) {
                        continue;
                    }
                    successors.insert(next, step);
                } else {
                    if !visited.insert(next) {
                        continue;
                    }
                    parents.insert(next, step);
                }
                if visited.contains(&next) && reached.contains(&next) {
                    let mut cursor = next;
                    while let Some(&step) = successors.get(&cursor) {
                        // Only the chosen reverse suffix contributes caller issues.
                        issues.extend(&graph.functions[step.source].issues);
                        parents.insert(step.target, step);
                        visited.insert(step.target);
                        cursor = step.target;
                    }
                    return;
                }
                frontier.push(next);
            }
        }
        if reverse && right.is_empty() {
            issues.extend(&graph.reverse_issues);
            for &caller in &left {
                issues.extend(&graph.functions[caller].issues);
            }
        }
    }
    if !left.is_empty() && !right.is_empty() {
        issues.insert("max_depth reached");
    }
}

pub(super) async fn trace(
    graph: &Graph,
    request: &Request,
    start: usize,
    target: Option<usize>,
    manager: &LspManager,
) -> Result<ToolOutput, String> {
    let started = Instant::now();
    let mut evidence = Evidence::new(graph, request);
    let mut queue = VecDeque::new();
    let mut visited = HashSet::from([start]);
    let mut parents = HashMap::new();
    let mut lines = Vec::new();
    let mut examined = 0;
    if !request.semantic
        && let Some(end) = target
    {
        static_path(
            graph,
            request,
            start,
            end,
            &mut visited,
            &mut parents,
            &mut evidence.issues,
        );
    } else {
        queue.push_back((start, 0));
    }
    'walk: while let Some((current, depth)) = queue.pop_front() {
        if target == Some(current) {
            break;
        }
        if Instant::now() >= request.deadline {
            evidence.issues.insert("trace timed out");
            break;
        }
        let node = &graph.functions[current];
        let edges = if request.reverse {
            &node.incoming
        } else {
            &node.outgoing
        };
        if depth == request.depth {
            if !edges.is_empty()
                || (!request.reverse && !node.issues.is_empty())
                || request.semantic
            {
                evidence.issues.insert("max_depth reached");
            }
            continue;
        }
        if !request.reverse {
            evidence.issues.extend(&node.issues);
        }
        let semantic = evidence.hierarchy(request, current, manager).await;
        let static_edges = edges
            .iter()
            .filter(|edge| !semantic.contains(&edge.target))
            .map(|edge| (edge.target, Some(edge.line), edge.via_closure));
        for (next, line, via_closure) in semantic_edges(&semantic, edges)
            .into_iter()
            .map(|(target, via_closure)| (target, None, via_closure))
            .chain(static_edges)
        {
            if examined == request.limit {
                evidence.issues.insert("max_results reached");
                break 'walk;
            }
            examined += 1;
            let step = Step {
                source: current,
                target: next,
                depth: depth + 1,
                line,
                via_closure,
            };
            let suffix = if visited.insert(next) {
                parents.insert(next, step);
                queue.push_back((next, depth + 1));
                ""
            } else if ancestor(&parents, current, next) {
                " [cycle]"
            } else {
                " [seen]"
            };
            if target.is_none() {
                lines.push(step.render(graph, request.reverse, suffix));
            } else if target == Some(next) {
                break 'walk;
            }
        }
    }
    let mode = match target {
        Some(end) => {
            if visited.contains(&end) {
                let mut cursor = end;
                let mut path = Vec::new();
                while let Some(step) = parents.get(&cursor) {
                    path.push(*step);
                    cursor = step.source;
                }
                for (offset, mut step) in path.into_iter().rev().enumerate() {
                    step.depth = offset + 1;
                    lines.push(step.render(graph, false, ""));
                }
                if end == start {
                    lines.push("Same function (zero hops).".into());
                }
            } else {
                lines.push("No path established within the scanned graph and budgets.".into());
            }
            format!("path to {}", label(graph, end))
        }
        None if request.reverse => "reverse".to_owned(),
        None => "forward".to_owned(),
    };
    if lines.is_empty() {
        lines.push("No resolved calls in the scanned graph.".into());
    }
    let source = if evidence.semantic {
        "[semantic] + [static]"
    } else {
        "[static]"
    };
    let complete = evidence.issues.is_empty();
    let partial = if complete { "" } else { "[partial] " };
    let mut text = format!(
        "{partial}{source} {} | {mode} | static = AST name candidates, not runtime proof\n{}",
        label(graph, start),
        lines.join("\n")
    );
    if !complete {
        text.push_str("\n[partial] ");
        text.push_str(&evidence.issues.into_iter().collect::<Vec<_>>().join("; "));
    }
    let render_ms = started.elapsed().as_millis() as u64;
    let sources: BTreeSet<_> = visited
        .into_iter()
        .chain(target)
        .map(|index| graph.functions[index].file)
        .collect();
    let revisions = graph.revisions_for(&sources);
    let fresh = spawn_rayon(move || {
        revisions.into_iter().all(|(path, revision)| {
            canonicalize_best_effort(&path) == path
                && read_text_for_lsp(&path).is_ok_and(|source| content_rev(&source) == revision)
        })
    })
    .await;
    if fresh != Some(true) {
        return Err("[partial] Source changed while tracing calls; retry.".into());
    }
    let mut out = ToolOutput::ok(text);
    let times = &graph.timings;
    out.structured_content = Some(json!({"complete":complete, "timings": {
        "walk_ms": times.walk_ms, "parse_ms": times.parse_ms, "resolve_ms": times.resolve_ms,
        "link_ms": times.link_ms, "render_ms":render_ms,
    }}));
    Ok(out)
}
