//! Adaptive skeleton formatting and DualBudget packing for `repo_map`.

use super::pagerank::RankedNode;
use crate::workspace_io::{DualBudget, Report};
use agyrs_core::continuation::Coverage;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoMapMode {
    #[default]
    Auto,
    Signatures,
    Names,
}

impl RepoMapMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Signatures => "signatures",
            Self::Names => "names",
        }
    }
}

pub(crate) struct RenderedMapEntry {
    pub node: RankedNode,
    pub signatures: String,
    pub names: String,
}

pub(crate) struct RepoMapRenderInput<'a> {
    pub total_graph_files: usize,
    pub eligible_files: usize,
    pub seed_count: usize,
    pub mode: RepoMapMode,
    pub exported_only: bool,
    pub scan_truncated: bool,
    pub git_incomplete: bool,
    pub entries: &'a [RenderedMapEntry],
}

fn format_entry_block(entry: &RenderedMapEntry, use_signatures: bool) -> String {
    let body = if use_signatures {
        entry.signatures.as_str()
    } else {
        entry.names.as_str()
    };
    let mut tags = Vec::new();
    if entry.node.is_seed {
        tags.push("seed".to_string());
    }
    if entry.node.in_degree > 0 {
        tags.push(format!("in:{}", entry.node.in_degree));
    }
    if entry.node.out_degree > 0 {
        tags.push(format!("out:{}", entry.node.out_degree));
    }
    let meta = if tags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", tags.join(" "))
    };
    format!("## {}{meta}\n{body}\n", entry.node.rel_path)
}

fn try_build_blocks(
    entries: &[RenderedMapEntry],
    sig_prefix_count: usize,
    budget: DualBudget,
    header: &str,
) -> Option<(String, usize)> {
    let mut out = header.to_string();
    let mut shown = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        let use_sig = idx < sig_prefix_count;
        let block = format_entry_block(entry, use_sig);
        let rem = entries.len().saturating_sub(idx + 1);
        let reserve = if rem > 0 {
            format!(
                "\n... (+{rem} more ranked files omitted; raise max_chars or set mode to names)"
            )
        } else {
            String::new()
        };
        if budget.fits_joined(&out, &block, &reserve) {
            out.push_str(&block);
            shown += 1;
        } else {
            break;
        }
    }
    if shown == entries.len() {
        Some((out, shown))
    } else {
        None
    }
}

fn render_body_with_header(
    entries: &[RenderedMapEntry],
    use_sigs_per_idx: &[bool],
    budget: DualBudget,
    make_header: &impl Fn(usize) -> String,
    mut coverage: Coverage,
) -> Report {
    // Pass 1: measure how many entries fit under the tightest header reservation, then emit exact header.
    let probe_header = make_header(entries.len());
    let mut body = String::new();
    let mut rendered = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        let block = format_entry_block(entry, use_sigs_per_idx[idx]);
        let rem = entries.len().saturating_sub(idx + 1);
        let reserve = if rem > 0 {
            format!(
                "\n... (+{rem} more ranked files omitted; raise max_chars or set mode to names)"
            )
        } else {
            String::new()
        };
        if budget.fits_joined(&probe_header, &body, &format!("{block}{reserve}")) {
            body.push_str(&block);
            rendered += 1;
        } else {
            break;
        }
    }

    let mut out = make_header(rendered);
    out.push_str(&body);
    let omitted = entries.len().saturating_sub(rendered);
    if omitted > 0 {
        coverage.omit("output_budget");
        let _ = write!(
            out,
            "\n... (+{omitted} more ranked files omitted; raise max_chars or set mode to names)"
        );
    }
    Report::bounded(out, budget, coverage)
}

pub(crate) fn render_repo_map(input: &RepoMapRenderInput<'_>, budget: DualBudget) -> Report {
    let ranking_kind = if input.seed_count > 0 {
        format!("personalized; {} seed(s)", input.seed_count)
    } else {
        "global PageRank".to_string()
    };
    let mut flags = Vec::new();
    let mut coverage = Coverage::default();
    if input.scan_truncated || input.git_incomplete {
        coverage.scan_gap("incomplete_scan");
        flags.push("incomplete scan");
    }
    if !input.exported_only {
        flags.push("all symbols");
    }
    let flags_suffix = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join("; "))
    };

    if input.entries.is_empty() {
        let msg = format!(
            "RepoMap: 0/{} files rendered (mode: {}, {ranking_kind}){flags_suffix}\nNo matching files with extractable AST symbols.",
            input.eligible_files,
            input.mode.as_str()
        );
        return Report::bounded(msg, budget, coverage);
    }

    let make_header = |detail_mode: &str, shown: usize| -> String {
        format!(
            "RepoMap: {shown}/{} eligible ({} in graph; mode: {detail_mode}, {ranking_kind}){flags_suffix}\n\n",
            input.eligible_files, input.total_graph_files
        )
    };

    match input.mode {
        RepoMapMode::Signatures => {
            let sig_flags = vec![true; input.entries.len()];
            render_body_with_header(
                input.entries,
                &sig_flags,
                budget,
                &|n| make_header("signatures", n),
                coverage,
            )
        }
        RepoMapMode::Names => {
            let name_flags = vec![false; input.entries.len()];
            render_body_with_header(
                input.entries,
                &name_flags,
                budget,
                &|n| make_header("names", n),
                coverage,
            )
        }
        RepoMapMode::Auto => {
            let full_hdr = make_header("auto/signatures", input.entries.len());
            if let Some((full_out, _)) =
                try_build_blocks(input.entries, input.entries.len(), budget, &full_hdr)
            {
                return Report::bounded(full_out, budget, coverage);
            }

            coverage.omit("signature_budget");
            let hybrid_hdr = make_header("auto/adaptive", input.entries.len());
            let mut chosen_cut = 0usize;
            // Find the largest top-K prefix (>0) that keeps Signatures while tail files fit as Names.
            let mut lo = 1usize;
            let mut hi = input.entries.len();
            while lo <= hi {
                let mid = (lo + hi) / 2;
                if try_build_blocks(input.entries, mid, budget, &hybrid_hdr).is_some() {
                    chosen_cut = mid;
                    lo = mid + 1;
                } else {
                    hi = mid - 1;
                }
            }
            if chosen_cut > 0
                && let Some((rendered, _)) =
                    try_build_blocks(input.entries, chosen_cut, budget, &hybrid_hdr)
            {
                return Report::bounded(rendered, budget, coverage);
            }

            let name_flags = vec![false; input.entries.len()];
            render_body_with_header(
                input.entries,
                &name_flags,
                budget,
                &|n| make_header("auto/names", n),
                coverage,
            )
        }
    }
}
