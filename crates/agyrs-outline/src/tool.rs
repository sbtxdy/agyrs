//! `quick_outline` domain request, parallel Rayon extraction, and budget packing.

use agyrs_core::budget::{MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, json_string_encoded_len};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, normalize_crlf_cow,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::lang::detect_file_lang;
use agyrs_core::paths::{extract_common_base_dir, validate_existing_dir};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, OutlineSymbol, ToolOutput, ToolRuntimeConfig};
use rayon::prelude::*;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::TreeSitterAstAnalyzer;
use crate::dir_scan::{OutlineTarget, expand_outline_paths, expand_outline_paths_with_cap};
use crate::lang::{count_source_lines, split_normalized_lines};
use crate::parse::missing_paths_error;
use crate::render::budget_pack::{
    LazySignatureSource, RenderedSection, assemble_budgeted_sections,
    assemble_budgeted_sections_with_status, format_symbol_line,
};
use crate::render::filter::{
    FlatSymbol, KindFilter, SymbolFilter, collect_available_kinds_into, count_methods,
    count_symbols, filter_and_flatten_symbols,
};
use crate::render::names::{
    assemble_names_sections, assemble_names_sections_with_status, collect_names_by_kind,
    count_additional_names, format_names_groups, is_scope_container_kind,
};
use crate::render::signatures::format_signature_item;
use crate::render::spill_pack::{maybe_spill_outline, render_body_with_status};
use crate::tool_notes::{
    DirOmittedNote, EmptyMatchNoteCtx, format_dir_omitted_note, format_empty_match_note,
};

pub use crate::parse::{
    MAX_OUTLINES, MAX_SYMBOLS_FILTER, OutlineRenderMode, QuickOutlineRequest,
    parse_quick_outline_from_json,
};

pub(crate) const MAX_OUTLINE_FILE_BYTES: u64 = 10 * 1024 * 1024;

struct OutlineExecutionOpts {
    base_cwd: PathBuf,
    paths: Vec<String>,
    encoding: RequestedEncoding,
    exported_only: Option<bool>,
    mode: Option<OutlineRenderMode>,
    precedence_note: Option<&'static str>,
    raw_filter: Option<String>,
    filter_matcher: Option<SymbolFilter>,
    raw_kinds: Option<String>,
    kind_filter: Option<KindFilter>,
    max_chars: usize,
    max_bytes: usize,
    mcp_response: bool,
    spill_enabled: bool,
    spill_max_chars: usize,
    workspace_engine: Option<&'static WorkspaceEngine>,
    dir_file_cap_override: Option<usize>,
}

struct ParsedFileData {
    abs_path: PathBuf,
    rel_display: String,
    from_dir: bool,
    normalized: Arc<str>,
    symbols: Arc<[OutlineSymbol]>,
    line_count: usize,
    total_detected: usize,
}

enum LoadedTarget {
    Parsed(ParsedFileData),
    Static { text: String, failed: bool },
}

fn load_single_target(target: OutlineTarget, opts: &OutlineExecutionOpts) -> LoadedTarget {
    match target {
        OutlineTarget::Invalid {
            header_label,
            error,
        } => LoadedTarget::Static {
            text: format!("## Outline: {header_label}\nERROR: {error}"),
            failed: true,
        },
        OutlineTarget::EmptyDir { display_path } => LoadedTarget::Static {
            text: format!("## Dir Outline: {display_path}\n(no supported source files found)"),
            failed: false,
        },
        OutlineTarget::File {
            abs_path,
            rel_display,
            from_dir,
            fingerprint,
            ram_text,
            canonical_path,
        } => load_file_target(
            abs_path,
            rel_display,
            from_dir,
            fingerprint,
            ram_text,
            canonical_path,
            opts,
        ),
    }
}

#[cfg(test)]
pub(crate) fn load_file_for_toctou_test(
    base_cwd: &Path,
    abs_path: PathBuf,
    rel_display: String,
    pre_fp: Option<FileFingerprint>,
    engine: &'static WorkspaceEngine,
) -> Option<(Arc<str>, Arc<[OutlineSymbol]>)> {
    let opts = OutlineExecutionOpts {
        base_cwd: base_cwd.to_path_buf(),
        paths: vec![rel_display.clone()],
        encoding: RequestedEncoding::Auto,
        exported_only: None,
        mode: None,
        precedence_note: None,
        raw_filter: None,
        filter_matcher: None,
        raw_kinds: None,
        kind_filter: None,
        max_chars: 16 * 1024,
        max_bytes: 64 * 1024,
        mcp_response: false,
        spill_enabled: false,
        spill_max_chars: 0,
        workspace_engine: Some(engine),
        dir_file_cap_override: None,
    };
    match load_file_target(abs_path, rel_display, false, pre_fp, None, None, &opts) {
        LoadedTarget::Parsed(p) => Some((p.normalized, p.symbols)),
        LoadedTarget::Static { .. } => None,
    }
}

fn load_file_target(
    abs_path: PathBuf,
    rel_display: String,
    from_dir: bool,
    pre_fp: Option<FileFingerprint>,
    pre_ram: Option<Arc<str>>,
    pre_canon: Option<PathBuf>,
    opts: &OutlineExecutionOpts,
) -> LoadedTarget {
    let analyzer = TreeSitterAstAnalyzer;
    let supported = analyzer.is_supported_path(&abs_path);

    // Directory targets hydrated from a freshly-synced WorkspaceEngine already carry verified
    // fingerprints and canonical paths, avoiding 200x redundant sync + metadata + canonicalize calls.
    let _repo_lease = if pre_fp.is_some() {
        None
    } else {
        opts.workspace_engine
            .and_then(|engine| engine.sync_tracked_path(&abs_path))
    };
    let mut cached_fp: Option<FileFingerprint> = None;
    let cached_hit = if opts.encoding == RequestedEncoding::Auto
        && supported
        && let Some(engine) = opts.workspace_engine
    {
        let fp_opt = if let Some(fp) = pre_fp {
            (fp.len <= MAX_OUTLINE_FILE_BYTES).then_some(fp)
        } else {
            std::fs::metadata(&abs_path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= MAX_OUTLINE_FILE_BYTES)
                .map(|m| FileFingerprint::from_metadata(&m))
        };
        if let Some(fp) = fp_opt {
            cached_fp = Some(fp);
            if let Some(ref canon) = pre_canon {
                engine.ast_cache().get_outline_canonical(canon, fp)
            } else {
                engine.ast_cache().get_outline(&abs_path, fp)
            }
        } else {
            None
        }
    } else {
        None
    };

    let (normalized_arc, symbols_arc): (Arc<str>, Arc<[OutlineSymbol]>) = if let Some(hit) =
        cached_hit
    {
        (hit.source_text, hit.symbols)
    } else if opts.encoding == RequestedEncoding::Auto
        && supported
        && let Some(ram) = pre_ram
        && ram.len() as u64 <= MAX_OUTLINE_FILE_BYTES
    {
        let source_arc: Arc<str> = match normalize_crlf_cow(&ram) {
            Cow::Borrowed(_) => ram,
            Cow::Owned(s) => Arc::from(s),
        };
        let symbols: Arc<[OutlineSymbol]> =
            Arc::from(analyzer.extract_symbols_from_str(&abs_path, &source_arc));
        if let Some(fp) = cached_fp
            && let Some(engine) = opts.workspace_engine
        {
            if let Some(ref canon) = pre_canon {
                engine.ast_cache().put_outline_canonical(
                    canon,
                    fp,
                    Arc::clone(&source_arc),
                    Arc::clone(&symbols),
                );
            } else {
                engine.ast_cache().put_outline(
                    &abs_path,
                    fp,
                    Arc::clone(&source_arc),
                    Arc::clone(&symbols),
                );
            }
        }
        (source_arc, symbols)
    } else {
        let (decoded, handle_fp) = match read_text_file_bounded_auto_gb_with_meta(
            &abs_path,
            MAX_OUTLINE_FILE_BYTES,
            opts.encoding,
            false,
        ) {
            Ok(BoundedTextReadWithMeta::Ok(d, meta)) => (d, FileFingerprint::from_metadata(&meta)),
            Ok(BoundedTextReadWithMeta::TooLarge(len)) => {
                return LoadedTarget::Static {
                    text: format!(
                        "## Outline: {rel_display}\n(file exceeds 10 MiB outline limit ({:.1} MiB); use read_file with StartLine/EndLine directly)",
                        len as f64 / (1024.0 * 1024.0)
                    ),
                    failed: false,
                };
            }
            Ok(BoundedTextReadWithMeta::NotRegularFile) => {
                return LoadedTarget::Static {
                    text: format!(
                        "## Outline: {rel_display}\nERROR: Path is not a regular file: {}",
                        abs_path.display()
                    ),
                    failed: true,
                };
            }
            Err(agyrs_core::encoding::TextEncodingError::Io { source, .. }) => {
                return LoadedTarget::Static {
                    text: format!(
                        "## Outline: {rel_display}\nERROR: {}",
                        crate::format_path_io_error(&source, &rel_display)
                    ),
                    failed: true,
                };
            }
            Err(e) => {
                return LoadedTarget::Static {
                    text: format!("## Outline: {rel_display}\nERROR: {e}"),
                    failed: true,
                };
            }
        };

        let normalized_str: String = match normalize_crlf_cow(&decoded.raw_content) {
            Cow::Borrowed(_) => decoded.raw_content,
            Cow::Owned(s) => s,
        };

        if !supported {
            let line_count = count_source_lines(&normalized_str);
            let header = format!("## Outline: {rel_display} ({line_count} lines)");
            let type_label = abs_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_else(|| {
                    abs_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| rel_display.clone())
                });
            return LoadedTarget::Static {
                text: format!(
                    "{header}\n(unsupported file type '{type_label}' for outline; use read_file directly)"
                ),
                failed: false,
            };
        }

        let symbols: Arc<[OutlineSymbol]> =
            Arc::from(analyzer.extract_symbols_from_str(&abs_path, &normalized_str));
        let source_arc: Arc<str> = Arc::from(normalized_str);
        if opts.encoding == RequestedEncoding::Auto
            && let Some(engine) = opts.workspace_engine
            && FileFingerprint::from_path(&abs_path) == Some(handle_fp)
        {
            if let Some(ref canon) = pre_canon {
                engine.ast_cache().put_outline_canonical(
                    canon,
                    handle_fp,
                    Arc::clone(&source_arc),
                    Arc::clone(&symbols),
                );
            } else {
                engine.ast_cache().put_outline(
                    &abs_path,
                    handle_fp,
                    Arc::clone(&source_arc),
                    Arc::clone(&symbols),
                );
            }
        }
        (source_arc, symbols)
    };

    let line_count = count_source_lines(&normalized_arc);
    let total_detected = count_symbols(&symbols_arc);
    LoadedTarget::Parsed(ParsedFileData {
        abs_path,
        rel_display,
        from_dir,
        normalized: normalized_arc,
        symbols: symbols_arc,
        line_count,
        total_detected,
    })
}

fn render_empty_match_note(
    parsed: &ParsedFileData,
    exported_only: bool,
    allow_auto_fallback: bool,
    opts: &OutlineExecutionOpts,
) -> String {
    format_empty_match_note(&EmptyMatchNoteCtx {
        symbols: &parsed.symbols,
        total_detected: parsed.total_detected,
        exported_only,
        allow_auto_fallback,
        raw_filter: opts.raw_filter.as_deref(),
        raw_kinds: opts.raw_kinds.as_deref(),
        filter_matcher: opts.filter_matcher.as_ref(),
        kind_filter: opts.kind_filter.as_ref(),
    })
}

fn render_detailed_section(
    parsed: &ParsedFileData,
    display_path: &str,
    flat: Vec<FlatSymbol>,
    signatures: bool,
    effective_exported_only: bool,
    allow_auto_fallback: bool,
    opts: &OutlineExecutionOpts,
) -> RenderedSection {
    let header = format!("## Outline: {display_path} ({} lines)", parsed.line_count);
    if flat.is_empty() {
        let empty_note =
            render_empty_match_note(parsed, effective_exported_only, allow_auto_fallback, opts);
        return RenderedSection::Static {
            full_text: format!("{header}\n{empty_note}"),
        };
    }

    let is_filtered =
        opts.raw_filter.is_some() || opts.kind_filter.is_some() || effective_exported_only;
    let has_match_filter = opts.filter_matcher.is_some() || opts.kind_filter.is_some();

    match signatures {
        false => {
            let body = flat
                .iter()
                .map(format_symbol_line)
                .collect::<Vec<_>>()
                .join("\n");
            let full_text = format!("{header}\n{body}");
            RenderedSection::Outline {
                header,
                symbols: flat,
                formatted_items: None,
                lazy_sigs: None,
                full_text,
                is_filtered,
            }
        }
        true => {
            let lang = detect_file_lang(&parsed.abs_path);
            let formatted_items: Vec<String> = {
                let lines = split_normalized_lines(&parsed.normalized);
                flat.iter()
                    .map(|sym| {
                        if has_match_filter && !sym.is_match {
                            format_symbol_line(sym)
                        } else {
                            format_signature_item(&lines, sym, lang, true)
                        }
                    })
                    .collect()
            };
            let full_text = format!("{header}\n{}", formatted_items.join("\n"));
            let lazy_sigs = Some(LazySignatureSource::new(
                Arc::clone(&parsed.normalized),
                lang,
                has_match_filter,
            ));
            RenderedSection::Outline {
                header,
                symbols: flat,
                formatted_items: Some(formatted_items),
                lazy_sigs,
                full_text,
                is_filtered,
            }
        }
    }
}

fn push_prefix_line(
    prefix: &mut String,
    rem_chars: &mut usize,
    rem_bytes: &mut usize,
    mcp_response: bool,
    line: &str,
) -> bool {
    let lc = line.chars().count();
    let lb = if mcp_response {
        json_string_encoded_len(line) - 2
    } else {
        line.len()
    };
    if *rem_chars > lc + 64 && *rem_bytes > lb + 64 {
        prefix.push_str(line);
        *rem_chars -= lc;
        *rem_bytes -= lb;
        true
    } else {
        false
    }
}

fn execute_quick_outline_sync(opts: OutlineExecutionOpts) -> ToolOutput {
    let analyzer = TreeSitterAstAnalyzer;
    let expanded = match opts.dir_file_cap_override {
        Some(cap) => expand_outline_paths_with_cap(
            &opts.paths,
            &opts.base_cwd,
            &analyzer,
            cap,
            opts.workspace_engine,
        ),
        None => expand_outline_paths(
            &opts.paths,
            &opts.base_cwd,
            &analyzer,
            opts.workspace_engine,
        ),
    };

    let effective_mode = opts.mode.unwrap_or(if expanded.has_dir {
        OutlineRenderMode::Names
    } else {
        OutlineRenderMode::Standard
    });

    let (mut effective_exported_only, allow_auto_fallback) = match opts.exported_only {
        Some(explicit) => (explicit, false),
        None if expanded.has_dir && effective_mode == OutlineRenderMode::Names => (true, true),
        None => (false, false),
    };

    let loaded: Vec<LoadedTarget> = expanded
        .targets
        .into_par_iter()
        .map(|target| load_single_target(target, &opts))
        .collect();

    let all_failed = !loaded.is_empty()
        && loaded
            .iter()
            .all(|t| matches!(t, LoadedTarget::Static { failed: true, .. }));

    // Filter symbols in memory; for directory auto-exported mode, gracefully fall back to all
    // symbols ONLY when relaxing `exported_only` actually surfaces at least one matching symbol.
    let run_filter = |exported_only: bool| -> Vec<Option<Vec<FlatSymbol>>> {
        loaded
            .iter()
            .map(|item| match item {
                LoadedTarget::Parsed(p) => Some(filter_and_flatten_symbols(
                    &p.symbols,
                    exported_only,
                    opts.filter_matcher.as_ref(),
                    opts.kind_filter.as_ref(),
                )),
                LoadedTarget::Static { .. } => None,
            })
            .collect()
    };
    let mut filtered = run_filter(effective_exported_only);

    let mut used_auto_fallback = false;
    if allow_auto_fallback {
        let has_query_filter = opts.filter_matcher.is_some() || opts.kind_filter.is_some();
        let has_effective_match = |flat: &[FlatSymbol]| -> bool {
            flat.iter().any(|s| {
                s.is_match
                    && (has_query_filter || !is_scope_container_kind(&s.kind) || !s.has_children)
            })
        };
        let any_matched = filtered
            .iter()
            .any(|opt| opt.as_ref().is_some_and(|v| has_effective_match(v)));
        let any_detected = loaded
            .iter()
            .any(|item| matches!(item, LoadedTarget::Parsed(p) if p.total_detected > 0));
        if !any_matched && any_detected {
            let fallback_filtered = run_filter(false);
            let fallback_matched = fallback_filtered
                .iter()
                .any(|opt| opt.as_ref().is_some_and(|v| has_effective_match(v)));
            if fallback_matched {
                effective_exported_only = false;
                used_auto_fallback = true;
                filtered = fallback_filtered;
            }
        }
    }

    let mut prefix = String::new();
    let mut full_prefix = String::new();
    let mut prefix_dropped = false;
    let mut rem_chars = opts.max_chars;
    let mut rem_bytes = if opts.mcp_response {
        opts.max_bytes
            .saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 2)
    } else {
        opts.max_bytes
    };

    if !all_failed && let Some(note) = opts.precedence_note {
        full_prefix.push_str(note);
        if !push_prefix_line(
            &mut prefix,
            &mut rem_chars,
            &mut rem_bytes,
            opts.mcp_response,
            note,
        ) {
            prefix_dropped = true;
        }
    }
    if !expanded.incomplete_reasons.is_empty() {
        let banner = format!(
            "[incomplete dir scan: {}; narrow 'paths' to inspect the rest]\n",
            expanded.incomplete_reasons.join("; ")
        );
        full_prefix.push_str(&banner);
        if !push_prefix_line(
            &mut prefix,
            &mut rem_chars,
            &mut rem_bytes,
            opts.mcp_response,
            &banner,
        ) {
            prefix_dropped = true;
        }
    }
    if used_auto_fallback {
        let auto_note = "[note: no exported symbols matched in directory; showing all symbols]\n";
        full_prefix.push_str(auto_note);
        if !push_prefix_line(
            &mut prefix,
            &mut rem_chars,
            &mut rem_bytes,
            opts.mcp_response,
            auto_note,
        ) {
            prefix_dropped = true;
        }
    }

    let mut parsed_indices: Vec<usize> = Vec::new();
    let mut parsed_rels: Vec<&str> = Vec::new();
    let excludes_methods = opts
        .kind_filter
        .as_ref()
        .is_some_and(|kinds| kinds.matches("fn") && !kinds.matches("method"));
    let mut omitted_methods = 0;
    for (idx, item) in loaded.iter().enumerate() {
        if let LoadedTarget::Parsed(p) = item {
            parsed_indices.push(idx);
            parsed_rels.push(p.rel_display.as_str());
            if excludes_methods {
                omitted_methods += count_methods(
                    &p.symbols,
                    effective_exported_only,
                    opts.filter_matcher.as_ref(),
                );
            }
        }
    }
    if omitted_methods > 0 {
        let noun = if omitted_methods == 1 {
            "method"
        } else {
            "methods"
        };
        let hint = format!("[note: {omitted_methods} {noun} omitted; add 'method' to 'kinds']\n");
        full_prefix.push_str(&hint);
        if !push_prefix_line(
            &mut prefix,
            &mut rem_chars,
            &mut rem_bytes,
            opts.mcp_response,
            &hint,
        ) {
            prefix_dropped = true;
        }
    }
    let short_display: Option<Vec<Option<String>>> = if parsed_rels.len() >= 2 {
        extract_common_base_dir(&parsed_rels).and_then(|(base_prefix, stripped)| {
            let base_line = format!("[Base: \"{base_prefix}\"]\n");
            if !push_prefix_line(
                &mut prefix,
                &mut rem_chars,
                &mut rem_bytes,
                opts.mcp_response,
                &base_line,
            ) {
                return None;
            }
            full_prefix.push_str(&base_line);
            let mut mapped: Vec<Option<String>> = vec![None; loaded.len()];
            for (orig_idx, short_rel) in parsed_indices.into_iter().zip(stripped) {
                mapped[orig_idx] = Some(short_rel.to_string());
            }
            Some(mapped)
        })
    } else {
        None
    };

    let dir_kinds_hint_exported_only = if allow_auto_fallback {
        false
    } else {
        effective_exported_only
    };

    let implicit_dir_exported_only = allow_auto_fallback && effective_exported_only;
    let spill_chars = opts.spill_max_chars.max(1);
    let spill_bytes = spill_chars.saturating_mul(4).max(opts.max_bytes);
    let (body, degraded, full_body) = if effective_mode == OutlineRenderMode::Names {
        let include_nested_matches = opts.filter_matcher.is_some() || opts.kind_filter.is_some();
        let mut sections: Vec<String> = Vec::with_capacity(loaded.len());
        let mut matched_dir_files = 0usize;
        let mut omitted_dir_files = 0usize;
        let mut omitted_private_in_shown = 0usize;
        let mut omitted_private_in_omitted = 0usize;
        let mut omitted_dir_kinds: BTreeSet<String> = BTreeSet::new();

        for (idx, (item, flat_opt)) in loaded.into_iter().zip(filtered).enumerate() {
            match item {
                LoadedTarget::Static { text, .. } => sections.push(text),
                LoadedTarget::Parsed(p) => {
                    let display = resolve_short_display(
                        short_display.as_deref(),
                        idx,
                        p.rel_display.as_str(),
                    );
                    let flat = flat_opt.unwrap_or_default();
                    let shown_groups = collect_names_by_kind(&flat, include_nested_matches);
                    let omitted_here = if implicit_dir_exported_only && p.from_dir {
                        let count_impl_as_private = opts
                            .kind_filter
                            .as_ref()
                            .is_some_and(|kf| kf.matches("impl"));
                        let all_flat = filter_and_flatten_symbols(
                            &p.symbols,
                            false,
                            opts.filter_matcher.as_ref(),
                            opts.kind_filter.as_ref(),
                        );
                        let all_groups = collect_names_by_kind(&all_flat, include_nested_matches);
                        count_additional_names(&shown_groups, &all_groups, count_impl_as_private)
                    } else {
                        0
                    };
                    if let Some(sec) = format_names_groups(display, p.line_count, &shown_groups) {
                        if p.from_dir {
                            matched_dir_files += 1;
                            omitted_private_in_shown += omitted_here;
                        }
                        sections.push(sec);
                    } else if p.from_dir {
                        omitted_dir_files += 1;
                        omitted_private_in_omitted += omitted_here;
                        if matched_dir_files == 0 && opts.kind_filter.is_some() {
                            collect_available_kinds_into(
                                &p.symbols,
                                dir_kinds_hint_exported_only,
                                opts.filter_matcher.as_ref(),
                                &mut omitted_dir_kinds,
                            );
                        }
                    } else {
                        let empty_note = render_empty_match_note(
                            &p,
                            effective_exported_only,
                            allow_auto_fallback,
                            &opts,
                        );
                        let header = format!("## {display} ({}L)", p.line_count);
                        sections.push(format!("{header}\n{empty_note}"));
                    }
                }
            }
        }

        let has_query_filters = opts.raw_filter.is_some() || opts.kind_filter.is_some();
        let omitted_private_symbols = omitted_private_in_shown + omitted_private_in_omitted;
        let trailing_note = format_dir_omitted_note(&DirOmittedNote {
            omitted_dir_files,
            omitted_private_symbols,
            omitted_private_in_shown,
            sections_empty: sections.is_empty(),
            effective_exported_only,
            implicit_dir_exported_only,
            has_query_filters,
            include_avail_kinds: matched_dir_files == 0 && opts.kind_filter.is_some(),
            omitted_dir_kinds: &omitted_dir_kinds,
        });

        let (body, degraded) = render_body_with_status(rem_bytes, opts.mcp_response, |budget| {
            assemble_names_sections_with_status(
                &sections,
                trailing_note.as_deref(),
                rem_chars,
                budget,
            )
        });
        let full_body =
            (!all_failed && opts.spill_enabled && (degraded || prefix_dropped)).then(|| {
                assemble_names_sections(
                    &sections,
                    trailing_note.as_deref(),
                    spill_chars,
                    spill_bytes,
                )
            });
        (body, degraded, full_body)
    } else {
        let is_filtered =
            opts.raw_filter.is_some() || opts.kind_filter.is_some() || effective_exported_only;
        let has_query_filters = opts.raw_filter.is_some() || opts.kind_filter.is_some();
        let mut sections: Vec<RenderedSection> = Vec::with_capacity(loaded.len());
        let mut matched_dir_files = 0usize;
        let mut omitted_dir_files = 0usize;
        let mut omitted_private_in_shown = 0usize;
        let mut omitted_private_in_omitted = 0usize;
        let mut omitted_dir_kinds: BTreeSet<String> = BTreeSet::new();
        for (idx, (item, flat_opt)) in loaded.into_iter().zip(filtered).enumerate() {
            match item {
                LoadedTarget::Static { text, .. } => {
                    sections.push(RenderedSection::Static { full_text: text });
                }
                LoadedTarget::Parsed(p) => {
                    let display = resolve_short_display(
                        short_display.as_deref(),
                        idx,
                        p.rel_display.as_str(),
                    );
                    let flat = flat_opt.unwrap_or_default();
                    let omitted_here = if implicit_dir_exported_only && p.from_dir {
                        let all_flat = filter_and_flatten_symbols(
                            &p.symbols,
                            false,
                            opts.filter_matcher.as_ref(),
                            opts.kind_filter.as_ref(),
                        );
                        let shown_matches = flat.iter().filter(|s| s.is_match).count();
                        let all_matches = all_flat.iter().filter(|s| s.is_match).count();
                        all_matches.saturating_sub(shown_matches)
                    } else {
                        0
                    };
                    if p.from_dir && is_filtered && flat.is_empty() {
                        omitted_dir_files += 1;
                        omitted_private_in_omitted += omitted_here;
                        if matched_dir_files == 0 && opts.kind_filter.is_some() {
                            collect_available_kinds_into(
                                &p.symbols,
                                dir_kinds_hint_exported_only,
                                opts.filter_matcher.as_ref(),
                                &mut omitted_dir_kinds,
                            );
                        }
                        continue;
                    }
                    if p.from_dir && !flat.is_empty() {
                        matched_dir_files += 1;
                        omitted_private_in_shown += omitted_here;
                    }
                    sections.push(render_detailed_section(
                        &p,
                        display,
                        flat,
                        effective_mode == OutlineRenderMode::Signatures,
                        effective_exported_only,
                        allow_auto_fallback,
                        &opts,
                    ));
                }
            }
        }
        let omitted_private_symbols = omitted_private_in_shown + omitted_private_in_omitted;
        if let Some(note) = format_dir_omitted_note(&DirOmittedNote {
            omitted_dir_files,
            omitted_private_symbols,
            omitted_private_in_shown,
            sections_empty: sections.is_empty(),
            effective_exported_only,
            implicit_dir_exported_only,
            has_query_filters,
            include_avail_kinds: matched_dir_files == 0 && opts.kind_filter.is_some(),
            omitted_dir_kinds: &omitted_dir_kinds,
        }) {
            sections.push(RenderedSection::Static { full_text: note });
        }

        let (body, degraded) = render_body_with_status(rem_bytes, opts.mcp_response, |budget| {
            assemble_budgeted_sections_with_status(&sections, rem_chars, budget)
        });
        let full_body = (!all_failed && opts.spill_enabled && (degraded || prefix_dropped))
            .then(|| assemble_budgeted_sections(&sections, spill_chars, spill_bytes));
        (body, degraded, full_body)
    };

    let mut text = format!("{prefix}{body}");
    if !all_failed
        && opts.spill_enabled
        && (degraded || prefix_dropped)
        && let Some(full_body) = full_body
    {
        let full_text = format!("{full_prefix}{full_body}");
        text = maybe_spill_outline(
            text,
            &full_text,
            &opts.base_cwd,
            opts.max_chars,
            opts.max_bytes,
        );
    }

    ToolOutput {
        text,
        is_error: all_failed,
        structured_content: None,
    }
}

fn resolve_short_display<'a>(
    short_display: Option<&'a [Option<String>]>,
    idx: usize,
    fallback: &'a str,
) -> &'a str {
    short_display
        .and_then(|v| v.get(idx))
        .and_then(Option::as_deref)
        .unwrap_or(fallback)
}

async fn run_quick_outline_request_inner(
    request: QuickOutlineRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    dir_file_cap_override: Option<usize>,
    mcp_response: bool,
) -> ToolOutput {
    if request.paths.is_empty() {
        return missing_paths_error();
    }
    if request.paths.len() > MAX_OUTLINES {
        return ToolOutput::err(format!(
            "Error: limit exceeded (max {MAX_OUTLINES} paths per call)."
        ));
    }

    let validated_cwd = match validate_existing_dir(base_cwd, "cwd") {
        Ok(dir) => dir,
        Err(err) => return ToolOutput::err(err),
    };

    let max_bytes = config.inline_max_bytes.max(1);
    let (min_chars, default_chars) = agyrs_core::limits::compute_default_max_chars(
        max_bytes,
        agyrs_core::limits::DEFAULT_OUTLINE_MIN_MAX_CHARS,
    );
    let max_chars = request
        .max_chars
        .map(|v| v.clamp(min_chars, max_bytes))
        .unwrap_or(default_chars);

    let (raw_filter, filter_matcher) = match SymbolFilter::compile_request(
        request.filter.as_deref(),
        request.symbols.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(err) => return ToolOutput::err(format!("Error: {err}")),
    };

    let raw_kinds = request
        .kinds
        .as_deref()
        .map(|ks| ks.join(","))
        .filter(|s| !s.trim().is_empty());
    let kind_filter = match KindFilter::compile(request.kinds.as_deref()) {
        Ok(kf) => kf,
        Err(err) => return ToolOutput::err(format!("Error: {err}")),
    };
    let opts = OutlineExecutionOpts {
        base_cwd: validated_cwd,
        paths: request.paths,
        encoding: request.encoding,
        exported_only: request.exported_only,
        mode: request.mode,
        precedence_note: request.precedence_note,
        raw_filter,
        filter_matcher,
        raw_kinds,
        kind_filter,
        max_chars,
        max_bytes,
        mcp_response,
        spill_enabled: config.spill_enabled,
        spill_max_chars: config.spill_max_chars,
        workspace_engine: config.workspace_engine,
        dir_file_cap_override,
    };

    spawn_rayon(move || execute_quick_outline_sync(opts))
        .await
        .unwrap_or_else(|| ToolOutput::err("Internal error: quick_outline worker panicked"))
}

pub async fn run_quick_outline_request(
    request: QuickOutlineRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
) -> ToolOutput {
    run_quick_outline_request_inner(request, base_cwd, config, None, false).await
}

#[cfg(test)]
pub(crate) async fn run_quick_outline_with_dir_cap(
    request: QuickOutlineRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    dir_file_cap: usize,
) -> ToolOutput {
    run_quick_outline_request_inner(request, base_cwd, config, Some(dir_file_cap), false).await
}

pub async fn run_quick_outline(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
) -> ToolOutput {
    run_quick_outline_with_budget(args, base_cwd, config, false).await
}

pub async fn run_quick_outline_with_budget(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    mcp_response: bool,
) -> ToolOutput {
    let request = match parse_quick_outline_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_quick_outline_request_inner(request, base_cwd, config, None, mcp_response).await
}
