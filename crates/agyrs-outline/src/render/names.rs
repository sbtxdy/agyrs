//! Compact grouped-names view (`view: "names"`) formatting and budget packing.

use super::budget_pack::display_symbol_name;
use super::filter::FlatSymbol;
use agyrs_core::budget::{slice_safe_chars, slice_utf8_bytes};
use std::collections::HashSet;

const MAX_NAMES_PER_KIND_LINE: usize = 40;

/// Returns true for structural scope containers that wrap declarations rather than being
/// leaf/type symbols themselves, so compact `names` view surfaces their children instead of
/// collapsing the entire file behind the container name.
pub(crate) fn is_scope_container_kind(kind: &str) -> bool {
    matches!(kind, "namespace" | "mod" | "module" | "impl")
}

fn has_matched_descendant(symbols: &[FlatSymbol], idx: usize) -> bool {
    let parent_depth = symbols[idx].depth;
    for sym in &symbols[idx + 1..] {
        if sym.depth <= parent_depth {
            break;
        }
        if sym.is_match {
            return true;
        }
    }
    false
}

pub(crate) fn collect_names_by_kind(
    symbols: &[FlatSymbol],
    include_nested_matches: bool,
) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    let mut seen_per_group: Vec<HashSet<String>> = Vec::new();
    let mut matched_ancestor_depth: Option<usize> = None;

    for (idx, sym) in symbols.iter().enumerate() {
        let keep = if include_nested_matches {
            sym.is_match
        } else {
            if matched_ancestor_depth.is_some_and(|d| sym.depth <= d) {
                matched_ancestor_depth = None;
            }
            if sym.is_match && matched_ancestor_depth.is_none() {
                if is_scope_container_kind(&sym.kind) {
                    !has_matched_descendant(symbols, idx)
                } else {
                    matched_ancestor_depth = Some(sym.depth);
                    true
                }
            } else {
                false
            }
        };
        if !keep {
            continue;
        }
        let display_name = match (sym.parent_name(), sym.depth > 0) {
            (Some(parent), true) => format!("{parent}.{}", sym.name),
            _ => sym.name.clone(),
        };
        if let Some(pos) = groups.iter().position(|(k, _)| k == &sym.kind) {
            if seen_per_group[pos].insert(display_name.clone()) {
                groups[pos].1.push(display_name);
            }
        } else {
            let mut seen = HashSet::new();
            seen.insert(display_name.clone());
            groups.push((sym.kind.clone(), vec![display_name]));
            seen_per_group.push(seen);
        }
    }

    groups
}

/// Counts entries rendered by `all_groups` that are not already rendered in `shown_groups`,
/// optionally excluding inherent `impl` containers unless explicitly requested by `kinds`.
pub(crate) fn count_additional_names(
    shown_groups: &[(String, Vec<String>)],
    all_groups: &[(String, Vec<String>)],
    count_impl: bool,
) -> usize {
    let shown: HashSet<(&str, &str)> = shown_groups
        .iter()
        .flat_map(|(kind, names)| names.iter().map(move |name| (kind.as_str(), name.as_str())))
        .collect();
    all_groups
        .iter()
        .filter(|(kind, _)| count_impl || kind != "impl")
        .flat_map(|(kind, names)| names.iter().map(move |name| (kind.as_str(), name.as_str())))
        .filter(|entry| !shown.contains(entry))
        .count()
}

/// Formats grouped symbol names as indented `  kind: a, b` lines without a file header.
pub(crate) fn format_names_group_lines(groups: &[(String, Vec<String>)]) -> Vec<String> {
    let mut lines = Vec::with_capacity(groups.len());
    for (kind, names) in groups {
        let shown = names
            .iter()
            .take(MAX_NAMES_PER_KIND_LINE)
            .map(|name| display_symbol_name(name))
            .collect::<Vec<_>>()
            .join(", ");
        if names.len() > MAX_NAMES_PER_KIND_LINE {
            let rest = names.len() - MAX_NAMES_PER_KIND_LINE;
            lines.push(format!("  {kind}: {shown}, ... (+{rest} more)"));
        } else {
            lines.push(format!("  {kind}: {shown}"));
        }
    }
    lines
}

/// Renders pre-collected grouped names for one file, or `None` when empty.
pub(crate) fn format_names_groups(
    display_path: &str,
    line_count: usize,
    groups: &[(String, Vec<String>)],
) -> Option<String> {
    if groups.is_empty() {
        return None;
    }

    let mut lines = Vec::with_capacity(groups.len() + 1);
    lines.push(format!("## {display_path} ({line_count}L)"));
    lines.extend(format_names_group_lines(groups));
    Some(lines.join("\n"))
}

fn format_truncation_footer(omitted: usize, total: usize) -> String {
    format!(
        "\n... [truncated: {omitted} of {total} files omitted to fit budget; narrow 'paths' or add 'kinds'/'filter']"
    )
}

fn fits_both(text: &str, max_chars: usize, max_bytes: usize) -> bool {
    text.chars().count() <= max_chars && text.len() <= max_bytes
}

fn safe_prefix(text: &str, max_chars: usize, max_bytes: usize) -> &str {
    slice_safe_chars(slice_utf8_bytes(text, max_bytes), max_chars)
}

/// Truncates a single oversized file section on line boundaries to fit budget cleanly.
fn truncate_single_section(
    text: &str,
    max_chars: usize,
    max_bytes: usize,
    extra_footer: &str,
) -> String {
    let footer_chars = extra_footer.chars().count();
    let footer_bytes = extra_footer.len();
    let avail_chars = max_chars.saturating_sub(footer_chars);
    let avail_bytes = max_bytes.saturating_sub(footer_bytes);

    let mut acc = String::new();
    let mut acc_chars = 0usize;
    for line in text.lines() {
        let sep_len = usize::from(!acc.is_empty());
        let lc = line.chars().count() + sep_len;
        let lb = line.len() + sep_len;
        if acc_chars + lc > avail_chars || acc.len() + lb > avail_bytes {
            break;
        }
        if !acc.is_empty() {
            acc.push('\n');
        }
        acc.push_str(line);
        acc_chars += lc;
    }

    if !acc.is_empty() {
        let mut combined = acc;
        combined.push_str(extra_footer);
        if fits_both(&combined, max_chars, max_bytes) {
            return combined;
        }
    }

    let marker = "... [truncated]";
    if max_chars > marker.chars().count() + 16 && max_bytes > marker.len() + 16 {
        let body = safe_prefix(
            text,
            max_chars - marker.chars().count() - 1,
            max_bytes - marker.len() - 1,
        );
        return format!("{body}\n{marker}");
    }

    safe_prefix(text, max_chars, max_bytes).to_string()
}

/// Packs compact `names` sections within strict `(max_chars, max_bytes)` ceilings.
pub(crate) fn assemble_names_sections(
    sections: &[String],
    trailing_note: Option<&str>,
    max_chars: usize,
    max_bytes: usize,
) -> String {
    assemble_names_sections_with_status(sections, trailing_note, max_chars, max_bytes).0
}

pub(crate) fn assemble_names_sections_with_status(
    sections: &[String],
    trailing_note: Option<&str>,
    max_chars: usize,
    max_bytes: usize,
) -> (String, bool) {
    if max_chars == 0 || max_bytes == 0 {
        let non_empty = !sections.is_empty() || trailing_note.is_some();
        return (String::new(), non_empty);
    }
    if sections.is_empty() {
        return match trailing_note {
            Some(note) if fits_both(note, max_chars, max_bytes) => (note.to_string(), false),
            Some(note) => (safe_prefix(note, max_chars, max_bytes).to_string(), true),
            None => (String::new(), false),
        };
    }

    let joined_all = sections.join("\n");
    let full = match trailing_note {
        Some(note) => format!("{joined_all}\n{note}"),
        None => joined_all,
    };
    if fits_both(&full, max_chars, max_bytes) {
        return (full, false);
    }

    let total = sections.len();
    let mut out = String::new();
    let mut out_chars = 0usize;
    let mut included = 0usize;

    for (idx, sec) in sections.iter().enumerate() {
        let sep_len = usize::from(!out.is_empty());
        let sec_chars = sec.chars().count();
        let sec_bytes = sec.len();
        let remaining_after = total - (idx + 1);
        let reserve_footer = if remaining_after > 0 {
            format_truncation_footer(remaining_after, total)
        } else {
            trailing_note.map(|n| format!("\n{n}")).unwrap_or_default()
        };
        let need_chars = out_chars + sep_len + sec_chars + reserve_footer.chars().count();
        let need_bytes = out.len() + sep_len + sec_bytes + reserve_footer.len();

        if need_chars <= max_chars && need_bytes <= max_bytes {
            if !out.is_empty() {
                out.push('\n');
                out_chars += 1;
            }
            out.push_str(sec);
            out_chars += sec_chars;
            included += 1;
        } else {
            break;
        }
    }

    if included == 0 {
        let omitted = total.saturating_sub(1);
        let footer = if omitted > 0 {
            format_truncation_footer(omitted, total)
        } else if let Some(note) = trailing_note {
            format!("\n... [truncated to fit budget]\n{note}")
        } else {
            "\n... [truncated to fit budget]".to_string()
        };
        return (
            truncate_single_section(&sections[0], max_chars, max_bytes, &footer),
            true,
        );
    }

    let omitted = total - included;
    if omitted > 0 {
        let footer = format_truncation_footer(omitted, total);
        if out_chars + footer.chars().count() <= max_chars && out.len() + footer.len() <= max_bytes
        {
            out.push_str(&footer);
        }
    } else if let Some(note) = trailing_note {
        let suffix = format!("\n{note}");
        if out_chars + suffix.chars().count() <= max_chars && out.len() + suffix.len() <= max_bytes
        {
            out.push_str(&suffix);
        }
    }

    (out, true)
}
