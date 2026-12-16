//! Outline path support check, line normalization, and symbol extraction dispatch.

use agyrs_core::OutlineSymbol;
use agyrs_core::lang::{FileLang, detect_file_lang};
use std::path::Path;

use crate::{lightweight, ts};

pub(crate) fn is_supported_outline_path(path: &Path) -> bool {
    detect_file_lang(path)
        .is_some_and(|lang| lang.optional_grammar().is_none() || ts::extract::is_ts_lang(lang))
}

pub(crate) fn normalize_lines<'a>(lines: &'a [&'a str]) -> Vec<&'a str> {
    lines
        .iter()
        .enumerate()
        .map(|(idx, &line)| {
            let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
            if idx == 0 {
                trimmed_cr.strip_prefix('\u{FEFF}').unwrap_or(trimmed_cr)
            } else {
                trimmed_cr
            }
        })
        .collect()
}

pub(crate) fn count_source_lines(source: &str) -> usize {
    if source.is_empty() {
        return 0;
    }
    let newlines = source.as_bytes().iter().filter(|&&b| b == b'\n').count();
    if source.ends_with('\n') {
        newlines.max(1)
    } else {
        newlines + 1
    }
}

pub(crate) fn split_normalized_lines(source: &str) -> Vec<&str> {
    if source.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = source
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if source.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn dispatch_lightweight_symbols(
    lang: FileLang,
    lines: &[&str],
    source_line_count: Option<usize>,
) -> Vec<OutlineSymbol> {
    match lang {
        FileLang::Markdown => lightweight::markup::extract_markdown_symbols(lines),
        FileLang::Vue => lightweight::markup::extract_sfc_symbols(lines, false),
        FileLang::Svelte => lightweight::markup::extract_sfc_symbols(lines, true),
        FileLang::Astro => lightweight::markup::extract_astro_symbols(lines),
        FileLang::Sql => lightweight::data::extract_sql_symbols(lines),
        FileLang::Xml => lightweight::windows::xml_symbols(lines),
        FileLang::Batch => {
            // Raw split('\n') keeps a terminal field. A source-backed slice may already omit it.
            let lines = if source_line_count.is_none_or(|count| lines.len() > count) {
                lines.strip_suffix(&[""]).unwrap_or(lines)
            } else {
                lines
            };
            lightweight::windows::batch_symbols(lines)
        }
        FileLang::Diff => lightweight::data::extract_diff_symbols(lines),
        FileLang::Csv => lightweight::data::extract_delimited_symbols(lines, "csv", ','),
        FileLang::Tsv => lightweight::data::extract_delimited_symbols(lines, "tsv", '\t'),
        FileLang::Makefile => lightweight::data::extract_makefile_symbols(lines),
        FileLang::Dockerfile => lightweight::data::extract_dockerfile_symbols(lines),
        FileLang::GdScript => lightweight::code::extract_gdscript_symbols(lines),
        FileLang::Kotlin => lightweight::code::extract_kotlin_swift_symbols(lines, true),
        FileLang::Swift => lightweight::code::extract_kotlin_swift_symbols(lines, false),
        FileLang::Dart => lightweight::dart::extract_dart_symbols(lines),
        _ => Vec::new(),
    }
}

fn dispatch_ts_symbols(
    path: &Path,
    lang: FileLang,
    clean: &str,
    total_lines: usize,
) -> Option<Vec<OutlineSymbol>> {
    match lang {
        FileLang::PowerShell if ts::powershell::is_manifest(path) => {
            let tree = ts::extract::parse_tree_for_lang(lang, clean)?;
            let ctx = ts::extract::TsCtx::new(clean, total_lines);
            Some(ts::powershell::manifest_keys(tree.root_node(), &ctx, 0))
        }
        FileLang::TypeScript
        | FileLang::Tsx
        | FileLang::JavaScript
        | FileLang::Rust
        | FileLang::Python
        | FileLang::Go
        | FileLang::C
        | FileLang::Cpp
        | FileLang::Java
        | FileLang::CSharp
        | FileLang::Php
        | FileLang::PowerShell
        | FileLang::Ruby => Some(ts::extract::extract_code_symbols(lang, clean, total_lines)),
        FileLang::Html
        | FileLang::Css
        | FileLang::Json
        | FileLang::Toml
        | FileLang::Yaml
        | FileLang::Bash => Some(ts::markup_config::extract_markup_config_symbols(
            lang,
            clean,
            total_lines,
        )),
        _ => None,
    }
}

pub(crate) fn extract_outline_symbols_with_lines(
    path: &Path,
    source: &str,
    lines: &[&str],
) -> Vec<OutlineSymbol> {
    if source.is_empty() && lines.is_empty() {
        return Vec::new();
    }
    let Some(lang) = detect_file_lang(path) else {
        return Vec::new();
    };
    let clean = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let total_lines = count_source_lines(clean);
    if let Some(syms) = dispatch_ts_symbols(path, lang, clean, total_lines) {
        return syms;
    }
    let normalized = normalize_lines(lines);
    dispatch_lightweight_symbols(lang, &normalized, Some(total_lines))
}

pub(crate) fn extract_outline_symbols_from_str(path: &Path, source: &str) -> Vec<OutlineSymbol> {
    if source.is_empty() {
        return Vec::new();
    }
    let Some(lang) = detect_file_lang(path) else {
        return Vec::new();
    };
    let clean = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let total_lines = count_source_lines(clean);
    if let Some(syms) = dispatch_ts_symbols(path, lang, clean, total_lines) {
        return syms;
    }
    let lines = split_normalized_lines(clean);
    dispatch_lightweight_symbols(lang, &lines, Some(total_lines))
}

pub(crate) fn extract_outline_symbols(path: &Path, raw_lines: &[&str]) -> Vec<OutlineSymbol> {
    if raw_lines.is_empty() {
        return Vec::new();
    }
    let Some(lang) = detect_file_lang(path) else {
        return Vec::new();
    };
    let lines = normalize_lines(raw_lines);
    if ts::extract::is_ts_lang(lang) {
        let source = lines.join("\n");
        return dispatch_ts_symbols(path, lang, &source, lines.len()).unwrap_or_default();
    }
    dispatch_lightweight_symbols(lang, &lines, None)
}
