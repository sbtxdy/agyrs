//! Tree-sitter pre/post-edit syntax and exported-API notice generation for external edit hooks.

use agyrs_core::encoding::{
    RequestedEncoding, decode_text_buffer_with_gb_fallback, normalize_crlf_cow,
};
use agyrs_core::lang::{detect_file_lang, is_code_file_for_callers};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_display_rel_path};
use agyrs_core::signature::{SignatureSource, visit_exported_signatures};
use agyrs_core::{AstAnalyzer, SyntaxIssue};
use agyrs_outline::TreeSitterAstAnalyzer;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_HOOK_AST_FILE_BYTES: usize = 512 * 1024;

pub(crate) struct AstPreEditBaseline {
    pub(crate) revision: Option<String>,
    pub(crate) issues: Option<Vec<SyntaxIssue>>,
    pub(crate) exported_sigs: Option<Vec<(String, String)>>,
}

pub(super) fn read_capped_source_text(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() > MAX_HOOK_AST_FILE_BYTES as u64
    {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.len() > MAX_HOOK_AST_FILE_BYTES {
        return None;
    }
    let display = path.to_string_lossy();
    let decoded =
        decode_text_buffer_with_gb_fallback(&bytes, &display, RequestedEncoding::Auto, true)
            .ok()?;
    Some(normalize_crlf_cow(&decoded.raw_content).into_owned())
}

fn collect_exported_sigs_vec(
    path: &Path,
    text: &str,
    analyzer: &TreeSitterAstAnalyzer,
) -> Vec<(String, String)> {
    if !is_code_file_for_callers(path) {
        return Vec::new();
    }
    let syms = analyzer.extract_symbols_from_str(path, text);
    let lang = detect_file_lang(path);
    let mut out = Vec::new();
    visit_exported_signatures(
        &syms,
        text,
        lang,
        SignatureSource::Hook,
        |name, _, signature| {
            out.push((name, signature));
        },
    );
    out
}

pub(crate) fn capture_pre_edit_ast(
    path: &Path,
    existed: bool,
    is_dir: bool,
    is_symlink: bool,
) -> AstPreEditBaseline {
    if !existed {
        return AstPreEditBaseline {
            revision: None,
            issues: Some(Vec::new()),
            exported_sigs: None,
        };
    }
    if is_dir || is_symlink {
        return AstPreEditBaseline {
            revision: None,
            issues: None,
            exported_sigs: None,
        };
    }
    let analyzer = TreeSitterAstAnalyzer;
    if !analyzer.is_supported_path(path) {
        return AstPreEditBaseline {
            revision: None,
            issues: None,
            exported_sigs: None,
        };
    }
    let Some(text) = read_capped_source_text(path) else {
        return AstPreEditBaseline {
            revision: None,
            issues: None,
            exported_sigs: None,
        };
    };
    let syntax_report = analyzer.check_syntax(path, &text);
    let issues = syntax_report.supported.then_some(syntax_report.issues);
    let sigs = collect_exported_sigs_vec(path, &text, &analyzer);
    AstPreEditBaseline {
        revision: Some(agyrs_core::rev::content_rev(&text)),
        issues,
        exported_sigs: (!sigs.is_empty()).then_some(sigs),
    }
}

fn count_net_new_syntax_issues(
    old_issues: &[SyntaxIssue],
    new_issues: &[SyntaxIssue],
) -> (usize, Option<(usize, String)>) {
    let mut old_counts: HashMap<(&str, &str), usize> = HashMap::with_capacity(old_issues.len());
    for issue in old_issues {
        *old_counts
            .entry((issue.kind.as_str(), issue.snippet.as_str()))
            .or_insert(0) += 1;
    }
    let mut count = 0usize;
    let mut first = None;
    for issue in new_issues {
        let key = (issue.kind.as_str(), issue.snippet.as_str());
        if let Some(rem) = old_counts.get_mut(&key)
            && *rem > 0
        {
            *rem -= 1;
            continue;
        }
        if first.is_none() {
            first = Some((issue.line, issue.kind.clone()));
        }
        count += 1;
    }
    (count, first)
}

fn collect_sig_delta_tags(
    old_sigs: &[(String, String)],
    new_sigs: &[(String, String)],
) -> Vec<(String, &'static str)> {
    let mut old_map: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, fp) in old_sigs {
        old_map.entry(name.as_str()).or_default().push(fp.as_str());
    }
    let mut new_map: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, fp) in new_sigs {
        new_map.entry(name.as_str()).or_default().push(fp.as_str());
    }
    let mut deltas = Vec::new();
    for (name, old_list) in old_map {
        match new_map.get(name) {
            None => deltas.push((name.to_string(), "removed")),
            Some(new_list) if *new_list != old_list => {
                deltas.push((name.to_string(), "sig changed"))
            }
            Some(_) => {}
        }
    }
    deltas
}

fn top_callers(root: &Path, target: &Path, deltas: &[(String, &'static str)]) -> String {
    let canon_root = canonicalize_best_effort(root);
    let root = canon_root.as_path();
    let canon_target = canonicalize_best_effort(target);
    let target = canon_target.as_path();
    let analyzer = TreeSitterAstAnalyzer;
    let deadline = Instant::now() + Duration::from_millis(250);
    let rel = to_display_rel_path(root, target);
    let mut callers = Vec::new();
    let mut graphs = HashMap::new();
    for (symbol, _) in deltas.iter().take(3) {
        if Instant::now() >= deadline {
            break;
        }
        let Ok(uses) = agyrs_analyze::inspection::usage_lines(
            root,
            symbol,
            (&rel, 0),
            &analyzer,
            None,
            deadline,
            24,
        ) else {
            continue;
        };
        let bare = symbol.rsplit("::").next().unwrap_or(symbol);
        for (path, line) in uses.sites {
            if Instant::now() >= deadline {
                break;
            }
            let path = canonicalize_best_effort(&path);
            let Some(file) = rel_posix_under(root, &path) else {
                continue;
            };
            let graph = graphs.entry(path.clone()).or_insert_with(|| {
                let source = read_capped_source_text(&path)?;
                analyzer.extract_call_graph(&path, &source)
            });
            if let Some((caller, site)) = graph.as_ref().and_then(|graph| {
                graph.functions.iter().find_map(|function| {
                    function
                        .calls
                        .iter()
                        .find(|call| call.name == bare && call.line == line)
                        .map(|call| (function, call))
                })
            }) {
                let evidence = match site.dispatch {
                    agyrs_core::CallDispatch::Direct => "",
                    agyrs_core::CallDispatch::Constructor => " [new]",
                    agyrs_core::CallDispatch::Dynamic => " [dynamic?]",
                    agyrs_core::CallDispatch::Macro => " [macro]",
                };
                let closure = if site.via_closure {
                    " [via_closure]"
                } else {
                    ""
                };
                let location = format!("{file}:{} {}{evidence}{closure}", caller.line, caller.name);
                if !callers.contains(&location) {
                    callers.push(location);
                }
                if callers.len() == 3 {
                    return callers.join(", ");
                }
            }
        }
    }
    if callers.is_empty() {
        "none confirmed within budget".to_owned()
    } else {
        callers.join(", ")
    }
}

pub(super) struct PostEditNotice {
    pub message: Option<String>,
    pub changed_rev: String,
}

pub(super) fn evaluate_post_edit_notice(
    ws_root: &Path,
    target_path: &Path,
    old_issues: Option<&[SyntaxIssue]>,
    old_sigs: Option<&[(String, String)]>,
    old_revision: Option<&str>,
) -> Option<PostEditNotice> {
    let analyzer = TreeSitterAstAnalyzer;
    if !analyzer.is_supported_path(target_path) {
        return None;
    }
    let text = read_capped_source_text(target_path)?;
    let mut parts = Vec::new();
    let changed_rev = agyrs_core::rev::content_rev(&text);
    if old_revision == Some(changed_rev.as_str()) {
        return None;
    }

    if let Some(issues) = old_issues {
        let report = analyzer.check_syntax(target_path, &text);
        if report.supported {
            let (new_count, first) = count_net_new_syntax_issues(issues, &report.issues);
            if new_count > 0 {
                let first_desc = first
                    .map(|(line, kind)| format!(" (L{line}: {kind})"))
                    .unwrap_or_default();
                parts.push(format!("{new_count} net-new syntax error(s){first_desc}"));
            }
        }
    }

    if let Some(sigs) = old_sigs
        && !sigs.is_empty()
    {
        let new_sigs = collect_exported_sigs_vec(target_path, &text, &analyzer);
        let deltas = collect_sig_delta_tags(sigs, &new_sigs);
        if !deltas.is_empty() {
            let summary: Vec<String> = deltas
                .iter()
                .take(3)
                .map(|(sym, tag)| format!("{sym} [{tag}]"))
                .collect();
            parts.push(format!("exported API changed: {}", summary.join(", ")));
            let callers = top_callers(ws_root, target_path, &deltas);
            if read_capped_source_text(target_path).as_deref() != Some(&text) {
                return None;
            }
            parts.push(format!("Top-3 callers [static, partial]: {callers}"));
        }
    }

    let canon_root = canonicalize_best_effort(ws_root);
    let canon_target = canonicalize_best_effort(target_path);
    let rel = to_display_rel_path(&canon_root, &canon_target);
    Some(PostEditNotice {
        message: (!parts.is_empty()).then(|| format!("[agyrs hook] {rel}: {}", parts.join("; "))),
        changed_rev,
    })
}
