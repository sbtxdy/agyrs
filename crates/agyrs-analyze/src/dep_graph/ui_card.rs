//! Structured `ui_card` graph snapshot builder for interactive workbench `dep_graph` views.

use super::DepGraphOpts;
use super::graph::{
    DepGraphView, collect_deps_within_depth, collect_relevant_nodes, detect_graph_cycles,
};
use agyrs_core::paths::to_posix_path;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

const MAX_GRAPH_NODES: usize = 120;
const MAX_GRAPH_EDGES: usize = 400;
const MAX_GRAPH_CYCLES: usize = 30;

pub(crate) fn build_empty_dep_graph_ui_card(root: &Path) -> Value {
    json!({
        "kind": "dep_graph",
        "root": to_posix_path(&root.to_string_lossy()),
        "scanned_files": 0,
        "truncated": false,
        "focus": [],
        "nodes": [],
        "edges": [],
        "cycles": [],
        "external_edges": {},
    })
}

pub(crate) fn build_dep_graph_ui_card(
    opts: &DepGraphOpts,
    focus_files: &[String],
    focus_set: &HashSet<String>,
    scan_truncated: bool,
    view: DepGraphView<'_>,
) -> Value {
    let relevant = collect_relevant_nodes(focus_files, opts.direction, view);
    let deps_within_depth =
        collect_deps_within_depth(focus_files, opts.direction, opts.depth, view);
    let cycles = if opts.detect_cycles {
        detect_graph_cycles(view.forward_edges, focus_set, &relevant, &deps_within_depth)
    } else {
        Vec::new()
    };

    let mut cycle_nodes: HashSet<String> = HashSet::new();
    let mut cycle_edge_set: HashSet<(String, String)> = HashSet::new();
    let mut cycles_json = Vec::new();
    let mut card_truncated = scan_truncated;

    for (idx, cyc) in cycles.iter().enumerate() {
        if idx >= MAX_GRAPH_CYCLES {
            card_truncated = true;
            break;
        }
        for n in &cyc.nodes {
            cycle_nodes.insert(n.clone());
        }
        for win in cyc.nodes.windows(2) {
            cycle_edge_set.insert((win[0].clone(), win[1].clone()));
        }
        if let (Some(last), Some(first)) = (cyc.nodes.last(), cyc.nodes.first()) {
            cycle_edge_set.insert((last.clone(), first.clone()));
        }
        cycles_json.push(json!(cyc.nodes));
    }

    let mut ordered_nodes: BTreeSet<String> = BTreeSet::new();
    for f in focus_files {
        ordered_nodes.insert(f.clone());
    }
    for n in &relevant {
        ordered_nodes.insert(n.clone());
    }
    if ordered_nodes.len() > MAX_GRAPH_NODES {
        card_truncated = true;
    }

    let kept_vec: Vec<String> = ordered_nodes.into_iter().take(MAX_GRAPH_NODES).collect();
    let kept_set: HashSet<&str> = kept_vec.iter().map(String::as_str).collect();

    let mut edges_json = Vec::new();
    let mut edge_seen: BTreeSet<(String, String)> = BTreeSet::new();
    'edge_loop: for src in &kept_vec {
        if let Some(targets) = view.forward_edges.get(src) {
            for dst in targets {
                if !kept_set.contains(dst.as_str()) {
                    continue;
                }
                if edges_json.len() >= MAX_GRAPH_EDGES {
                    card_truncated = true;
                    break 'edge_loop;
                }
                if edge_seen.insert((src.clone(), dst.clone())) {
                    let in_cycle = cycle_edge_set.contains(&(src.clone(), dst.clone()));
                    edges_json.push(json!({
                        "from": src,
                        "to": dst,
                        "in_cycle": in_cycle,
                    }));
                }
            }
        }
        if let Some(cycle_targets) = view.cycle_forward_edges.get(src) {
            for dst in cycle_targets {
                if !kept_set.contains(dst.as_str()) {
                    continue;
                }
                if edges_json.len() >= MAX_GRAPH_EDGES {
                    card_truncated = true;
                    break 'edge_loop;
                }
                if edge_seen.insert((src.clone(), dst.clone())) {
                    let in_cycle = cycle_edge_set.contains(&(src.clone(), dst.clone()));
                    edges_json.push(json!({
                        "from": src,
                        "to": dst,
                        "in_cycle": in_cycle,
                    }));
                }
            }
        }
    }

    let nodes_json: Vec<Value> = kept_vec
        .iter()
        .map(|node| {
            let out_deg = view.forward_edges.get(node).map_or(0, BTreeSet::len);
            let in_deg = view.reverse_edges.get(node).map_or(0, BTreeSet::len);
            json!({
                "id": node,
                "is_focus": focus_set.contains(node),
                "in_cycle": cycle_nodes.contains(node),
                "in_degree": in_deg,
                "out_degree": out_deg,
            })
        })
        .collect();

    let mut ext_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if opts.include_external {
        for node in &kept_vec {
            if let Some(exts) = view.external_edges.get(node)
                && !exts.is_empty()
            {
                ext_map.insert(node.clone(), exts.iter().take(20).cloned().collect());
            }
        }
    }
    let ext_json: Map<String, Value> = ext_map.into_iter().map(|(k, v)| (k, json!(v))).collect();

    json!({
        "kind": "dep_graph",
        "root": to_posix_path(&opts.root.to_string_lossy()),
        "scanned_files": view.scanned_files,
        "truncated": card_truncated,
        "focus": focus_files,
        "nodes": nodes_json,
        "edges": edges_json,
        "cycles": cycles_json,
        "external_edges": Value::Object(ext_json),
    })
}

pub(crate) fn with_optional_dep_graph_ui_card(
    mut out: agyrs_core::ToolOutput,
    opts: &DepGraphOpts,
    focus_files: &[String],
    focus_set: &HashSet<String>,
    scan_truncated: bool,
    view: DepGraphView<'_>,
) -> agyrs_core::ToolOutput {
    if opts.emit_ui_card && agyrs_core::env_flags::is_mcp_apps_enabled() {
        out.structured_content = Some(json!({
            "ui_card": build_dep_graph_ui_card(opts, focus_files, focus_set, scan_truncated, view)
        }));
    }
    out
}
