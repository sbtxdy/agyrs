//! Budget-aware report rendering for `dep_graph`.

use super::graph::{
    BuiltDependencyGraph, DepGraphView, DetectedCycle, bfs_layers, collect_deps_within_depth,
    collect_relevant_nodes, detect_graph_cycles,
};
use super::{DepDirection, DepGraphOpts};
use crate::workspace_io::{
    DualBudget, append_omitted_footer, compact_display, pack_lines_with_footer,
};
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::extract_common_base_dir;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;

const MAX_REPORTED_CYCLES: usize = 20;

fn omitted_focus_hint(opts: &DepGraphOpts) -> &'static str {
    if opts.depth > 1 {
        "narrow 'paths' or set depth=1"
    } else if opts.direction == DepDirection::Both {
        "narrow 'paths', set direction='deps', or increase 'max_chars'"
    } else {
        "narrow 'paths' or increase 'max_chars'"
    }
}

fn format_layer_list(
    out: &mut String,
    label: &str,
    layers: &[Vec<String>],
    depth: usize,
    collapse_deep_hops: bool,
) {
    let total: usize = layers.iter().map(Vec::len).sum();
    if total == 0 {
        let _ = writeln!(out, "- {label} (0): (none)");
        return;
    }
    if depth == 1 || layers.len() == 1 {
        let items = &layers[0];
        if items.len() <= 8 || collapse_deep_hops {
            let _ = writeln!(out, "- {label} ({total}): {}", items.join(", "));
        } else {
            let _ = writeln!(out, "- {label} ({total}):");
            for item in items {
                let _ = writeln!(out, "  - {item}");
            }
        }
    } else if collapse_deep_hops {
        let direct = &layers[0];
        let deeper: usize = layers[1..].iter().map(Vec::len).sum();
        if deeper > 0 {
            let _ = writeln!(
                out,
                "- {label} ({total}): [d1] {} (+{deeper} transitive at d2..d{})",
                direct.join(", "),
                layers.len()
            );
        } else {
            let _ = writeln!(out, "- {label} ({total}): [d1] {}", direct.join(", "));
        }
    } else {
        let _ = writeln!(out, "- {label} ({total}):");
        for (i, layer) in layers.iter().enumerate() {
            let _ = writeln!(out, "  - [d{}] {}", i + 1, layer.join(", "));
        }
    }
}

fn format_focus_node(
    focus: &str,
    display_name: &str,
    opts: &DepGraphOpts,
    graph: DepGraphView<'_>,
    collapse_deep_hops: bool,
) -> String {
    let mut out = format!("### {display_name}\n");
    if opts.direction.include_deps() {
        let dep_layers = bfs_layers(focus, graph.forward_edges, opts.depth);
        format_layer_list(
            &mut out,
            "Upstream (deps)",
            &dep_layers,
            opts.depth,
            collapse_deep_hops,
        );
    }
    if opts.direction.include_rdeps() {
        let rdep_layers = bfs_layers(focus, graph.reverse_edges, opts.depth);
        format_layer_list(
            &mut out,
            "Downstream (rdeps)",
            &rdep_layers,
            opts.depth,
            collapse_deep_hops,
        );
    }
    if opts.include_external {
        match graph.external_edges.get(focus) {
            Some(exts) if !exts.is_empty() => {
                let list: Vec<&str> = exts.iter().map(String::as_str).collect();
                let _ = writeln!(out, "- External ({}): {}", list.len(), list.join(", "));
            }
            _ => out.push_str("- External (0): (none)\n"),
        }
    }
    out
}

fn pack_comma_line<S: AsRef<str>>(
    mut out: String,
    items: &[S],
    budget: DualBudget,
    make_suffix: impl Fn(usize) -> String,
) -> String {
    let mut shown = 0usize;
    for item in items {
        let sep = if shown > 0 { ", " } else { "" };
        let candidate = format!("{sep}{}", item.as_ref());
        let suffix = make_suffix(shown + 1);
        if budget.fits_joined(&out, &candidate, &suffix) {
            out.push_str(&candidate);
            shown += 1;
        } else {
            break;
        }
    }
    out.push_str(&make_suffix(shown));
    out
}

fn comma_omitted_suffix(shown: usize, omitted: usize) -> String {
    if omitted == 0 {
        "\n".to_string()
    } else if shown > 0 {
        format!(", ... (+{omitted} more)\n")
    } else {
        format!("... (+{omitted} more)\n")
    }
}

fn format_layer_line_budgeted(label: &str, layers: &[Vec<String>], budget: DualBudget) -> String {
    let total: usize = layers.iter().map(Vec::len).sum();
    if total == 0 {
        return format!("- {label} (0): (none)\n");
    }

    let mut collapsed = String::new();
    format_layer_list(&mut collapsed, label, layers, layers.len(), true);
    if budget.fits(&collapsed) {
        return collapsed;
    }

    let direct = &layers[0];
    let deeper: usize = layers.get(1..).map_or(0, |r| r.iter().map(Vec::len).sum());
    let prefix = if deeper > 0 {
        format!("- {label} ({total}): [d1] ")
    } else {
        format!("- {label} ({total}): ")
    };

    pack_comma_line(prefix, direct, budget, |shown| {
        let omitted_d1 = direct.len().saturating_sub(shown);
        if deeper > 0 {
            if omitted_d1 > 0 && shown > 0 {
                format!(
                    ", ... (+{omitted_d1} more at d1, +{deeper} transitive at d2..d{})\n",
                    layers.len()
                )
            } else if omitted_d1 > 0 {
                format!(
                    "... (+{omitted_d1} at d1, +{deeper} transitive at d2..d{})\n",
                    layers.len()
                )
            } else {
                format!(" (+{deeper} transitive at d2..d{})\n", layers.len())
            }
        } else {
            comma_omitted_suffix(shown, omitted_d1)
        }
    })
}

fn format_external_line_budgeted(exts: Option<&BTreeSet<String>>, budget: DualBudget) -> String {
    let Some(set) = exts.filter(|s| !s.is_empty()) else {
        return "- External (0): (none)\n".to_string();
    };
    let items: Vec<&str> = set.iter().map(String::as_str).collect();
    let full = format!("- External ({}): {}\n", items.len(), items.join(", "));
    if budget.fits(&full) {
        return full;
    }
    pack_comma_line(
        format!("- External ({}): ", items.len()),
        &items,
        budget,
        |shown| comma_omitted_suffix(shown, items.len().saturating_sub(shown)),
    )
}

enum FocusSubSection<'a> {
    Layers {
        label: &'static str,
        layers: Vec<Vec<String>>,
    },
    External(Option<&'a BTreeSet<String>>),
}

fn format_focus_node_budgeted(
    focus: &str,
    display_name: &str,
    opts: &DepGraphOpts,
    graph: DepGraphView<'_>,
    budget: DualBudget,
) -> String {
    let full = format_focus_node(focus, display_name, opts, graph, true);
    if budget.fits(&full) {
        return full;
    }

    let header = format!("### {display_name}\n");
    let mut sections: Vec<FocusSubSection<'_>> = Vec::with_capacity(3);
    if opts.direction.include_deps() {
        sections.push(FocusSubSection::Layers {
            label: "Upstream (deps)",
            layers: bfs_layers(focus, graph.forward_edges, opts.depth),
        });
    }
    if opts.direction.include_rdeps() {
        sections.push(FocusSubSection::Layers {
            label: "Downstream (rdeps)",
            layers: bfs_layers(focus, graph.reverse_edges, opts.depth),
        });
    }
    if opts.include_external {
        sections.push(FocusSubSection::External(graph.external_edges.get(focus)));
    }
    if sections.is_empty() {
        return header;
    }

    let mut rendered: Vec<Option<String>> = vec![None; sections.len()];
    let mut rem = budget.sub(&header);
    let mut unfilled = sections.len();

    for (idx, sec) in sections.iter().enumerate() {
        let share = DualBudget::new(rem.chars / unfilled.max(1), rem.bytes / unfilled.max(1));
        let full_line = match sec {
            FocusSubSection::Layers { label, layers } => {
                let mut s = String::new();
                format_layer_list(&mut s, label, layers, opts.depth, true);
                s
            }
            FocusSubSection::External(exts) => {
                format_external_line_budgeted(*exts, DualBudget::new(usize::MAX, usize::MAX))
            }
        };
        if share.fits(&full_line) {
            rem = rem.sub(&full_line);
            unfilled = unfilled.saturating_sub(1);
            rendered[idx] = Some(full_line);
        }
    }

    for (idx, sec) in sections.iter().enumerate() {
        if rendered[idx].is_some() {
            continue;
        }
        let share = DualBudget::new(rem.chars / unfilled.max(1), rem.bytes / unfilled.max(1));
        let capped = match sec {
            FocusSubSection::Layers { label, layers } => {
                format_layer_line_budgeted(label, layers, share)
            }
            FocusSubSection::External(exts) => format_external_line_budgeted(*exts, share),
        };
        rem = rem.sub(&capped);
        unfilled = unfilled.saturating_sub(1);
        rendered[idx] = Some(capped);
    }

    let mut out = header;
    for part in rendered.into_iter().flatten() {
        out.push_str(&part);
    }
    out
}

fn format_cycles_section(cycles: &[DetectedCycle], budget: DualBudget) -> String {
    if cycles.is_empty() {
        return "Cycles: none".to_string();
    }
    let mut out = format!("## Cycles ({} detected)", cycles.len());
    let limit = cycles.len().min(MAX_REPORTED_CYCLES);
    pack_lines_with_footer(
        &mut out,
        &cycles[..limit],
        cycles.len(),
        budget,
        |cyc| {
            let mut chain = cyc.nodes.join(" -> ");
            if let Some(first) = cyc.nodes.first() {
                chain.push_str(" -> ");
                chain.push_str(first);
            }
            if cyc.touches_focus {
                format!("\n- [focus] {chain}")
            } else {
                format!("\n- {chain}")
            }
        },
        |rem| format!("\n- ... (+{rem} more cycles)"),
    );
    out
}

fn render_focus_nodes_full(
    focus_files: &[String],
    base_compact: Option<&(String, Vec<&str>)>,
    opts: &DepGraphOpts,
    graph: DepGraphView<'_>,
    collapse_deep_hops: bool,
) -> String {
    let mut out = String::from("## Focus Nodes");
    if let Some((base_prefix, _)) = base_compact {
        let _ = write!(out, "\n[Base: \"{base_prefix}\"]");
    }
    out.push('\n');
    for (idx, focus) in focus_files.iter().enumerate() {
        out.push_str(&format_focus_node(
            focus,
            compact_display(focus, base_compact, idx),
            opts,
            graph,
            collapse_deep_hops,
        ));
    }
    out.trim_end().to_string()
}

fn pack_focus_nodes_section(
    focus_files: &[String],
    base_compact: Option<&(String, Vec<&str>)>,
    opts: &DepGraphOpts,
    graph: DepGraphView<'_>,
    total_budget: DualBudget,
) -> String {
    for collapse_deep in [false, true] {
        let full = render_focus_nodes_full(focus_files, base_compact, opts, graph, collapse_deep);
        if total_budget.fits(&full) {
            return full;
        }
    }

    let mut out = String::from("## Focus Nodes");
    if let Some((base_prefix, _)) = base_compact {
        let _ = write!(out, "\n[Base: \"{base_prefix}\"]");
    }
    let hint = omitted_focus_hint(opts);
    let mut shown = 0usize;
    for (idx, focus) in focus_files.iter().enumerate() {
        let display_name = compact_display(focus, base_compact, idx);
        let rem_after = focus_files.len().saturating_sub(shown + 1);
        let footer = if rem_after > 0 {
            format!("\n... (+{rem_after} more focus files omitted; {hint})")
        } else {
            String::new()
        };
        let avail = total_budget.sub(&out).sub("\n").sub(&footer);

        let block = format_focus_node(focus, display_name, opts, graph, true);
        let block_trimmed = block.trim_end();
        if avail.fits(block_trimmed) {
            out.push('\n');
            out.push_str(block_trimmed);
            shown += 1;
            continue;
        }

        if shown == 0 || (avail.chars >= 180 && avail.bytes >= 180) {
            let node_budget = if shown == 0 && focus_files.len() > 1 && rem_after > 0 {
                DualBudget::new(
                    ((avail.chars * 65) / 100).max(240).min(avail.chars),
                    ((avail.bytes * 65) / 100).max(240).min(avail.bytes),
                )
            } else {
                avail
            };
            let compact = format_focus_node_budgeted(focus, display_name, opts, graph, node_budget);
            let compact_trimmed = compact.trim_end();
            if avail.fits(compact_trimmed)
                || (shown == 0 && total_budget.sub(&out).sub("\n").fits(compact_trimmed))
            {
                out.push('\n');
                out.push_str(compact_trimmed);
                shown += 1;
                continue;
            }
        }
        break;
    }

    let omitted = focus_files.len().saturating_sub(shown);
    if omitted > 0 {
        append_omitted_footer(
            &mut out,
            total_budget,
            &format!("\n... (+{omitted} more focus files omitted; {hint})"),
            &format!("\n... (+{omitted} more focus files omitted)"),
        );
    }
    out
}

fn is_test_rel(rel: &str) -> bool {
    is_test_path(Path::new(rel))
}

fn filter_edge_map(map: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, BTreeSet<String>> {
    map.iter()
        .filter(|(src, _)| !is_test_rel(src))
        .filter_map(|(src, targets)| {
            let kept: BTreeSet<String> = targets
                .iter()
                .filter(|dst| !is_test_rel(dst))
                .cloned()
                .collect();
            (!kept.is_empty()).then(|| (src.clone(), kept))
        })
        .collect()
}

fn filter_test_nodes(graph: DepGraphView<'_>) -> BuiltDependencyGraph {
    BuiltDependencyGraph {
        forward_edges: filter_edge_map(graph.forward_edges),
        cycle_forward_edges: filter_edge_map(graph.cycle_forward_edges),
        reverse_edges: filter_edge_map(graph.reverse_edges),
        external_edges: graph
            .external_edges
            .iter()
            .filter(|(src, _)| !is_test_rel(src))
            .map(|(src, exts)| (src.clone(), exts.clone()))
            .collect(),
        scanned_files: graph.scanned_files,
        scan_truncated: false,
    }
}

pub(super) fn render_dep_graph(
    opts: &DepGraphOpts,
    focus_files: &[String],
    focus_set: &HashSet<String>,
    focus_truncated: bool,
    scan_truncated: bool,
    graph: DepGraphView<'_>,
) -> crate::workspace_io::Report {
    let filtered = opts.exclude_tests.then(|| filter_test_nodes(graph));
    let graph = filtered
        .as_ref()
        .map_or(graph, BuiltDependencyGraph::as_view);
    let cycles = if opts.detect_cycles {
        let relevant_nodes = collect_relevant_nodes(focus_files, opts.direction, graph);
        let deps_within_depth =
            collect_deps_within_depth(focus_files, opts.direction, opts.depth, graph);
        detect_graph_cycles(
            graph.cycle_forward_edges,
            focus_set,
            &relevant_nodes,
            &deps_within_depth,
        )
    } else {
        Vec::new()
    };
    format_dep_graph_output(
        opts,
        focus_files,
        focus_truncated,
        scan_truncated,
        graph,
        &cycles,
    )
}

fn format_dep_graph_output(
    opts: &DepGraphOpts,
    focus_files: &[String],
    focus_truncated: bool,
    scan_truncated: bool,
    graph: DepGraphView<'_>,
    cycles: &[DetectedCycle],
) -> crate::workspace_io::Report {
    let total_budget = DualBudget::new(
        opts.max_chars
            .expect("rendered dep_graph requires a character budget"),
        opts.max_bytes
            .expect("rendered dep_graph requires a byte budget"),
    );
    let total_local_edges: usize = graph.forward_edges.values().map(BTreeSet::len).sum();
    let cycle_summary = if opts.detect_cycles {
        cycles.len().to_string()
    } else {
        "skipped".to_string()
    };
    let mut caps_notes = Vec::new();
    if scan_truncated {
        caps_notes.push("scan capped");
    }
    if focus_truncated {
        caps_notes.push("focus capped at 60");
    }
    let caps_suffix = if caps_notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", caps_notes.join(", "))
    };
    let exclude_note = if opts.exclude_tests {
        ", exclude_tests: true"
    } else {
        ""
    };
    let header = format!(
        "Dependency Graph (direction: {}, depth: {}{exclude_note})\nScanned: {} files | Focus: {} files | Local edges: {total_local_edges} | Cycles: {cycle_summary}{caps_suffix}",
        opts.direction.label(),
        opts.depth,
        graph.scanned_files,
        focus_files.len()
    );

    let focus_refs: Vec<&str> = focus_files.iter().map(String::as_str).collect();
    let base_compact = extract_common_base_dir(&focus_refs);
    let full_focus =
        render_focus_nodes_full(focus_files, base_compact.as_ref(), opts, graph, false);
    let full_cycles = opts
        .detect_cycles
        .then(|| format_cycles_section(cycles, DualBudget::new(usize::MAX, usize::MAX)));

    let mut report = total_budget.render_two_section(
        &header,
        &full_focus,
        full_cycles.as_deref().map(|s| (s, 30, 200)),
        |budget| format_cycles_section(cycles, budget),
        |budget| pack_focus_nodes_section(focus_files, base_compact.as_ref(), opts, graph, budget),
    );
    if scan_truncated {
        report.coverage.scan_gap("scan_limit");
    }
    if focus_truncated {
        report.coverage.omit("focus_limit");
    }
    if cycles.len() > MAX_REPORTED_CYCLES {
        report.coverage.omit("cycle_limit");
    }
    report
}
