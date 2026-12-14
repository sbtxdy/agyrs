//! Mixed exact-line, hit-context, and qualified-symbol reads.
mod decode;
mod fallback;
mod history;
#[cfg(test)]
mod proptest_tests;
mod render;
mod request;
mod window;

use crate::TreeSitterAstAnalyzer;
use crate::dir_scan::dedup_key_from_canonical;
use crate::tool::MAX_OUTLINE_FILE_BYTES;
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, rel_posix_under, resolve_checked_path,
    strip_windows_verbatim, to_posix_path, validate_existing_dir,
};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, OutlineSymbol, ToolOutput, ToolRuntimeConfig};
use fallback::SkeletonSource;
use rayon::prelude::*;
use render::{FileResult, SliceError};
use request::Selector;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
pub(crate) use window::resolve_edit_symbol;
use window::{Scan, Window, merge_members, merge_selectors_with_window_cap};

const MAX_COLLECT_SPILL_BYTES: usize = 4 * 1024 * 1024;

pub use request::{MAX_SLICE_CONTEXT_LINES, MAX_SLICE_RADIUS};
pub(crate) use request::{ReadSlicesRequest, parse_read_slices_from_json};

struct Group {
    path: PathBuf,
    display: String,
    items: Vec<(usize, Selector)>,
    offsets: BTreeMap<usize, usize>,
    expected_rev: Option<String>,
}

fn cached_text(engine: &WorkspaceEngine, path: &Path, fp: FileFingerprint) -> Option<Arc<str>> {
    let repo = engine.sync_tracked_path(path)?;
    let (stamp, text) = {
        let state = repo.read_state();
        let file = state.files.get(state.lookup_abs_idx(path)?)?;
        if file.fingerprint != fp {
            return None;
        }
        (file.stamp, file.text.clone()?)
    };
    if stamp == FileChangeStamp::default() {
        return None;
    }
    if FileChangeStamp::for_path(path, fp) == Some(stamp) {
        return Some(text);
    }
    engine.notify_paths_mutated(&[path.to_owned()]);
    None
}

fn normalized_arc(text: Arc<str>) -> Arc<str> {
    match normalize_crlf_cow(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => Arc::from(s),
    }
}

struct GroupOutcome {
    file: Option<FileResult>,
    skeleton: Option<SkeletonSource>,
    errors: Vec<SliceError>,
}

fn group_errors(display: &str, items: &[(usize, Selector)], message: &str) -> Vec<SliceError> {
    items
        .iter()
        .map(|(order, _)| SliceError {
            order: *order,
            display: display.to_owned(),
            message: message.to_owned(),
        })
        .collect()
}

fn push_window_errors(
    errors: &mut Vec<SliceError>,
    display: &str,
    windows: &[Window],
    message: &str,
) {
    for order in windows.iter().flat_map(Window::orders) {
        errors.push(SliceError {
            order,
            display: display.to_owned(),
            message: message.to_owned(),
        });
    }
}

fn read_group(
    group: &Group,
    requested: Option<&(RequestedEncoding, String)>,
    cfg: ToolRuntimeConfig,
    window_byte_cap: usize,
    keep_skeleton_source: bool,
) -> GroupOutcome {
    let encoding = requested.map_or(RequestedEncoding::Auto, |(encoding, _)| *encoding);
    let path = &group.path;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => {
            return GroupOutcome {
                file: None,
                skeleton: None,
                errors: group_errors(
                    &group.display,
                    &group.items,
                    &crate::format_path_io_error(&e, &group.display),
                ),
            };
        }
    };
    if !meta.is_file() {
        return GroupOutcome {
            file: None,
            skeleton: None,
            errors: group_errors(&group.display, &group.items, "expected a regular file"),
        };
    }
    let fp = FileFingerprint::from_metadata(&meta);
    let auto_engine = cfg
        .workspace_engine
        .filter(|_| encoding == RequestedEncoding::Auto);
    let mut text = auto_engine
        .and_then(|e| cached_text(e, path, fp))
        .map(normalized_arc);
    let wants_symbols = group
        .items
        .iter()
        .any(|(_, s)| matches!(s, Selector::Symbol { .. }));
    let mut symbols: Option<Arc<[OutlineSymbol]>> = None;

    // Index and outline readers can replace malformed byte sequences. In that case
    // re-decode strictly so a cached slice never advertises a lossy revision.
    if text.as_deref().is_some_and(|s| s.contains('\u{fffd}')) {
        text = None;
    }

    let mut symbol_load_error: Option<String> = None;
    if wants_symbols || fp.len <= history::FILE_CAP as u64 {
        if text.is_none() {
            // The shared AST analyzer takes contiguous UTF-8. Line reads have no such limit.
            if fp.len > MAX_OUTLINE_FILE_BYTES {
                symbol_load_error = Some(
                    "symbol exceeds the 10 MiB outline limit; request a line range instead".into(),
                );
            } else {
                let file = match File::open(path) {
                    Ok(file) => file,
                    Err(e) => {
                        return GroupOutcome {
                            file: None,
                            skeleton: None,
                            errors: group_errors(
                                &group.display,
                                &group.items,
                                &crate::format_path_io_error(&e, &group.display),
                            ),
                        };
                    }
                };
                match decode::read_normalized(file, encoding, String::new, |buf, chunk| {
                    if (buf.len() + chunk.len()) as u64 > MAX_OUTLINE_FILE_BYTES {
                        return Err("decoded symbol source exceeds the 10 MiB outline limit; request a line range instead".into());
                    }
                    buf.push_str(chunk);
                    Ok(())
                }) {
                    Ok(source) => {
                        text = Some(Arc::from(source));
                    }
                    Err(e) if e.contains("outline limit") => {
                        symbol_load_error = Some(e);
                    }
                    Err(e) => {
                        return GroupOutcome {
                            file: None,
                            skeleton: None,
                            errors: group_errors(&group.display, &group.items, &e),
                        };
                    }
                }
            }
        }
        if wants_symbols
            && symbol_load_error.is_none()
            && let Some(source) = &text
        {
            if source.contains('\0') {
                return GroupOutcome {
                    file: None,
                    skeleton: None,
                    errors: group_errors(&group.display, &group.items, "binary file contains NUL"),
                };
            }
            // An AST hit alone cannot certify the bytes used for an edit revision.
            if let Some(entry) =
                auto_engine.and_then(|e| e.ast_cache().get_outline_canonical(path, fp))
                && entry.source_text == *source
            {
                symbols = Some(entry.symbols);
            } else {
                let found: Arc<[OutlineSymbol]> =
                    Arc::from(TreeSitterAstAnalyzer.extract_symbols_from_str(path, source));
                if let Some(engine) = auto_engine
                    && FileFingerprint::from_path(path) == Some(fp)
                {
                    engine.ast_cache().put_outline_canonical(
                        path,
                        fp,
                        Arc::clone(source),
                        Arc::clone(&found),
                    );
                }
                symbols = Some(found);
            }
        }
    }

    let mut errors = Vec::new();
    let mut active_items = Vec::with_capacity(group.items.len());
    for (order, selector) in &group.items {
        if matches!(selector, Selector::Symbol { .. })
            && let Some(err) = &symbol_load_error
        {
            errors.push(SliceError {
                order: *order,
                display: group.display.clone(),
                message: err.clone(),
            });
        } else {
            active_items.push((*order, selector.clone()));
        }
    }
    if active_items.is_empty() {
        return GroupOutcome {
            file: None,
            skeleton: None,
            errors,
        };
    }

    let merged = merge_selectors_with_window_cap(
        &active_items,
        &group.offsets,
        symbols.as_deref().unwrap_or_default(),
        text.as_deref().filter(|_| {
            symbol_load_error.is_none()
                && wants_symbols
                && agyrs_core::lang::detect_file_lang(path)
                    == Some(agyrs_core::lang::FileLang::Rust)
        }),
        window_byte_cap,
        cfg.inline_max_bytes,
    );
    for (order, message) in merged.errors {
        errors.push(SliceError {
            order,
            display: group.display.clone(),
            message,
        });
    }
    let windows = merged.windows;
    if windows.is_empty() {
        return GroupOutcome {
            file: None,
            skeleton: None,
            errors,
        };
    }

    let run_scan = |windows: Vec<Window>| -> Result<Scan, String> {
        if let Some(source) = text.as_deref() {
            if source.contains('\0') {
                return Err("binary file contains NUL".into());
            }
            let mut scan = Scan::new(windows);
            scan.push(source);
            Ok(scan)
        } else {
            let file =
                File::open(path).map_err(|e| crate::format_path_io_error(&e, &group.display))?;
            decode::read_normalized(
                file,
                encoding,
                || Scan::new(windows.clone()),
                |scan, chunk| {
                    scan.push(chunk);
                    Ok(())
                },
            )
        }
    };

    let scan = match run_scan(windows.clone()) {
        Ok(scan) => scan,
        Err(e) => {
            push_window_errors(&mut errors, &group.display, &windows, &e);
            return GroupOutcome {
                file: None,
                skeleton: None,
                errors,
            };
        }
    };
    let mut finished = scan.finish();
    for (order, message) in std::mem::take(&mut finished.errors) {
        errors.push(SliceError {
            order,
            display: group.display.clone(),
            message,
        });
    }
    if let Some(members) = finished.rescan_members.take() {
        let clean_windows = merge_members(members, window_byte_cap);
        match run_scan(clean_windows.clone()) {
            Ok(rescan) => {
                let rerun = rescan.finish();
                finished.rev = rerun.rev;
                finished.lines = rerun.lines;
                finished.windows = rerun.windows;
            }
            Err(e) => {
                push_window_errors(&mut errors, &group.display, &clean_windows, &e);
                return GroupOutcome {
                    file: None,
                    skeleton: None,
                    errors,
                };
            }
        }
    }
    let source = text
        .as_ref()
        .filter(|source| source.len() <= history::FILE_CAP)
        .cloned();
    let skeleton = if keep_skeleton_source && wants_symbols {
        text.zip(symbols).map(|(source, symbols)| SkeletonSource {
            source,
            symbols,
            lang: agyrs_core::lang::detect_file_lang(path),
        })
    } else {
        None
    };
    let file = (!finished.windows.is_empty()).then_some(FileResult {
        source,
        display: group.display.clone(),
        encoded_source: requested.map(|(_, label)| {
            (
                to_posix_path(&strip_windows_verbatim(path.clone()).to_string_lossy()),
                label.clone(),
            )
        }),
        rev: finished.rev,
        lines: finished.lines,
        windows: finished.windows,
    });
    GroupOutcome {
        file,
        skeleton,
        errors,
    }
}

fn execute(
    request: ReadSlicesRequest,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    max_chars: usize,
    read_soft_bytes: Option<usize>,
    session: &str,
    observed: &mut Vec<(PathBuf, String)>,
) -> Result<ToolOutput, String> {
    validate_existing_dir(cwd, "cwd")?;
    let cwd = canonicalize_best_effort(cwd);
    if let Some(since) = &request.since_rev {
        let (output, path, rev) = history::compare(
            &request,
            &cwd,
            session,
            since,
            cfg.inline_max_bytes,
            max_chars,
        )?;
        observed.push((path, rev));
        return Ok(output);
    }
    let mut groups = BTreeMap::new();
    let mut errors = Vec::new();
    let input_indices: Vec<_> = request.slices.iter().map(|s| s.input_index).collect();
    let guarded = request
        .slices
        .iter()
        .any(|slice| slice.expected_rev.is_some());
    for (index, slice) in request.slices.into_iter().enumerate() {
        let resolved = match resolve_checked_path(&slice.path, &cwd) {
            Ok(path) => path,
            Err(message) => {
                let cleaned = message.strip_prefix("Error: ").unwrap_or(&message);
                errors.push(SliceError {
                    order: index,
                    display: to_posix_path(&slice.path),
                    message: cleaned.to_owned(),
                });
                continue;
            }
        };
        if has_windows_ntfs_ads(&resolved.to_string_lossy()) {
            let display = to_posix_path(&slice.path);
            errors.push(SliceError {
                order: index,
                display: display.clone(),
                message: format!(
                    "Refusing to read Windows NTFS alternate data stream path: {display}"
                ),
            });
            continue;
        }
        let path = canonicalize_best_effort(&resolved);
        let group = groups
            .entry(dedup_key_from_canonical(&path))
            .or_insert_with(|| Group {
                display: rel_posix_under(&cwd, &path).unwrap_or_else(|| {
                    to_posix_path(&strip_windows_verbatim(path.clone()).to_string_lossy())
                }),
                path,
                items: Vec::new(),
                offsets: BTreeMap::new(),
                expected_rev: None,
            });
        if let Some(rev) = slice.expected_rev {
            if group
                .expected_rev
                .as_ref()
                .is_some_and(|prior| *prior != rev)
            {
                return Err(format!(
                    "{}: conflicting expected_rev values",
                    group.display
                ));
            }
            group.expected_rev = Some(rev);
        }
        if slice.start_char > 0 {
            group.offsets.insert(index, slice.start_char);
        }
        group.items.push((index, slice.selector));
    }
    let window_byte_cap = if cfg.spill_enabled {
        cfg.spill_max_chars
            .saturating_mul(4)
            .clamp(cfg.inline_max_bytes, MAX_COLLECT_SPILL_BYTES)
    } else {
        cfg.inline_max_bytes
    };
    let group_list: Vec<Group> = groups.into_values().collect();
    let outcomes: Vec<GroupOutcome> = if group_list.len() > 1 {
        group_list
            .par_iter()
            .map(|group| {
                read_group(
                    group,
                    request.encoding.as_ref(),
                    cfg,
                    window_byte_cap,
                    request.skeleton_fallback,
                )
            })
            .collect()
    } else {
        group_list
            .iter()
            .map(|group| {
                read_group(
                    group,
                    request.encoding.as_ref(),
                    cfg,
                    window_byte_cap,
                    request.skeleton_fallback,
                )
            })
            .collect()
    };
    let mut files = Vec::with_capacity(outcomes.len());
    let mut skeletons = Vec::with_capacity(outcomes.len());
    for (group, outcome) in group_list.iter().zip(outcomes) {
        if let Some(mut file) = outcome.file {
            if let Some(expected) = &group.expected_rev
                && expected != &file.rev
            {
                return Err(format!(
                    "{}: stale cursor: expected_rev {expected}, current rev {}. Read again.",
                    file.display, file.rev
                ));
            }
            if file.windows.iter().any(|window| window.skip_chars != 0) {
                return Err(format!("{}: start_char outside line", file.display));
            }
            if request.dedup && !guarded && file.source.is_some() {
                let delivered = history::delivered(&cwd, session, &group.path, &file.rev);
                for window in &mut file.windows {
                    window.unchanged = delivered
                        .iter()
                        .any(|&(start, end)| start <= window.start && window.end <= end);
                }
            }
            observed.push((group.path.clone(), file.rev.clone()));
            files.push(file);
            skeletons.push(outcome.skeleton);
        }
        errors.extend(outcome.errors);
    }
    if files.is_empty() || (guarded && !errors.is_empty()) {
        errors.sort_by_key(|e| e.order);
        let combined = errors
            .into_iter()
            .map(|e| format!("{}: {}", e.display, e.message))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(combined);
    }
    let render_inline = |chars, bytes| {
        render::render_with_options(
            &files,
            &skeletons,
            &errors,
            &input_indices,
            chars,
            bytes,
            request.skeleton_fallback,
        )
    };
    let encoding = request.encoding.as_ref().map(|(_, label)| label.as_str());
    // A larger response only buys a round trip when it finishes all requested windows.
    // Both renders use the already captured bytes and revisions.
    let mut ceiling = cfg.inline_max_bytes;
    let mut budget = read_soft_bytes.unwrap_or(ceiling).min(ceiling);
    let (mut page, mut truncated) = render_inline(max_chars, budget);
    let mut metadata = page.metadata(encoding, request.session_id.as_deref(), truncated);
    if budget < ceiling {
        let available = budget.saturating_sub(agyrs_core::continuation::overhead(&metadata));
        if truncated || agyrs_core::spill::exceeds_wire_budget(&page.text, available) {
            let (full, partial) = render_inline(max_chars, ceiling);
            let full_meta = full.metadata(encoding, request.session_id.as_deref(), partial);
            let room = ceiling.saturating_sub(agyrs_core::continuation::overhead(&full_meta));
            if !partial
                && full_meta["complete"] == true
                && !agyrs_core::spill::exceeds_wire_budget(&full.text, room)
            {
                page = full;
                metadata = full_meta;
                truncated = false;
                budget = ceiling;
            }
        }
        ceiling = budget;
    }
    if cfg.spill_enabled {
        let reduced = budget.saturating_sub(agyrs_core::continuation::overhead(&metadata));
        if agyrs_core::spill::exceeds_wire_budget(&page.text, reduced) {
            budget = reduced;
            (page, truncated) = render_inline(max_chars, budget);
        }
    }
    let mut spill = None;
    if cfg.spill_enabled
        && !guarded
        && (truncated
            || files
                .iter()
                .any(|file| file.windows.iter().any(Window::was_stopped)))
    {
        let spill_chars = cfg.spill_max_chars.max(1);
        let spill_bytes = spill_chars
            .saturating_mul(4)
            .clamp(cfg.inline_max_bytes, MAX_COLLECT_SPILL_BYTES);
        let (full, _) = render::render_with_options(
            &files,
            &skeletons,
            &errors,
            &input_indices,
            spill_chars,
            spill_bytes,
            false,
        );
        if full.text != page.text {
            spill = agyrs_core::spill::spill_large_output("read_slices", &cwd, &full.text);
        }
    }
    for _ in 0..3 {
        if let Some(spilled) = &spill {
            let (mut packed, _) = render_inline(0, 0);
            packed.text = agyrs_core::spill::pack_spilled_output(
                max_chars,
                budget,
                spilled,
                |chars, bytes| {
                    let (rendered, _) = render_inline(
                        chars,
                        bytes + agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES,
                    );
                    packed.pending = rendered.pending;
                    rendered.text
                },
            );
            page = packed;
        }
        metadata = page.metadata(encoding, request.session_id.as_deref(), truncated);
        let available = ceiling.saturating_sub(agyrs_core::continuation::overhead(&metadata));
        if !agyrs_core::spill::exceeds_wire_budget(&page.text, available) {
            break;
        }
        if available < 400 {
            metadata = agyrs_core::continuation::end(false);
            break;
        }
        budget = available.saturating_sub(32);
        (page, truncated) = render_inline(max_chars, budget);
    }
    for (file, (path, rev)) in files.iter().zip(observed.iter()) {
        if let Some(source) = &file.source {
            let ranges = file
                .windows
                .iter()
                .filter(|window| {
                    !truncated
                        && spill.is_none()
                        && window.start_char == 0
                        && !window.was_stopped()
                        && !window.clipped_first
                        && !window.unchanged
                })
                .map(|window| (window.start, window.end))
                .collect();
            history::remember(&cwd, session, path, rev, Arc::clone(source), ranges);
        }
    }
    Ok(ToolOutput {
        text: page.text,
        is_error: false,
        structured_content: Some(metadata),
    })
}

pub async fn run_read_slices_scoped(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    session: String,
) -> (ToolOutput, Vec<(PathBuf, String)>) {
    run_read_slices_with_budget(args, cwd, cfg, session, None).await
}

pub async fn run_read_slices_with_budget(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    session: String,
    read_soft_bytes: Option<usize>,
) -> (ToolOutput, Vec<(PathBuf, String)>) {
    let request = match parse_read_slices_from_json(&args) {
        Ok(request) => request,
        Err(error) => return (error, Vec::new()),
    };
    let session = request.session_id.clone().unwrap_or(session);
    let cwd = cwd.to_owned();
    let (min_chars, default_chars) = agyrs_core::limits::compute_default_max_chars(
        cfg.inline_max_bytes,
        agyrs_core::limits::MIN_SLICE_MAX_CHARS,
    );
    let max_chars = request.max_chars.unwrap_or(default_chars);
    if cfg.spill_enabled && max_chars < min_chars {
        return (
            ToolOutput::err(format!("Error: max_chars must be at least {min_chars}.")),
            Vec::new(),
        );
    }
    let result = spawn_rayon(move || {
        let mut observed = Vec::new();
        execute(
            request,
            &cwd,
            cfg,
            max_chars,
            read_soft_bytes,
            &session,
            &mut observed,
        )
        .map(|output| (output, observed))
    })
    .await;
    let error = match result {
        Some(Ok(output)) => return output,
        Some(Err(error)) => ToolOutput::err(agyrs_core::budget::enforce_char_and_byte_budget(
            &format!("Error: {error}"),
            max_chars,
            cfg.inline_max_bytes,
        )),
        None => ToolOutput::err("Internal error: read_slices worker panicked"),
    };
    (error, Vec::new())
}

pub async fn run_read_slices(args: Value, cwd: &Path, cfg: ToolRuntimeConfig) -> ToolOutput {
    run_read_slices_scoped(args, cwd, cfg, "default".to_owned())
        .await
        .0
}

#[cfg(all(test, windows))]
mod long_path_tests {
    use super::{ToolRuntimeConfig, execute, parse_read_slices_from_json};
    use agyrs_core::paths::to_windows_io_path;
    use std::path::PathBuf;

    struct VerbatimCleanup(PathBuf);
    impl Drop for VerbatimCleanup {
        fn drop(&mut self) {
            if let Some(s) = self.0.to_str() {
                let b = s.as_bytes();
                let verbatim = if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                    PathBuf::from(format!(r"\\?\{s}"))
                } else {
                    self.0.clone()
                };
                let _ = std::fs::remove_dir_all(verbatim);
            }
        }
    }

    #[test]
    fn read_slices_succeeds_in_long_verbatim_workspace_without_leaking_prefix() {
        let base = std::env::temp_dir().join(format!("agyrs-slices-long-{}", std::process::id()));
        let _cleanup = VerbatimCleanup(base.clone());
        let mut long_ws = base;
        while long_ws.to_string_lossy().encode_utf16().count() < 245 {
            long_ws.push("workspace_segment_0123456789abcdef");
        }
        let src_dir = long_ws.join("src");
        std::fs::create_dir_all(to_windows_io_path(&src_dir).as_ref()).expect("create long src");
        let file = src_dir.join("lib.rs");
        std::fs::write(
            to_windows_io_path(&file).as_ref(),
            "pub fn long_ws_ok() -> i32 { 42 }\n",
        )
        .expect("write long lib.rs");

        let req = parse_read_slices_from_json(&serde_json::json!({
            "slices": [{ "path": "src/lib.rs" }],
            "encoding": "utf-8"
        }))
        .expect("parse read_slices request");
        let text = execute(
            req,
            &long_ws,
            ToolRuntimeConfig::default(),
            16_384,
            None,
            "default",
            &mut Vec::new(),
        )
        .expect("read_slices failed in long workspace")
        .text;
        assert!(text.contains("long_ws_ok"), "{text}");
        assert!(
            !text.contains("//?/") && !text.contains(r"\\?\"),
            "output must not leak verbatim prefix: {text}"
        );
    }
}
