//! AST symbol extraction, old-vs-new comparison, signature change detection, and line attribution.

use super::diff_parse::{FileDiffStatus, LineRange, ParsedFileDiff};
use super::signature::{extract_signature_fingerprint_with_lang, truncate_signature_display};
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang, is_code_file_for_callers};
use agyrs_core::{AstAnalyzer, OutlineSymbol};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_SIG_DISPLAY_CHARS: usize = 100;

#[derive(Debug, Clone)]
pub(super) struct FileVersionPair {
    pub diff: ParsedFileDiff,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    pub ast_supported: bool,
    pub is_untracked: bool,
    pub skipped_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct FlatAstSymbol {
    qualified_name: String,
    match_name: String,
    bare_name: String,
    kind: String,
    start_line: usize,
    end_line: usize,
    sig_end_line: usize,
    exported: bool,
    is_container: bool,
    signature: String,
}

impl FlatAstSymbol {
    fn to_change(&self, exported: bool, change: SymbolChangeKind) -> SymbolChange {
        SymbolChange {
            qualified_name: self.qualified_name.clone(),
            bare_name: self.bare_name.clone(),
            kind: self.kind.clone(),
            start_line: self.start_line,
            end_line: self.end_line,
            sig_end_line: self.sig_end_line,
            old_signature: None,
            exported,
            change,
        }
    }
}

type SymbolKey = (String, String, usize);

fn index_symbols_by_occurrence(syms: Vec<FlatAstSymbol>) -> Vec<(SymbolKey, FlatAstSymbol)> {
    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    let mut out = Vec::with_capacity(syms.len());
    for sym in syms {
        let base_key = (sym.match_name.clone(), sym.kind.clone());
        let entry = counts.entry(base_key.clone()).or_insert(0);
        let occ = *entry;
        *entry += 1;
        out.push(((base_key.0, base_key.1, occ), sym));
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) enum SymbolChangeKind {
    Added,
    Removed,
    SignatureChanged { before: String, after: String },
    BodyChanged,
}

#[derive(Debug, Clone)]
pub(crate) struct SymbolChange {
    pub qualified_name: String,
    pub bare_name: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub sig_end_line: usize,
    pub old_signature: Option<LineRange>,
    pub exported: bool,
    pub change: SymbolChangeKind,
}

#[derive(Debug, Clone)]
pub(crate) struct FileImpactSummary {
    pub display_path: String,
    pub old_path: String,
    pub new_path: String,
    pub status: FileDiffStatus,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub ast_supported: bool,
    pub caller_eligible: bool,
    pub is_binary: bool,
    pub is_untracked: bool,
    pub skipped_reason: Option<String>,
    pub changes: Vec<SymbolChange>,
}

fn extract_bare_name(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    // Go methods look like `(s *Server) Handle`; pick the trailing identifier token.
    let token = trimmed.split_whitespace().next_back().unwrap_or(trimmed);
    let token = token.rsplit("::").next().unwrap_or(token);
    let token = token.rsplit('.').next().unwrap_or(token);
    token
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
        .to_string()
}

/// Normalizes Go method identity like `(s *Server) Start` to `(Server) Start` so renaming
/// the receiver variable never triggers a false remove + add.
pub(super) fn normalize_go_method_match_name(name: &str) -> Option<String> {
    let rest = name.trim().strip_prefix('(')?;
    let (recv_inner, after) = rest.split_once(')')?;
    let method_name = after.trim();
    let inner = recv_inner.trim();
    if method_name.is_empty() || inner.is_empty() {
        return None;
    }
    let mut bracket_depth = 0usize;
    let mut split_idx = None;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            c if c.is_whitespace() && bracket_depth == 0 => {
                split_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let recv_type = match split_idx {
        Some(idx) => inner[idx..].trim(),
        None => inner,
    };
    let base_type = recv_type.trim_start_matches('*').trim();
    (!base_type.is_empty()).then(|| format!("({base_type}) {method_name}"))
}

fn flatten_ast_symbols(
    symbols: &[OutlineSymbol],
    lines: &[&str],
    lang: Option<FileLang>,
    parent_prefix: Option<&str>,
    depth: usize,
    out: &mut Vec<FlatAstSymbol>,
) {
    for sym in symbols {
        let qualified_name = match parent_prefix {
            Some(prefix) => format!("{prefix}::{}", sym.name),
            None => sym.name.clone(),
        };
        let match_name = if lang == Some(FileLang::Go) && sym.kind == "method" {
            normalize_go_method_match_name(&sym.name).unwrap_or_else(|| qualified_name.clone())
        } else {
            qualified_name.clone()
        };
        let bare_name = extract_bare_name(&sym.name);
        let start_line = sym.start_line.max(1);
        let end_line = sym.end_line.max(start_line);
        let yaml_key = lang == Some(FileLang::Yaml) && sym.kind == "key";
        let (signature, sig_end_line) = if yaml_key {
            // The AST isolates the key even for quoted colons and inline values.
            (format!("{}:", sym.name), start_line)
        } else {
            extract_signature_fingerprint_with_lang(lines, start_line, end_line, lang)
        };
        let has_children = !sym.children.is_empty();

        out.push(FlatAstSymbol {
            qualified_name: qualified_name.clone(),
            match_name,
            bare_name,
            kind: sym.kind.clone(),
            start_line,
            end_line,
            sig_end_line,
            exported: sym.exported,
            // Keep the original two-level YAML section summary alongside deeper keys.
            is_container: has_children && !(yaml_key && depth == 1),
            signature,
        });

        if has_children {
            flatten_ast_symbols(
                &sym.children,
                lines,
                lang,
                Some(qualified_name.as_str()),
                depth + 1,
                out,
            );
        }
    }
}

fn extract_flat_symbols(
    ast_analyzer: &dyn AstAnalyzer,
    path: &Path,
    text: &str,
) -> Vec<FlatAstSymbol> {
    let normalized = normalize_crlf_cow(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let lang = detect_file_lang(path);
    let raw = ast_analyzer.extract_symbols_with_lines(path, &normalized, &lines);
    let mut flat = Vec::new();
    flatten_ast_symbols(&raw, &lines, lang, None, 0, &mut flat);
    flat
}

fn overlaps_any(start: usize, end: usize, ranges: &[LineRange]) -> bool {
    ranges.iter().any(|r| r.overlaps(start, end))
}

pub(super) fn analyze_file_symbols(
    pair: &FileVersionPair,
    repo_root: &Path,
    ast_analyzer: &dyn AstAnalyzer,
) -> FileImpactSummary {
    let display_path = if pair.diff.status == FileDiffStatus::Renamed
        && !pair.diff.old_path.is_empty()
        && pair.diff.old_path != pair.diff.new_path
    {
        format!("{} -> {}", pair.diff.old_path, pair.diff.new_path)
    } else if !pair.diff.new_path.is_empty() {
        pair.diff.new_path.clone()
    } else {
        pair.diff.old_path.clone()
    };

    let probe_rel = if !pair.diff.new_path.is_empty() {
        pair.diff.new_path.as_str()
    } else {
        pair.diff.old_path.as_str()
    };

    let mut summary = FileImpactSummary {
        display_path,
        old_path: pair.diff.old_path.clone(),
        new_path: pair.diff.new_path.clone(),
        status: pair.diff.status,
        added_lines: pair.diff.added_lines,
        removed_lines: pair.diff.removed_lines,
        ast_supported: pair.ast_supported,
        caller_eligible: false,
        is_binary: pair.diff.is_binary,
        is_untracked: pair.is_untracked,
        skipped_reason: pair.skipped_reason.clone(),
        changes: Vec::new(),
    };

    if pair.diff.is_binary || !pair.ast_supported || pair.skipped_reason.is_some() {
        return summary;
    }

    summary.caller_eligible = is_code_file_for_callers(Path::new(probe_rel));

    let old_abs = repo_root.join(&pair.diff.old_path);
    let new_abs = repo_root.join(probe_rel);

    let old_syms = pair
        .old_text
        .as_deref()
        .map(|t| extract_flat_symbols(ast_analyzer, &old_abs, t))
        .unwrap_or_default();
    let new_syms = pair
        .new_text
        .as_deref()
        .map(|t| extract_flat_symbols(ast_analyzer, &new_abs, t))
        .unwrap_or_default();

    // Key by `(match_name, kind, occurrence_idx)` so separate trait impls match independently
    // and Go receiver variable renames match the same method instead of false remove + add.
    let old_indexed = index_symbols_by_occurrence(old_syms);
    let old_order: Vec<SymbolKey> = old_indexed.iter().map(|(k, _)| k.clone()).collect();
    let old_map: HashMap<SymbolKey, FlatAstSymbol> = old_indexed.into_iter().collect();
    let new_order = index_symbols_by_occurrence(new_syms);

    let mut matched_old_keys: HashSet<SymbolKey> = HashSet::new();
    let mut raw_changes: Vec<(SymbolChange, Option<(usize, usize)>)> = Vec::new();
    let mut non_container_changed_new_spans: Vec<(usize, usize)> = Vec::new();
    let mut non_container_changed_old_spans: Vec<(usize, usize)> = Vec::new();

    for (key, new_sym) in &new_order {
        if let Some(old_sym) = old_map.get(key) {
            matched_old_keys.insert(key.clone());
            let touched_old =
                overlaps_any(old_sym.start_line, old_sym.end_line, &pair.diff.old_ranges);
            let touched_new =
                overlaps_any(new_sym.start_line, new_sym.end_line, &pair.diff.new_ranges);
            if touched_old || touched_new {
                let is_container = new_sym.is_container || old_sym.is_container;
                if !is_container {
                    non_container_changed_new_spans.push((new_sym.start_line, new_sym.end_line));
                    non_container_changed_old_spans.push((old_sym.start_line, old_sym.end_line));
                }
                if old_sym.signature != new_sym.signature {
                    let mut change = new_sym.to_change(
                        new_sym.exported || old_sym.exported,
                        SymbolChangeKind::SignatureChanged {
                            before: truncate_signature_display(
                                &old_sym.signature,
                                MAX_SIG_DISPLAY_CHARS,
                            ),
                            after: truncate_signature_display(
                                &new_sym.signature,
                                MAX_SIG_DISPLAY_CHARS,
                            ),
                        },
                    );
                    change.old_signature = Some(LineRange {
                        start: old_sym.start_line,
                        end: old_sym.sig_end_line.max(old_sym.start_line),
                    });
                    raw_changes.push((change, None));
                } else {
                    raw_changes.push((
                        new_sym.to_change(new_sym.exported, SymbolChangeKind::BodyChanged),
                        is_container.then_some((old_sym.start_line, old_sym.end_line)),
                    ));
                }
            }
        } else {
            let added = pair.diff.status == FileDiffStatus::Added
                || overlaps_any(new_sym.start_line, new_sym.end_line, &pair.diff.new_ranges);
            if added {
                if !new_sym.is_container {
                    non_container_changed_new_spans.push((new_sym.start_line, new_sym.end_line));
                }
                raw_changes.push((
                    new_sym.to_change(new_sym.exported, SymbolChangeKind::Added),
                    None,
                ));
            }
        }
    }

    for key in &old_order {
        if matched_old_keys.contains(key) {
            continue;
        }
        if let Some(old_sym) = old_map.get(key) {
            let removed = pair.diff.status == FileDiffStatus::Deleted
                || overlaps_any(old_sym.start_line, old_sym.end_line, &pair.diff.old_ranges);
            if removed {
                if !old_sym.is_container {
                    non_container_changed_old_spans.push((old_sym.start_line, old_sym.end_line));
                }
                raw_changes.push((
                    old_sym.to_change(old_sym.exported, SymbolChangeKind::Removed),
                    None,
                ));
            }
        }
    }

    // Suppress redundant container `[body]` entries only when every touched old/new range
    // inside that container (in its respective old/new line coordinates) is explained by children.
    let ranges_covered =
        |ranges: &[LineRange], start: usize, end: usize, spans: &[(usize, usize)]| {
            ranges
                .iter()
                .filter(|r| r.overlaps(start, end))
                .all(|r| spans.iter().any(|&(cs, ce)| r.overlaps(cs, ce)))
        };
    let mut changes: Vec<SymbolChange> = Vec::with_capacity(raw_changes.len());
    for (sym_change, container_old_span) in raw_changes {
        if let Some((old_start, old_end)) = container_old_span {
            let new_covered = ranges_covered(
                &pair.diff.new_ranges,
                sym_change.start_line,
                sym_change.end_line,
                &non_container_changed_new_spans,
            );
            let old_covered = ranges_covered(
                &pair.diff.old_ranges,
                old_start,
                old_end,
                &non_container_changed_old_spans,
            );
            let has_child_inside = non_container_changed_new_spans
                .iter()
                .any(|&(cs, ce)| cs >= sym_change.start_line && ce <= sym_change.end_line)
                || non_container_changed_old_spans
                    .iter()
                    .any(|&(cs, ce)| cs >= old_start && ce <= old_end);
            if has_child_inside && new_covered && old_covered {
                continue;
            }
        }
        changes.push(sym_change);
    }

    changes.sort_by_key(|c| (c.start_line, c.end_line, c.qualified_name.clone()));
    summary.changes = changes;
    summary
}
