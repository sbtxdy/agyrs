//! Multi-file water-filling budget packer and progressive signature degradation.

use super::filter::FlatSymbol;
use super::sample::{
    TopPackContext, build_top_suffix_line_bounds, pick_top_level_omission_footer,
    try_pack_all_top_and_backfill_nested, try_pack_exported_priority_sample, try_pack_top_prefix,
};
use super::signatures::{format_compact_signature_item, format_signature_item};
use crate::lang::split_normalized_lines;
use agyrs_core::budget::{
    compute_water_fill_budgets, enforce_char_and_byte_budget, fit_sections, slice_safe_chars,
    slice_safe_chars_tail,
};
use agyrs_core::lang::FileLang;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

const SIGS_OMITTED_NOTICE: &str = "[signatures omitted due to budget]";

/// Defers degraded `no_fields` and `compact` signature rendering until budget overflow occurs.
pub(crate) struct LazySignatureSource {
    normalized: Arc<str>,
    lang: Option<FileLang>,
    has_name_filter: bool,
    no_fields: OnceLock<Option<Vec<String>>>,
    compact: OnceLock<Vec<String>>,
}

impl LazySignatureSource {
    pub(crate) fn new(normalized: Arc<str>, lang: Option<FileLang>, has_name_filter: bool) -> Self {
        Self {
            normalized,
            lang,
            has_name_filter,
            no_fields: OnceLock::new(),
            compact: OnceLock::new(),
        }
    }

    fn no_fields(&self, symbols: &[FlatSymbol], formatted: &[String]) -> Option<&[String]> {
        self.no_fields
            .get_or_init(|| {
                let any_fields = symbols
                    .iter()
                    .any(|s| !s.fields.is_empty() && !(self.has_name_filter && !s.is_match));
                if !any_fields {
                    return None;
                }
                let lines = split_normalized_lines(&self.normalized);
                let mut changed = false;
                let items: Vec<String> = symbols
                    .iter()
                    .enumerate()
                    .map(|(idx, sym)| {
                        if (self.has_name_filter && !sym.is_match) || sym.fields.is_empty() {
                            return formatted[idx].clone();
                        }
                        let rendered = format_signature_item(&lines, sym, self.lang, false);
                        if rendered != formatted[idx] {
                            changed = true;
                        }
                        rendered
                    })
                    .collect();
                changed.then_some(items)
            })
            .as_deref()
    }

    fn compact(&self, symbols: &[FlatSymbol]) -> &[String] {
        self.compact.get_or_init(|| {
            let lines = split_normalized_lines(&self.normalized);
            symbols
                .iter()
                .map(|sym| {
                    if self.has_name_filter && !sym.is_match {
                        format_symbol_line(sym)
                    } else {
                        format_compact_signature_item(&lines, sym, self.lang)
                    }
                })
                .collect()
        })
    }
}

pub(crate) enum RenderedSection {
    Outline {
        header: String,
        symbols: Vec<FlatSymbol>,
        formatted_items: Option<Vec<String>>,
        lazy_sigs: Option<LazySignatureSource>,
        full_text: String,
        is_filtered: bool,
    },
    Static {
        full_text: String,
    },
}

struct SignatureItems<'a> {
    formatted: Option<&'a [String]>,
    no_fields: Option<&'a [String]>,
    compact: Option<&'a [String]>,
}

#[derive(Clone, Copy)]
enum SignatureDegradeTier {
    NoFields,
    Compact,
    Hybrid,
}

impl RenderedSection {
    fn full_text(&self) -> &str {
        match self {
            Self::Outline { full_text, .. } | Self::Static { full_text } => full_text,
        }
    }
}

pub(super) struct FormattedOutlineItem {
    pub line: String,
    pub chars: usize,
    pub bytes: usize,
}

pub(super) fn join_item_lines(items: &[FormattedOutlineItem], indices: &[usize]) -> String {
    indices
        .iter()
        .map(|&idx| items[idx].line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_outline_batch_tip(omitted_files: usize) -> String {
    if omitted_files == 1 {
        "[tip: symbols omitted in 1 file; use filter]\n".to_owned()
    } else {
        format!("[tip: symbols omitted in {omitted_files} files; use smaller batches or filter]\n")
    }
}

/// Keep the distinguishing suffix of long identifiers, after filtering and deduplication.
pub(super) fn display_symbol_name(name: &str) -> Cow<'_, str> {
    const LIMIT: usize = 80;
    const TAIL: usize = 24;
    if slice_safe_chars(name, LIMIT).len() == name.len() {
        return Cow::Borrowed(name);
    }
    let head = slice_safe_chars(name, LIMIT - TAIL - 3);
    let tail = slice_safe_chars_tail(name, TAIL);
    Cow::Owned(format!("{head}...{tail}"))
}

pub(crate) fn format_symbol_line(s: &FlatSymbol) -> String {
    let indent = "  ".repeat(s.depth);
    let span = if s.end_line > s.start_line {
        format!("L{}-L{}", s.start_line, s.end_line)
    } else {
        format!("L{}", s.start_line)
    };
    let name = display_symbol_name(&s.name);
    match s.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(detail) => format!("{indent}{span} [{}] {name} ({detail})", s.kind),
        None => format!("{indent}{span} [{}] {name}", s.kind),
    }
}

fn build_formatted_items(
    symbols: &[FlatSymbol],
    preset: Option<&[String]>,
) -> Vec<FormattedOutlineItem> {
    symbols
        .iter()
        .enumerate()
        .map(|(idx, sym)| {
            let line = preset
                .and_then(|p| p.get(idx))
                .cloned()
                .unwrap_or_else(|| format_symbol_line(sym));
            let chars = line.chars().count() + 1;
            let bytes = line.len() + 1;
            FormattedOutlineItem { line, chars, bytes }
        })
        .collect()
}

fn build_hybrid_signature_items(symbols: &[FlatSymbol], compact: &[String]) -> Option<Vec<String>> {
    let has_exported = symbols.iter().any(FlatSymbol::is_public_api);
    let has_private = symbols.iter().any(|s| !s.is_public_api());
    if !has_exported || !has_private {
        return None;
    }
    Some(
        symbols
            .iter()
            .enumerate()
            .map(|(idx, sym)| {
                if sym.is_public_api() {
                    compact
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| format_symbol_line(sym))
                } else {
                    format_symbol_line(sym)
                }
            })
            .collect(),
    )
}

#[derive(Clone, Copy)]
struct TopPackBudget {
    chars: usize,
    bytes: usize,
}

fn try_pack_all_top_for_items(
    header: &str,
    symbols: &[FlatSymbol],
    items: &[FormattedOutlineItem],
    top_depth: usize,
    top_indices: &[usize],
    by_depth: &BTreeMap<usize, Vec<usize>>,
    budget: TopPackBudget,
) -> Option<(String, usize)> {
    let (char_budget, byte_budget) = (budget.chars, budget.bytes);
    let header_chars = header.chars().count();
    let header_bytes = header.len();
    let nested_total_count = symbols.len().saturating_sub(top_indices.len());
    let top_chars: usize = header_chars
        + top_indices
            .iter()
            .map(|&idx| items[idx].chars)
            .sum::<usize>();
    let top_bytes: usize = header_bytes
        + top_indices
            .iter()
            .map(|&idx| items[idx].bytes)
            .sum::<usize>();

    if nested_total_count == 0 {
        if top_chars <= char_budget && top_bytes <= byte_budget {
            return Some((
                format!("{header}\n{}", join_item_lines(items, top_indices)),
                0,
            ));
        }
        return None;
    }

    let ctx = TopPackContext {
        symbols,
        items,
        top_indices,
        nested_total_count,
        header_chars,
        header_bytes,
        char_budget,
        byte_budget,
    };
    try_pack_all_top_and_backfill_nested(&ctx, header, top_depth, by_depth, top_chars, top_bytes)
}

fn pack_outline_to_budget(
    header: &str,
    symbols: &[FlatSymbol],
    sigs: SignatureItems<'_>,
    char_budget: usize,
    byte_budget: usize,
    is_filtered: bool,
) -> (String, usize) {
    let mut by_depth: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, sym) in symbols.iter().enumerate() {
        by_depth.entry(sym.depth).or_default().push(idx);
    }
    let top_depth = by_depth.keys().next().copied().unwrap_or(0);
    let top_indices = by_depth.get(&top_depth).map(Vec::as_slice).unwrap_or(&[]);
    let nested_total_count = symbols.len().saturating_sub(top_indices.len());

    let budget = TopPackBudget {
        chars: char_budget,
        bytes: byte_budget,
    };
    let try_pack = |hdr: &str, items: &[FormattedOutlineItem]| {
        try_pack_all_top_for_items(
            hdr,
            symbols,
            items,
            top_depth,
            top_indices,
            &by_depth,
            budget,
        )
    };
    let primary_items = build_formatted_items(symbols, sigs.formatted);
    if let Some(packed) = try_pack(header, &primary_items) {
        return packed;
    }

    let mut fallback_items = primary_items;
    if let Some(no_fields) = sigs.no_fields {
        let no_fields_formatted = build_formatted_items(symbols, Some(no_fields));
        if let Some(packed) = try_pack(header, &no_fields_formatted) {
            return packed;
        }
        fallback_items = no_fields_formatted;
    }

    if let Some(compact) = sigs.compact {
        let compact_formatted = build_formatted_items(symbols, Some(compact));
        if let Some(packed) = try_pack(header, &compact_formatted) {
            return packed;
        }
        if let Some(hybrid) = build_hybrid_signature_items(symbols, compact) {
            let hybrid_formatted = build_formatted_items(symbols, Some(&hybrid));
            if let Some(packed) = try_pack(header, &hybrid_formatted) {
                return packed;
            }
            fallback_items = hybrid_formatted;
        } else {
            fallback_items = compact_formatted;
        }
    }

    let bare_header_owned = format!("{header}\n{SIGS_OMITTED_NOTICE}");
    let mut effective_header = header;
    if sigs.formatted.is_some() {
        let bare_items = build_formatted_items(symbols, None);
        if bare_header_owned.chars().count() + 16 <= char_budget
            && bare_header_owned.len() + 16 <= byte_budget
        {
            effective_header = &bare_header_owned;
        }
        if let Some(packed) = try_pack(effective_header, &bare_items) {
            return packed;
        }
        fallback_items = bare_items;
    }

    let header_chars = effective_header.chars().count();
    let header_bytes = effective_header.len();
    let ctx = TopPackContext {
        symbols,
        items: &fallback_items,
        top_indices,
        nested_total_count,
        header_chars,
        header_bytes,
        char_budget,
        byte_budget,
    };

    if !is_filtered && let Some((picked, footer)) = try_pack_exported_priority_sample(&ctx) {
        let body = join_item_lines(&fallback_items, &picked);
        return (
            format!("{effective_header}\n{body}{footer}"),
            symbols.len() - picked.len(),
        );
    }

    let (suffix_min_start, suffix_max_end) = build_top_suffix_line_bounds(symbols, top_indices);
    let (picked_count, footer) = try_pack_top_prefix(&ctx, &suffix_min_start, &suffix_max_end);
    if picked_count > 0 {
        let body = join_item_lines(&fallback_items, &top_indices[..picked_count]);
        return (
            format!("{effective_header}\n{body}{footer}"),
            symbols.len() - picked_count,
        );
    }

    if !top_indices.is_empty()
        && let Some(fallback_footer) = pick_top_level_omission_footer(
            top_indices.len(),
            suffix_min_start[0],
            suffix_max_end[0],
            nested_total_count,
            char_budget.saturating_sub(header_chars),
            byte_budget.saturating_sub(header_bytes),
        )
    {
        return (
            format!("{effective_header}{fallback_footer}"),
            symbols.len(),
        );
    }
    (effective_header.to_string(), symbols.len())
}

fn render_hybrid_or_compact(
    header: &str,
    symbols: &[FlatSymbol],
    lazy: &LazySignatureSource,
) -> String {
    let compact = lazy.compact(symbols);
    match build_hybrid_signature_items(symbols, compact) {
        Some(hyb) => format!("{header}\n{}", hyb.join("\n")),
        None => format!("{header}\n{}", compact.join("\n")),
    }
}

fn try_assemble_degraded_signatures(
    section_entries: &[RenderedSection],
    separator: &str,
    body_max_chars: usize,
    body_max_bytes: usize,
    tier: SignatureDegradeTier,
) -> Option<String> {
    let mut rendered = Vec::with_capacity(section_entries.len());
    for entry in section_entries {
        let text = match (tier, entry) {
            (
                SignatureDegradeTier::NoFields,
                RenderedSection::Outline {
                    header,
                    symbols,
                    formatted_items: Some(formatted),
                    lazy_sigs: Some(lazy),
                    ..
                },
            ) => match lazy.no_fields(symbols, formatted) {
                Some(items) => format!("{header}\n{}", items.join("\n")),
                None => entry.full_text().to_string(),
            },
            (
                SignatureDegradeTier::Compact,
                RenderedSection::Outline {
                    header,
                    symbols,
                    lazy_sigs: Some(lazy),
                    ..
                },
            ) => format!("{header}\n{}", lazy.compact(symbols).join("\n")),
            (
                SignatureDegradeTier::Hybrid,
                RenderedSection::Outline {
                    header,
                    symbols,
                    lazy_sigs: Some(lazy),
                    ..
                },
            ) => render_hybrid_or_compact(header, symbols, lazy),
            _ => entry.full_text().to_string(),
        };
        rendered.push(text);
    }
    let joined = rendered.join(separator);
    (joined.chars().count() <= body_max_chars && joined.len() <= body_max_bytes).then_some(joined)
}

fn effective_section_weight(entry: &RenderedSection) -> (usize, usize) {
    if let RenderedSection::Outline {
        header,
        symbols,
        lazy_sigs: Some(lazy),
        ..
    } = entry
    {
        let text = render_hybrid_or_compact(header, symbols, lazy);
        return (text.chars().count(), text.len());
    }
    let full = entry.full_text();
    (full.chars().count(), full.len())
}

pub(crate) fn assemble_budgeted_sections(
    section_entries: &[RenderedSection],
    max_chars: usize,
    max_bytes: usize,
) -> String {
    assemble_budgeted_sections_with_status(section_entries, max_chars, max_bytes).0
}

pub(crate) fn assemble_budgeted_sections_with_status(
    section_entries: &[RenderedSection],
    max_chars: usize,
    max_bytes: usize,
) -> (String, bool) {
    if section_entries.is_empty() || max_chars == 0 || max_bytes == 0 {
        return (String::new(), !section_entries.is_empty());
    }

    let separator = "\n\n";
    let sep_count = section_entries.len().saturating_sub(1);
    let sep_chars = separator.chars().count() * sep_count;
    let sep_bytes = separator.len() * sep_count;

    let char_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| s.full_text().chars().count())
        .collect();
    let byte_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| s.full_text().len())
        .collect();
    let raw_chars: usize = char_sizes.iter().sum::<usize>() + sep_chars;
    let raw_bytes: usize = byte_sizes.iter().sum::<usize>() + sep_bytes;

    if raw_chars <= max_chars && raw_bytes <= max_bytes {
        return (
            section_entries
                .iter()
                .map(RenderedSection::full_text)
                .collect::<Vec<_>>()
                .join(separator),
            false,
        );
    }

    let has_no_fields = section_entries.iter().any(|s| {
        if let RenderedSection::Outline {
            symbols,
            formatted_items: Some(formatted),
            lazy_sigs: Some(lazy),
            ..
        } = s
        {
            lazy.no_fields(symbols, formatted).is_some()
        } else {
            false
        }
    });
    if has_no_fields
        && let Some(body) = try_assemble_degraded_signatures(
            section_entries,
            separator,
            max_chars,
            max_bytes,
            SignatureDegradeTier::NoFields,
        )
    {
        return (body, true);
    }

    let has_compact_sigs = section_entries.iter().any(|s| {
        matches!(
            s,
            RenderedSection::Outline {
                lazy_sigs: Some(_),
                ..
            }
        )
    });
    if has_compact_sigs {
        for tier in [SignatureDegradeTier::Compact, SignatureDegradeTier::Hybrid] {
            if let Some(body) = try_assemble_degraded_signatures(
                section_entries,
                separator,
                max_chars,
                max_bytes,
                tier,
            ) {
                return (body, true);
            }
        }
    }

    let weights: Vec<(usize, usize)> = section_entries
        .iter()
        .map(effective_section_weight)
        .collect();
    let weight_chars: Vec<usize> = weights.iter().map(|&(c, _)| c).collect();
    let weight_bytes: Vec<usize> = weights.iter().map(|&(_, b)| b).collect();

    let pack = |body_max_chars: usize, body_max_bytes: usize| {
        let char_budgets =
            compute_water_fill_budgets(&weight_chars, body_max_chars.saturating_sub(sep_chars));
        let byte_budgets =
            compute_water_fill_budgets(&weight_bytes, body_max_bytes.saturating_sub(sep_bytes));

        let mut omitted_files = 0;
        let sections: Vec<String> = section_entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let (text, omitted) = match entry {
                    RenderedSection::Outline {
                        header,
                        symbols,
                        formatted_items,
                        lazy_sigs,
                        full_text: _,
                        is_filtered,
                    } if char_sizes[idx] > char_budgets[idx]
                        || byte_sizes[idx] > byte_budgets[idx] =>
                    {
                        let no_fields = lazy_sigs.as_ref().and_then(|lazy| {
                            formatted_items
                                .as_deref()
                                .and_then(|fmt| lazy.no_fields(symbols, fmt))
                        });
                        let compact = lazy_sigs.as_ref().map(|lazy| lazy.compact(symbols));
                        pack_outline_to_budget(
                            header,
                            symbols,
                            SignatureItems {
                                formatted: formatted_items.as_deref(),
                                no_fields,
                                compact,
                            },
                            char_budgets[idx],
                            byte_budgets[idx],
                            *is_filtered,
                        )
                    }
                    RenderedSection::Outline { full_text, .. }
                    | RenderedSection::Static { full_text } => (full_text.clone(), 0),
                };
                omitted_files += usize::from(omitted > 0);
                // A header or static diagnostic alone may exceed its share. Cap it here
                // so fitting the joined response cannot cut symbols from another file.
                if text.len() > byte_budgets[idx] || text.chars().count() > char_budgets[idx] {
                    enforce_char_and_byte_budget(&text, char_budgets[idx], byte_budgets[idx])
                } else {
                    text
                }
            })
            .collect();

        let body = fit_sections(&sections, body_max_chars, body_max_bytes, separator);
        (body, omitted_files)
    };
    let (body, omitted_files) = pack(max_chars, max_bytes);
    if omitted_files == 0 {
        return (body, true);
    }
    let tip = format_outline_batch_tip(omitted_files);
    if body.chars().count() + tip.len() <= max_chars && body.len() + tip.len() <= max_bytes {
        return (tip + &body, true);
    }
    // Reserve the longest possible count before recomputing actual omissions.
    let reserve = format_outline_batch_tip(section_entries.len()).len();
    if max_chars <= reserve + 200 || max_bytes <= reserve + 200 {
        return (body, true);
    }
    let (body, omitted_files) = pack(max_chars - reserve, max_bytes - reserve);
    if omitted_files == 0 {
        return (body, true);
    }
    (format_outline_batch_tip(omitted_files) + &body, true)
}
