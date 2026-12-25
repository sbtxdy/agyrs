//! Budget-aware report rendering for `agyrs refs` (`symbol_refs`).

use crate::diff_impact::callers::CallerHit;
use crate::workspace_io::{DualBudget, Report};
use agyrs_core::continuation::Coverage;
use std::collections::BTreeSet;
use std::fmt::Write as _;

const MAX_DISPLAY_DEFS: usize = 12;

#[derive(Debug, Clone)]
pub struct DiscoveredDef {
    pub rel_path: String,
    pub kind: String,
    pub qualified_name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub sig_end_line: usize,
    pub exported: bool,
}

pub(crate) struct RefsRenderInput<'a> {
    pub display_name: &'a str,
    pub defs: Option<&'a [DiscoveredDef]>,
    pub hits: &'a [CallerHit],
    pub total_hits: usize,
    pub include_imports: bool,
    pub scan_truncated: bool,
    pub results_capped: bool,
    pub scope_note: Option<&'a str>,
}

fn format_def_line(def: &DiscoveredDef) -> String {
    let span = if def.start_line == def.end_line {
        format!("L{}", def.start_line)
    } else {
        format!("L{}-L{}", def.start_line, def.end_line)
    };
    let exp = if def.exported { " [exported]" } else { "" };
    format!(
        "- {}:{span} [{}] {}{exp}\n",
        def.rel_path, def.kind, def.qualified_name
    )
}

fn group_title(priority: u8) -> &'static str {
    match priority {
        0 => "Confirmed Importers",
        1 => "Other Usages",
        _ => "Import Lines",
    }
}

fn group_bucket(priority: u8) -> u8 {
    if priority >= 2 { 2 } else { priority }
}

fn omission_footer(omitted: usize) -> String {
    format!("\n... (+{omitted} more hits omitted; narrow paths or raise max_chars)")
}

pub(crate) fn render_symbol_refs(input: &RefsRenderInput<'_>, budget: DualBudget) -> Report {
    let file_count = input
        .hits
        .iter()
        .map(|h| h.rel_path.as_str())
        .collect::<BTreeSet<_>>()
        .len();

    let mut flags = Vec::new();
    let mut coverage = Coverage::default();
    if input.scan_truncated {
        coverage.scan_gap("incomplete_scan");
        flags.push("incomplete scan".to_string());
    }
    if input.results_capped {
        coverage.omit("max_results");
        flags.push(format!("capped at {}", input.hits.len()));
    }
    if let Some(note) = input.scope_note {
        flags.push(note.to_string());
    }
    let flags_suffix = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join("; "))
    };

    let mut header = format!(
        "Symbol Refs: {} (zero-LSP static; {}/{} hits across {} files){flags_suffix}\n",
        input.display_name,
        input.hits.len(),
        input.total_hits,
        file_count
    );

    match input.defs {
        None => {}
        Some([]) => header.push_str("Definitions (0): none discovered in scanned code files\n"),
        Some(defs) => {
            let _ = writeln!(header, "Definitions ({}):", defs.len());
            for def in defs.iter().take(MAX_DISPLAY_DEFS) {
                header.push_str(&format_def_line(def));
            }
            if defs.len() > MAX_DISPLAY_DEFS {
                coverage.omit("definition_limit");
                let _ = writeln!(
                    header,
                    "- ... (+{} more definitions)",
                    defs.len() - MAX_DISPLAY_DEFS
                );
            }
        }
    }

    if input.hits.is_empty() {
        let mut msg = header;
        if input.include_imports {
            msg.push_str("\nNo matching references found.");
        } else {
            msg.push_str("\nNo non-import references found (try omitting --no-imports).");
        }
        return Report::bounded(msg, budget, coverage);
    }

    let mut out = header;
    let total_shown_candidates = input.hits.len();
    let mut rendered_hits = 0usize;
    // Remember a safe cut for the footer, but first try to fit every hit.
    let mut fallback = (out.len(), 0);
    let mut current_bucket: Option<u8> = None;

    for hit in input.hits {
        let bucket = group_bucket(hit.priority);
        let mut chunk = String::new();
        if current_bucket != Some(bucket) {
            let group_count = input
                .hits
                .iter()
                .filter(|h| group_bucket(h.priority) == bucket)
                .count();
            let _ = write!(chunk, "\n## {} ({group_count})\n", group_title(bucket));
        }
        let _ = writeln!(
            chunk,
            "- {}:{}  {} [{}]",
            hit.rel_path,
            hit.line,
            hit.snippet,
            hit.kind.label()
        );

        if !budget.fits_joined(&out, &chunk, "") {
            out.truncate(fallback.0);
            rendered_hits = fallback.1;
            break;
        }
        out.push_str(&chunk);
        current_bucket = Some(bucket);
        rendered_hits += 1;
        let remaining = total_shown_candidates - rendered_hits;
        if remaining > 0 && budget.sub(&out).fits(&omission_footer(remaining)) {
            fallback = (out.len(), rendered_hits);
        }
    }

    let omitted = total_shown_candidates.saturating_sub(rendered_hits);
    if omitted > 0 {
        coverage.omit("output_budget");
        let footer = omission_footer(omitted);
        if budget.sub(&out).fits(&footer) {
            out.push_str(&footer);
        }
    } else if input.include_imports {
        // Module aliases may never spell the searched name on their import line.
        // Spend only leftover space so hints cannot displace actual references.
        let mut heading = "\n## Import hints\n";
        let mut shown = BTreeSet::new();
        for hit in input.hits {
            let Some(clue) = &hit.import else { continue };
            if hit.priority != 0 || !shown.insert((&hit.rel_path, clue.line, &clue.local)) {
                continue;
            }
            if input
                .hits
                .iter()
                .any(|row| row.rel_path == hit.rel_path && row.line == clue.line)
            {
                continue;
            }
            let hint = format!("- {}:{}  {}\n", hit.rel_path, clue.line, clue.description);
            if !budget.fits_joined(&out, heading, &hint) {
                break;
            }
            out.push_str(heading);
            heading = "";
            out.push_str(&hint);
        }
    }

    Report::bounded(out, budget, coverage)
}
