//! Compact AST skeleton fallback for oversized symbol slices under tight budgets.

use super::render::{FileResult, wire_bytes};
use super::window::Window;
use crate::lang::split_normalized_lines;
use crate::render::budget_pack::format_symbol_line;
use crate::render::filter::{FlatSymbol, filter_and_flatten_symbols};
use crate::render::signatures::{format_compact_signature_item, format_signature_item};
use agyrs_core::OutlineSymbol;
use agyrs_core::lang::FileLang;
use std::sync::Arc;

pub(super) struct SkeletonSource {
    pub(super) source: Arc<str>,
    pub(super) symbols: Arc<[OutlineSymbol]>,
    pub(super) lang: Option<FileLang>,
}

#[derive(Clone, Copy)]
pub(super) struct SkeletonCaps {
    pub(super) chars: usize,
    pub(super) bytes: usize,
}

fn fits_caps(text: &str, caps: SkeletonCaps) -> bool {
    text.chars().count() <= caps.chars && wire_bytes(text) <= caps.bytes
}

fn select_window_symbols(flat: Vec<FlatSymbol>, w: &Window) -> Vec<FlatSymbol> {
    let spans = w.symbol_spans();
    let mut selected: Vec<FlatSymbol> = if !spans.is_empty() {
        flat.iter()
            .filter(|sym| {
                spans
                    .iter()
                    .any(|&(s, e)| sym.start_line >= s && sym.end_line <= e)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if selected.is_empty() {
        selected = flat
            .iter()
            .filter(|sym| sym.start_line >= w.start && sym.end_line <= w.end)
            .cloned()
            .collect();
    }
    if selected.is_empty() {
        selected = flat
            .into_iter()
            .filter(|sym| sym.start_line <= w.end && sym.end_line >= w.start)
            .collect();
    }
    if let Some(min_depth) = selected.iter().map(|s| s.depth).min()
        && min_depth > 0
    {
        for sym in &mut selected {
            sym.depth -= min_depth;
        }
    }
    selected
}

fn pack_progressive_items(
    header: &str,
    items: &[String],
    resume: &str,
    caps: SkeletonCaps,
) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let full = format!("{header}\n{}\n{resume}", items.join("\n"));
    if fits_caps(&full, caps) {
        return Some(full);
    }

    let mut body = String::new();
    let mut kept = 0usize;
    for (idx, item) in items.iter().enumerate() {
        let candidate_body = if body.is_empty() {
            item.clone()
        } else {
            format!("{body}\n{item}")
        };
        let remaining = items.len().saturating_sub(idx + 1);
        let candidate = if remaining > 0 {
            format!("{header}\n{candidate_body}\n  ... (+{remaining} more symbols)\n{resume}")
        } else {
            format!("{header}\n{candidate_body}\n{resume}")
        };
        if fits_caps(&candidate, caps) {
            body = candidate_body;
            kept += 1;
        } else {
            break;
        }
    }
    if kept > 0 {
        let remaining = items.len() - kept;
        let out = if remaining > 0 {
            format!("{header}\n{body}\n  ... (+{remaining} more symbols)\n{resume}")
        } else {
            format!("{header}\n{body}\n{resume}")
        };
        if fits_caps(&out, caps) {
            return Some(out);
        }
    }
    None
}

fn render_skeleton_with_resume(
    file: &FileResult,
    w: &Window,
    skeleton: Option<&SkeletonSource>,
    header: &str,
    resume: &str,
    caps: SkeletonCaps,
) -> Option<String> {
    let compact_header = format!(
        "{} L{}-L{} ({})",
        file.display,
        w.start,
        w.end,
        w.labels.join(", ")
    );

    if let Some(skel) = skeleton {
        let flat = filter_and_flatten_symbols(&skel.symbols, false, None, None);
        let matched = select_window_symbols(flat, w);
        if !matched.is_empty() {
            let lines = split_normalized_lines(&skel.source);
            let full_sigs: Vec<String> = matched
                .iter()
                .map(|sym| format_signature_item(&lines, sym, skel.lang, true))
                .collect();
            if let Some(out) = pack_progressive_items(header, &full_sigs, resume, caps) {
                return Some(out);
            }

            let compact_sigs: Vec<String> = matched
                .iter()
                .map(|sym| format_compact_signature_item(&lines, sym, skel.lang))
                .collect();
            if let Some(out) = pack_progressive_items(header, &compact_sigs, resume, caps) {
                return Some(out);
            }

            let symbol_lines: Vec<String> = matched.iter().map(format_symbol_line).collect();
            if let Some(out) = pack_progressive_items(header, &symbol_lines, resume, caps) {
                return Some(out);
            }

            if let Some(out) = pack_progressive_items(&compact_header, &compact_sigs, resume, caps)
            {
                return Some(out);
            }
            if let Some(out) = pack_progressive_items(&compact_header, &symbol_lines, resume, caps)
            {
                return Some(out);
            }
            let min_line = format!("{}\n{resume}", symbol_lines[0]);
            if fits_caps(&min_line, caps) {
                return Some(min_line);
            }
        }
    }

    for hdr in [header, compact_header.as_str()] {
        let with_note = format!("{hdr}\n[skeleton fallback: AST symbols unavailable]\n{resume}");
        if fits_caps(&with_note, caps) {
            return Some(with_note);
        }
        let plain = format!("{hdr}\n{resume}");
        if fits_caps(&plain, caps) {
            return Some(plain);
        }
    }
    None
}

pub(super) fn render_symbol_skeleton(
    file: &FileResult,
    w: &Window,
    input: usize,
    skeleton: Option<&SkeletonSource>,
    header: &str,
    caps: SkeletonCaps,
) -> Option<String> {
    let primary = file.resume_hint(w.start, w.end);
    if let Some(out) = render_skeleton_with_resume(file, w, skeleton, header, &primary, caps) {
        return Some(out);
    }
    if let Some(compact) = file.compact_encoded_hint(input, w.start, w.end) {
        return render_skeleton_with_resume(file, w, skeleton, header, &compact, caps);
    }
    None
}
