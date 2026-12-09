//! Top-level symbol sampling, exported-first selection, and omission footers for `quick_outline`.

use super::budget_pack::{FormattedOutlineItem, join_item_lines};
use super::filter::FlatSymbol;
use std::collections::{BTreeMap, HashSet};

pub(super) struct TopPackContext<'a> {
    pub symbols: &'a [FlatSymbol],
    pub items: &'a [FormattedOutlineItem],
    pub top_indices: &'a [usize],
    pub nested_total_count: usize,
    pub header_chars: usize,
    pub header_bytes: usize,
    pub char_budget: usize,
    pub byte_budget: usize,
}

fn pick_nested_omission_footer(
    omitted: usize,
    start: usize,
    end: usize,
    avail_chars: usize,
    avail_bytes: usize,
    require_hint: bool,
) -> Option<String> {
    [
        format!("\n... (+{omitted} nested symbols omitted in L{start}-L{end}; use filter)"),
        format!("\n... (+{omitted} nested; use filter)"),
        format!("\n... (+{omitted} nested)"),
    ]
    .into_iter()
    .find(|s| (!require_hint || s.contains("filter")) && fits_budget(s, avail_chars, avail_bytes))
}

pub(super) fn fits_budget(s: &str, avail_chars: usize, avail_bytes: usize) -> bool {
    s.chars().count() <= avail_chars && s.len() <= avail_bytes
}

fn pick_top_level_omission_footer_inner(
    omitted_top: usize,
    min_start: usize,
    max_end: usize,
    nested_total_count: usize,
    avail_chars: usize,
    avail_bytes: usize,
    require_hint: bool,
) -> Option<String> {
    let nested_tag = if nested_total_count > 0 {
        ", plus nested"
    } else {
        ""
    };
    let full = format!(
        "\n... (+{omitted_top} top-level symbols omitted in L{min_start}-L{max_end}{nested_tag}; use filter)"
    );
    let short_hint = format!("\n... (+{omitted_top} more; use filter)");
    if let Some(hint) = [full, short_hint]
        .into_iter()
        .find(|s| fits_budget(s, avail_chars, avail_bytes))
    {
        return Some(hint);
    }
    if require_hint {
        return None;
    }
    let compact = if nested_total_count > 0 {
        format!(
            "\n... (+{omitted_top} more + {nested_total_count} nested, L{min_start}-L{max_end})"
        )
    } else {
        format!("\n... (+{omitted_top} more in L{min_start}-L{max_end})")
    };
    [compact, "\n...".to_string()]
        .into_iter()
        .find(|cand| fits_budget(cand, avail_chars, avail_bytes))
}

pub(super) fn pick_top_level_omission_footer(
    omitted_top: usize,
    min_start: usize,
    max_end: usize,
    nested_total_count: usize,
    avail_chars: usize,
    avail_bytes: usize,
) -> Option<String> {
    pick_top_level_omission_footer_inner(
        omitted_top,
        min_start,
        max_end,
        nested_total_count,
        avail_chars,
        avail_bytes,
        false,
    )
}

fn pick_exported_priority_footer(
    omitted_top: usize,
    min_start: usize,
    max_end: usize,
    nested_total_count: usize,
    only_private_omitted: bool,
    avail_chars: usize,
    avail_bytes: usize,
) -> Option<String> {
    let nested_tag = if nested_total_count > 0 {
        ", plus nested"
    } else {
        ""
    };
    let full = if only_private_omitted {
        format!(
            "\n... (+{omitted_top} non-exported top-level symbols omitted across L{min_start}-L{max_end}{nested_tag}; use filter)"
        )
    } else {
        format!(
            "\n... (+{omitted_top} top-level symbols omitted across L{min_start}-L{max_end}{nested_tag}; exported prioritized; use filter)"
        )
    };
    let compact = if only_private_omitted {
        format!("\n... (+{omitted_top} private omitted, L{min_start}-L{max_end})")
    } else {
        format!("\n... (+{omitted_top} omitted, exported prioritized, L{min_start}-L{max_end})")
    };
    [full, compact, format!("\n... (+{omitted_top} omitted)")]
        .into_iter()
        .find(|cand| fits_budget(cand, avail_chars, avail_bytes))
}

pub(super) fn try_pack_all_top_and_backfill_nested(
    ctx: &TopPackContext<'_>,
    header: &str,
    top_depth: usize,
    by_depth: &BTreeMap<usize, Vec<usize>>,
    top_chars: usize,
    top_bytes: usize,
) -> Option<(String, usize)> {
    if top_chars > ctx.char_budget || top_bytes > ctx.byte_budget {
        return None;
    }

    let mut nested_order: Vec<usize> = Vec::with_capacity(ctx.nested_total_count);
    for (&depth, indices) in by_depth {
        if depth != top_depth {
            nested_order.extend(indices.iter().copied());
        }
    }
    let n = nested_order.len();
    if n == 0 {
        return Some((
            format!("{header}\n{}", join_item_lines(ctx.items, ctx.top_indices)),
            0,
        ));
    }

    let mut suffix_min_start = vec![0usize; n];
    let mut suffix_max_end = vec![0usize; n];
    for pos in (0..n).rev() {
        let sym = &ctx.symbols[nested_order[pos]];
        if pos + 1 < n {
            suffix_min_start[pos] = sym.start_line.min(suffix_min_start[pos + 1]);
            suffix_max_end[pos] = sym.end_line.max(suffix_max_end[pos + 1]);
        } else {
            suffix_min_start[pos] = sym.start_line;
            suffix_max_end[pos] = sym.end_line;
        }
    }

    let mut selected: HashSet<usize> = ctx.top_indices.iter().copied().collect();
    let mut chosen_footer = pick_nested_omission_footer(
        n,
        suffix_min_start[0],
        suffix_max_end[0],
        ctx.char_budget - top_chars,
        ctx.byte_budget - top_bytes,
        false,
    )?;
    let mut keep_hint = chosen_footer.contains("filter");

    let mut used_chars = top_chars;
    let mut used_bytes = top_bytes;

    for (pos, &idx) in nested_order.iter().enumerate() {
        let item = &ctx.items[idx];
        let cand_chars = used_chars + item.chars;
        let cand_bytes = used_bytes + item.bytes;
        if cand_chars > ctx.char_budget || cand_bytes > ctx.byte_budget {
            break;
        }
        let next_omitted = n - (pos + 1);
        if next_omitted == 0 {
            selected.insert(idx);
            chosen_footer.clear();
            break;
        }
        let next_start = suffix_min_start[pos + 1];
        if let Some(footer) = pick_nested_omission_footer(
            next_omitted,
            next_start,
            suffix_max_end[pos + 1],
            ctx.char_budget - cand_chars,
            ctx.byte_budget - cand_bytes,
            keep_hint,
        ) {
            selected.insert(idx);
            used_chars = cand_chars;
            used_bytes = cand_bytes;
            if footer.contains("filter") {
                keep_hint = true;
            }
            chosen_footer = footer;
        } else {
            break;
        }
    }

    let mut ordered: Vec<usize> = selected.into_iter().collect();
    ordered.sort_unstable();
    let body = join_item_lines(ctx.items, &ordered);
    Some((
        format!("{header}\n{body}{chosen_footer}"),
        ctx.symbols.len() - ordered.len(),
    ))
}

pub(super) fn build_top_suffix_line_bounds(
    symbols: &[FlatSymbol],
    top_indices: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let m = top_indices.len();
    let mut suffix_min_start = vec![0usize; m];
    let mut suffix_max_end = vec![0usize; m];
    for k in (0..m).rev() {
        let sym = &symbols[top_indices[k]];
        if k + 1 == m {
            suffix_min_start[k] = sym.start_line;
            suffix_max_end[k] = sym.end_line;
        } else {
            suffix_min_start[k] = sym.start_line.min(suffix_min_start[k + 1]);
            suffix_max_end[k] = sym.end_line.max(suffix_max_end[k + 1]);
        }
    }
    (suffix_min_start, suffix_max_end)
}

pub(super) fn try_pack_exported_priority_sample(
    ctx: &TopPackContext<'_>,
) -> Option<(Vec<usize>, String)> {
    const MIN_OMIT_FOOTER_LEN: usize = 28;
    let exported_top: Vec<usize> = ctx
        .top_indices
        .iter()
        .copied()
        .filter(|&idx| ctx.symbols[idx].is_public_api())
        .collect();
    if exported_top.is_empty() || exported_top.len() == ctx.top_indices.len() {
        return None;
    }
    let private_top: Vec<usize> = ctx
        .top_indices
        .iter()
        .copied()
        .filter(|&idx| !ctx.symbols[idx].is_public_api())
        .collect();

    let exp_chars: usize = ctx.header_chars
        + exported_top
            .iter()
            .map(|&idx| ctx.items[idx].chars)
            .sum::<usize>();
    let exp_bytes: usize = ctx.header_bytes
        + exported_top
            .iter()
            .map(|&idx| ctx.items[idx].bytes)
            .sum::<usize>();

    let mut picked_set: HashSet<usize> = HashSet::new();
    let only_private_omitted: bool;

    if exp_chars + MIN_OMIT_FOOTER_LEN <= ctx.char_budget
        && exp_bytes + MIN_OMIT_FOOTER_LEN <= ctx.byte_budget
    {
        picked_set.extend(exported_top.iter().copied());
        only_private_omitted = true;
        let (mut used_chars, mut used_bytes, mut rem_priv) = (exp_chars, exp_bytes, 0usize);
        for &idx in &private_top {
            let item = &ctx.items[idx];
            if used_chars + item.chars + 48 <= ctx.char_budget
                && used_bytes + item.bytes + 48 <= ctx.byte_budget
            {
                picked_set.insert(idx);
                used_chars += item.chars;
                used_bytes += item.bytes;
            } else {
                rem_priv += 1;
            }
        }
        if rem_priv == 0 {
            return None;
        }
    } else {
        let (mut used_chars, mut used_bytes) = (ctx.header_chars, ctx.header_bytes);
        for &idx in &exported_top {
            let item = &ctx.items[idx];
            if used_chars + item.chars + MIN_OMIT_FOOTER_LEN <= ctx.char_budget
                && used_bytes + item.bytes + MIN_OMIT_FOOTER_LEN <= ctx.byte_budget
            {
                picked_set.insert(idx);
                used_chars += item.chars;
                used_bytes += item.bytes;
            } else {
                break;
            }
        }
        if picked_set.is_empty() {
            return None;
        }
        only_private_omitted = false;
    }

    let mut picked = Vec::with_capacity(picked_set.len());
    let (mut used_chars, mut used_bytes, mut omitted_top) =
        (ctx.header_chars, ctx.header_bytes, 0usize);
    let (mut min_start, mut max_end) = (usize::MAX, 0usize);
    for &idx in ctx.top_indices {
        if picked_set.contains(&idx) {
            picked.push(idx);
            used_chars += ctx.items[idx].chars;
            used_bytes += ctx.items[idx].bytes;
        } else {
            omitted_top += 1;
            let sym = &ctx.symbols[idx];
            min_start = min_start.min(sym.start_line);
            max_end = max_end.max(sym.end_line);
        }
    }
    if omitted_top == 0 || picked.is_empty() {
        return None;
    }

    let footer = pick_exported_priority_footer(
        omitted_top,
        min_start,
        max_end,
        ctx.nested_total_count,
        only_private_omitted,
        ctx.char_budget.saturating_sub(used_chars),
        ctx.byte_budget.saturating_sub(used_bytes),
    )?;
    Some((picked, footer))
}

fn pack_top_prefix_pass(
    ctx: &TopPackContext<'_>,
    suffix_min_start: &[usize],
    suffix_max_end: &[usize],
    require_hint: bool,
) -> (usize, String) {
    let m = ctx.top_indices.len();
    let (mut used_chars, mut used_bytes, mut picked_count) =
        (ctx.header_chars, ctx.header_bytes, 0usize);
    let mut chosen_footer = String::new();

    for k in 0..m.saturating_sub(1) {
        let next_omitted = m - (k + 1);
        let item = &ctx.items[ctx.top_indices[k]];
        if used_chars + item.chars > ctx.char_budget || used_bytes + item.bytes > ctx.byte_budget {
            break;
        }
        let next_start = suffix_min_start[k + 1];
        if let Some(f) = pick_top_level_omission_footer_inner(
            next_omitted,
            next_start,
            suffix_max_end[k + 1],
            ctx.nested_total_count,
            ctx.char_budget - (used_chars + item.chars),
            ctx.byte_budget - (used_bytes + item.bytes),
            require_hint,
        ) {
            used_chars += item.chars;
            used_bytes += item.bytes;
            picked_count = k + 1;
            chosen_footer = f;
        } else {
            break;
        }
    }
    (picked_count, chosen_footer)
}

pub(super) fn try_pack_top_prefix(
    ctx: &TopPackContext<'_>,
    suffix_min_start: &[usize],
    suffix_max_end: &[usize],
) -> (usize, String) {
    let preferred = pack_top_prefix_pass(ctx, suffix_min_start, suffix_max_end, true);
    if preferred.0 > 0 {
        return preferred;
    }
    pack_top_prefix_pass(ctx, suffix_min_start, suffix_max_end, false)
}
