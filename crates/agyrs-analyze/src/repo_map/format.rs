//! Adaptive skeleton formatting and DualBudget packing for `repo_map`.

use super::pagerank::RankedNode;
use crate::workspace_io::DualBudget;
use agyrs_core::budget::enforce_char_and_byte_budget;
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
                "\n... (+{rem} more ranked files omitted; raise --max-chars or use --mode names)"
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

pub(crate) fn render_repo_map(input: &RepoMapRenderInput<'_>, budget: DualBudget) -> String {
    let ranking_kind = if input.seed_count > 0 {
        format!("personalized; {} seed(s)", input.seed_count)
    } else {
        "global PageRank".to_string()
    };
    let mut flags = Vec::new();
    if input.scan_truncated {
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
        return enforce_char_and_byte_budget(&msg, budget.chars, budget.bytes);
    }

    let make_header = |detail_mode: &str, shown: usize| -> String {
        format!(
            "RepoMap: {shown}/{} eligible ({} in graph; mode: {detail_mode}, {ranking_kind}){flags_suffix}\n\n",
            input.eligible_files, input.total_graph_files
        )
    };

    let (header_template, use_sigs_per_idx): (String, Vec<bool>) = match input.mode {
        RepoMapMode::Signatures => (
            make_header("signatures", input.entries.len()),
            vec![true; input.entries.len()],
        ),
        RepoMapMode::Names => (
            make_header("names", input.entries.len()),
            vec![false; input.entries.len()],
        ),
        RepoMapMode::Auto => {
            let full_hdr = make_header("auto/signatures", input.entries.len());
            if let Some((full_out, _)) =
                try_build_blocks(input.entries, input.entries.len(), budget, &full_hdr)
            {
                return enforce_char_and_byte_budget(&full_out, budget.chars, budget.bytes);
            }

            let hybrid_hdr = make_header("auto/adaptive", input.entries.len());
            let mut chosen_cut = None;
            // Find the largest top-K prefix that keeps Signatures while tail files fit as Names.
            let mut lo = 0usize;
            let mut hi = input.entries.len();
            while lo <= hi {
                let mid = (lo + hi) / 2;
                if try_build_blocks(input.entries, mid, budget, &hybrid_hdr).is_some() {
                    chosen_cut = Some(mid);
                    lo = mid + 1;
                } else if mid == 0 {
                    break;
                } else {
                    hi = mid - 1;
                }
            }
            if let Some(cut) = chosen_cut {
                let (rendered, _) = try_build_blocks(input.entries, cut, budget, &hybrid_hdr)
                    .unwrap_or_else(|| (hybrid_hdr.clone(), 0));
                return enforce_char_and_byte_budget(&rendered, budget.chars, budget.bytes);
            }
            (
                make_header("auto/names", input.entries.len()),
                vec![false; input.entries.len()],
            )
        }
    };

    let mut out = header_template;
    let mut rendered = 0usize;
    for (idx, entry) in input.entries.iter().enumerate() {
        let block = format_entry_block(entry, use_sigs_per_idx[idx]);
        let rem = input.entries.len().saturating_sub(idx + 1);
        let reserve = if rem > 0 {
            format!(
                "\n... (+{rem} more ranked files omitted; raise --max-chars or use --mode names)"
            )
        } else {
            String::new()
        };
        if budget.fits_joined(&out, &block, &reserve) {
            out.push_str(&block);
            rendered += 1;
        } else {
            break;
        }
    }

    let omitted = input.entries.len().saturating_sub(rendered);
    if omitted > 0 {
        let _ = write!(
            out,
            "\n... (+{omitted} more ranked files omitted; raise --max-chars or use --mode names)"
        );
    }

    enforce_char_and_byte_budget(&out, budget.chars, budget.bytes)
}
