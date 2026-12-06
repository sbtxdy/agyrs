//! Empty-match and directory-omission footer notes for `quick_outline`.

use agyrs_core::OutlineSymbol;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::render::filter::{
    KindFilter, SymbolFilter, collect_available_kinds_into, format_available_kinds,
};

pub(crate) struct EmptyMatchNoteCtx<'a> {
    pub(crate) symbols: &'a Arc<Vec<OutlineSymbol>>,
    pub(crate) total_detected: usize,
    pub(crate) exported_only: bool,
    pub(crate) allow_auto_fallback: bool,
    pub(crate) raw_filter: Option<&'a str>,
    pub(crate) raw_kinds: Option<&'a str>,
    pub(crate) filter_matcher: Option<&'a SymbolFilter>,
    pub(crate) kind_filter: Option<&'a KindFilter>,
}

pub(crate) fn format_empty_match_note(ctx: &EmptyMatchNoteCtx<'_>) -> String {
    let total_detected = ctx.total_detected;
    if total_detected > 0
        && (ctx.raw_filter.is_some() || ctx.raw_kinds.is_some() || ctx.exported_only)
    {
        let exp_part = if ctx.exported_only {
            " exported_only"
        } else {
            ""
        };
        let kinds_part = match ctx.raw_kinds {
            Some(k) => format!(" kinds \"{k}\""),
            None => String::new(),
        };
        let filt_part = match ctx.raw_filter {
            Some(f) => {
                let quoted = serde_json::to_string(f).unwrap_or_else(|_| format!("\"{f}\""));
                format!(" filter {quoted}")
            }
            None => String::new(),
        };
        let avail_part = if ctx.kind_filter.is_some() {
            let mut kinds = BTreeSet::new();
            collect_available_kinds_into(
                ctx.symbols,
                ctx.exported_only,
                ctx.filter_matcher,
                &mut kinds,
            );
            if kinds.is_empty() && ctx.allow_auto_fallback && ctx.exported_only {
                collect_available_kinds_into(ctx.symbols, false, ctx.filter_matcher, &mut kinds);
            }
            format_available_kinds(&kinds)
                .map(|list| format!("; available kinds: {list}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        format!(
            "(0 of {total_detected} symbols matched{exp_part}{kinds_part}{filt_part}{avail_part})"
        )
    } else {
        "(no top-level symbols detected)".to_string()
    }
}

pub(crate) struct DirOmittedNote<'a> {
    pub(crate) omitted_dir_files: usize,
    pub(crate) omitted_private_symbols: usize,
    pub(crate) omitted_private_in_shown: usize,
    pub(crate) sections_empty: bool,
    pub(crate) effective_exported_only: bool,
    pub(crate) implicit_dir_exported_only: bool,
    pub(crate) has_query_filters: bool,
    pub(crate) include_avail_kinds: bool,
    pub(crate) omitted_dir_kinds: &'a BTreeSet<String>,
}

pub(crate) fn format_dir_omitted_note(ctx: &DirOmittedNote<'_>) -> Option<String> {
    let sym_word = |n: usize| if n == 1 { "symbol" } else { "symbols" };
    if ctx.omitted_dir_files == 0 {
        if ctx.implicit_dir_exported_only && ctx.omitted_private_symbols > 0 {
            let n = ctx.omitted_private_symbols;
            return Some(format!(
                "({n} private {} omitted under default exported_only: true; pass exported_only: false to include private symbols)",
                sym_word(n),
            ));
        }
        return None;
    }
    if ctx.effective_exported_only && !ctx.has_query_filters {
        return Some(if ctx.sections_empty {
            format!(
                "(0 exported symbols across {} files in directory; pass exported_only: false to include private symbols)",
                ctx.omitted_dir_files
            )
        } else if ctx.implicit_dir_exported_only && ctx.omitted_private_in_shown > 0 {
            let shown_priv = ctx.omitted_private_in_shown;
            format!(
                "({} files with no exported symbols omitted, plus {shown_priv} private {} in shown files; pass exported_only: false to include private symbols)",
                ctx.omitted_dir_files,
                sym_word(shown_priv),
            )
        } else {
            format!(
                "({} files with no exported symbols omitted; pass exported_only: false to include private symbols)",
                ctx.omitted_dir_files
            )
        });
    }
    let avail = if ctx.include_avail_kinds {
        format_available_kinds(ctx.omitted_dir_kinds)
            .map(|list| format!("; available kinds: {list}"))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let priv_hint = if ctx.implicit_dir_exported_only && ctx.omitted_private_symbols > 0 {
        let n = ctx.omitted_private_symbols;
        format!(
            "; {n} private {} omitted under default exported_only: true — pass exported_only: false to include private symbols",
            sym_word(n)
        )
    } else {
        String::new()
    };
    Some(if ctx.sections_empty {
        format!(
            "(0 matching symbols across {} files in directory{avail}{priv_hint})",
            ctx.omitted_dir_files
        )
    } else {
        format!(
            "({} files had 0 matching symbols{avail}{priv_hint})",
            ctx.omitted_dir_files
        )
    })
}
