//! Map breaking declarations to scan targets without collapsing same-named members.
use super::callers::{CallerMatchKind, CallerTarget, MAX_CALLER_SCAN_SYMBOLS};
use super::callers_ctor::classify_constructor_target;
use super::callers_filter::is_caller_eligible_symbol_kind;
use super::symbols::{
    FileImpactSummary, SymbolChange, SymbolChangeKind, normalize_go_method_match_name,
};
use crate::symbol_query::{is_valid_ident_chars, parse_symbol_query};
use crate::workspace_io::push_unique_str;
use agyrs_core::lang::{FileLang, detect_file_lang, powershell_command_name};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const NOISE_SYMBOL_NAMES: &[&str] = &[
    "new",
    "default",
    "main",
    "test",
    "tests",
    "drop",
    "fmt",
    "from",
    "into",
    "clone",
    "init",
    "constructor",
    "tostring",
    "render",
    "setup",
    "teardown",
    "__init__",
];

pub(super) struct CollectedCallerTargets {
    pub targets: Vec<CallerTarget>,
    /// Source identities in the same order as the ranked scan targets. A display label can
    /// group several files, normalize a Go receiver, or describe constructor call syntax.
    pub declarations: Vec<Vec<Declaration>>,
    pub skipped_symbols: Vec<String>,
    pub noise_skipped_symbols: Vec<String>,
}

pub(super) struct Declaration {
    pub file: usize,
    pub change: usize,
}

fn qualified_member(sym: &SymbolChange, lang: Option<FileLang>) -> (String, Option<String>) {
    if lang == Some(FileLang::Go)
        && sym.kind == "method"
        && let Some(normalized) = normalize_go_method_match_name(&sym.qualified_name)
        && let Some((receiver, _)) = normalized
            .strip_prefix('(')
            .and_then(|name| name.split_once(')'))
    {
        let owner = receiver.split('[').next().unwrap_or(receiver);
        return (
            format!("{owner}::{}", sym.bare_name),
            Some(owner.to_string()),
        );
    }
    let owner = parse_symbol_query(&sym.qualified_name)
        .ok()
        .and_then(|query| query.owner);
    (sym.qualified_name.clone(), owner)
}

pub(super) fn collect_caller_targets(summaries: &[FileImpactSummary]) -> CollectedCallerTargets {
    let mut by_key = HashMap::new();
    let mut groups: Vec<(CallerTarget, Vec<Declaration>)> = Vec::new();
    let mut noise_skipped_symbols: Vec<String> = Vec::new();
    let mut noise_skipped_seen: HashSet<String> = HashSet::new();

    for (file, summary) in summaries.iter().enumerate() {
        if !summary.caller_eligible {
            continue;
        }
        let probe_rel = if !summary.new_path.is_empty() {
            summary.new_path.as_str()
        } else {
            summary.old_path.as_str()
        };
        let lang = detect_file_lang(Path::new(probe_rel));

        for (change, sym) in summary.changes.iter().enumerate() {
            let is_breaking = matches!(
                sym.change,
                SymbolChangeKind::SignatureChanged { .. } | SymbolChangeKind::Removed
            );
            if !is_breaking || !is_caller_eligible_symbol_kind(&sym.kind) {
                continue;
            }

            let mut qualified_owner = None;
            let resolved_target = if let Some(ctor) =
                classify_constructor_target(&sym.qualified_name, &sym.bare_name, lang)
            {
                Some(ctor)
            } else if NOISE_SYMBOL_NAMES.contains(&sym.bare_name.to_ascii_lowercase().as_str())
                || (is_valid_ident_chars(&sym.bare_name) && sym.bare_name.chars().count() < 2)
            {
                let label = if sym.qualified_name.is_empty() {
                    sym.bare_name.clone()
                } else {
                    sym.qualified_name.clone()
                };
                if noise_skipped_seen.insert(label.clone()) {
                    noise_skipped_symbols.push(label);
                }
                None
            } else if lang == Some(FileLang::PowerShell) && sym.kind == "function" {
                Some((
                    format!(
                        "powershell::{}",
                        powershell_command_name(&sym.bare_name).to_lowercase()
                    ),
                    sym.bare_name.clone(),
                    CallerMatchKind::BareIdent,
                ))
            } else if is_valid_ident_chars(&sym.bare_name) {
                let (name, owner) = qualified_member(sym, lang);
                qualified_owner = owner;
                let kind = match sym.kind.as_str() {
                    "fn" | "method" | "function" | "def" | "func" => CallerMatchKind::Call {
                        free: lang == Some(FileLang::Rust) && sym.qualified_name == sym.bare_name,
                    },
                    _ => CallerMatchKind::BareIdent,
                };
                Some((format!("ident::{lang:?}::{name}"), name, kind))
            } else {
                None
            };

            let Some((key, display_name, match_kind)) = resolved_target else {
                continue;
            };

            let index = *by_key.entry(key).or_insert_with(|| {
                let index = groups.len();
                groups.push((
                    CallerTarget {
                        display_name,
                        bare_name: sym.bare_name.clone(),
                        match_kind,
                        exported: sym.exported,
                        source_paths: Vec::new(),
                        def_exclusions: Vec::new(),
                        qualified_owner,
                    },
                    Vec::new(),
                ));
                index
            });
            let (entry, declarations) = &mut groups[index];
            declarations.push(Declaration { file, change });
            entry.exported |= sym.exported;
            push_unique_str(&mut entry.source_paths, summary.new_path.clone());
            push_unique_str(&mut entry.source_paths, summary.old_path.clone());
            if matches!(sym.change, SymbolChangeKind::SignatureChanged { .. })
                && !summary.new_path.is_empty()
            {
                entry.def_exclusions.push((
                    summary.new_path.clone(),
                    sym.start_line,
                    sym.sig_end_line.max(sym.start_line),
                ));
            }
        }
    }

    groups.sort_by_key(|(target, _)| !target.exported);
    let skipped_symbols = if groups.len() > MAX_CALLER_SCAN_SYMBOLS {
        groups
            .drain(MAX_CALLER_SCAN_SYMBOLS..)
            .map(|(target, _)| target.display_name)
            .collect()
    } else {
        Vec::new()
    };

    let (targets, declarations) = groups.into_iter().unzip();
    CollectedCallerTargets {
        targets,
        declarations,
        skipped_symbols,
        noise_skipped_symbols,
    }
}
