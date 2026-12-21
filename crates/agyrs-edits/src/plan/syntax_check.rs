//! Pre-commit Tree-sitter syntax preflight check with source-aligned issue filtering
//! and byte-budgeted warning rendering.

use super::planner::HunkSource;
use crate::commit::fs_ops::normalize_path_key;
use crate::types::{EditFailure, PlanOp, PlannedWrite, SyntaxCheckMode};
use agyrs_core::encoding::{RequestedEncoding, decode_text_buffer_with_gb_fallback};
use agyrs_core::{AstAnalyzer, OutlineSymbol, SyntaxIssue};
use rayon::prelude::*;
use similar::{ChangeTag, DiffOp, TextDiff};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_REPORTED_SYNTAX_ISSUES: usize = 20;
const ANALYZER_ISSUE_CAP: usize = 512;

#[derive(Debug, Clone)]
pub(crate) struct SyntaxWarningEntry {
    target_key: String,
    pub(crate) message: String,
}

enum PlanSyntax {
    Skipped,
    MissingGrammar(&'static str),
    Checked(Vec<SyntaxIssue>),
}

pub(crate) struct SyntaxPreflightResult {
    pub(crate) valid_plans: Vec<PlannedWrite>,
    pub(crate) errors: Vec<EditFailure>,
    pub(crate) warnings: Vec<SyntaxWarningEntry>,
    pub(crate) status: &'static str,
}

fn plan_target_key(plan: &PlannedWrite) -> String {
    normalize_path_key(plan.effective_path())
}

fn insert_dropped_vacator_keys(
    dropped_vacator_keys: &mut HashMap<String, String>,
    path: &Path,
    rel_path: &str,
) {
    dropped_vacator_keys.insert(normalize_path_key(path), rel_path.to_string());
    if let Some(resolved) = crate::commit::fs_ops::resolve_windows_short_alias_path(path) {
        dropped_vacator_keys.insert(normalize_path_key(&resolved), rel_path.to_string());
    }
}

fn lookup_dropped_vacator(
    path: &Path,
    dropped_vacator_keys: &HashMap<String, String>,
) -> Option<String> {
    if let Some(vacator_rel) = dropped_vacator_keys.get(&normalize_path_key(path)) {
        return Some(vacator_rel.clone());
    }
    crate::commit::fs_ops::resolve_windows_short_alias_path(path).and_then(|resolved| {
        dropped_vacator_keys
            .get(&normalize_path_key(&resolved))
            .cloned()
    })
}

fn find_dropped_vacator_for_plan(
    plan: &PlannedWrite,
    dropped_vacator_keys: &HashMap<String, String>,
) -> Option<String> {
    if plan.is_no_op || plan.is_delete() {
        return None;
    }
    let dest_path = plan.effective_path();
    if plan.destination_vacated_in_batch()
        && let Some(vacator_rel) = lookup_dropped_vacator(dest_path, dropped_vacator_keys)
    {
        return Some(vacator_rel);
    }
    let mut cur = dest_path.parent();
    while let Some(ancestor) = cur {
        if let Some(vacator_rel) = lookup_dropped_vacator(ancestor, dropped_vacator_keys) {
            return Some(vacator_rel);
        }
        cur = ancestor.parent();
    }
    None
}

// Match untouched lines across insertions and deletions above the diagnostic.
// Identical snippets on newly edited lines still represent new errors.
fn unchanged_old_line(ops: &[DiffOp], line: usize) -> Option<usize> {
    let index = line.checked_sub(1)?;
    let pos = ops.partition_point(|op| op.new_range().end <= index);
    let DiffOp::Equal {
        old_index,
        new_index,
        ..
    } = *ops.get(pos)?
    else {
        return None;
    };
    Some(old_index + (index - new_index) + 1)
}

enum SymbolScope<'a> {
    TopLevel,
    Scoped(usize, usize, Vec<(&'a str, &'a str)>),
    Ambiguous,
}

fn enclosing_symbol(symbols: &[OutlineSymbol], line: usize) -> SymbolScope<'_> {
    let mut enclosing = symbols
        .iter()
        .filter(|symbol| (symbol.start_line..=symbol.end_line).contains(&line));
    let Some(symbol) = enclosing.next() else {
        return SymbolScope::TopLevel;
    };
    // Shared declaration lines cannot be scoped safely by line alone.
    if enclosing.next().is_some() || symbol.name.is_empty() || symbol.name.contains(['\r', '\n']) {
        return SymbolScope::Ambiguous;
    }
    if symbol
        .children
        .iter()
        .any(|child| (child.start_line..=child.end_line).contains(&line))
    {
        return match enclosing_symbol(&symbol.children, line) {
            SymbolScope::Scoped(start, end, mut chain) => {
                chain.insert(0, (symbol.kind.as_str(), symbol.name.as_str()));
                SymbolScope::Scoped(start, end, chain)
            }
            SymbolScope::Ambiguous => SymbolScope::Ambiguous,
            SymbolScope::TopLevel => SymbolScope::Scoped(
                symbol.start_line,
                symbol.end_line,
                vec![(symbol.kind.as_str(), symbol.name.as_str())],
            ),
        };
    }
    SymbolScope::Scoped(
        symbol.start_line,
        symbol.end_line,
        vec![(symbol.kind.as_str(), symbol.name.as_str())],
    )
}

fn unique_scope(mut symbols: &[OutlineSymbol], path: &[(&str, &str)]) -> bool {
    for &(kind, name) in path {
        let mut matching = symbols
            .iter()
            .filter(|symbol| symbol.kind == kind && symbol.name == name);
        let Some(owner) = matching.next() else {
            return false;
        };
        if matching.next().is_some() {
            return false;
        }
        symbols = &owner.children;
    }
    true
}

fn matching_old_line(
    ops: &[DiffOp],
    old: &HunkSource<'_>,
    new: &HunkSource<'_>,
    line: usize,
) -> Option<usize> {
    let previous = unchanged_old_line(ops, line)?;
    // A whole copied body can align across different declarations. Overloads
    // and repeated blocks can share kinds and names, so require aligned
    // declarations when the path is ambiguous.
    match (
        enclosing_symbol(old.symbols(), previous),
        enclosing_symbol(new.symbols(), line),
    ) {
        (SymbolScope::TopLevel, SymbolScope::TopLevel) => Some(previous),
        (SymbolScope::Scoped(old_start, _, left), SymbolScope::Scoped(new_start, _, right))
            if left == right =>
        {
            let aligned = unchanged_old_line(ops, new_start) == Some(old_start);
            let same_scope = aligned
                || (unique_scope(old.symbols(), &left) && unique_scope(new.symbols(), &right));
            same_scope.then_some(previous)
        }
        _ => None,
    }
}

fn filter_net_new_syntax_issues(
    old: &HunkSource<'_>,
    new: &HunkSource<'_>,
    old_issues: &[SyntaxIssue],
    new_issues: Vec<SyntaxIssue>,
) -> Vec<SyntaxIssue> {
    if old_issues.is_empty() || new_issues.is_empty() {
        return new_issues;
    }
    // Ignore line endings. If the diff times out, unmatched lines stay visible.
    let diff = TextDiff::configure()
        .timeout(std::time::Duration::from_millis(100))
        .diff_slices(
            &old.text.lines().collect::<Vec<_>>(),
            &new.text.lines().collect::<Vec<_>>(),
        );
    let old_line = |line| matching_old_line(diff.ops(), old, new, line);
    let key = |line, issue: &SyntaxIssue| {
        (
            line,
            issue.column,
            issue.kind.clone(),
            issue.snippet.clone(),
        )
    };
    let mut old_counts = HashMap::with_capacity(old_issues.len());
    for issue in old_issues {
        *old_counts.entry(key(issue.line, issue)).or_insert(0usize) += 1;
    }
    let mut net_new = Vec::new();
    for issue in new_issues {
        if let Some(line) = old_line(issue.line)
            && let Some(count) = old_counts.get_mut(&key(line, &issue))
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        net_new.push(issue);
    }
    if old_issues.len() >= ANALYZER_ISSUE_CAP {
        suppress_horizon_exposed_issues(
            &diff,
            old_issues,
            net_new,
            old_counts.values().sum(),
            old_line,
        )
    } else {
        net_new
    }
}

#[derive(Default)]
struct DelimiterTally {
    paren_net: isize,
    brace_net: isize,
    bracket_net: isize,
    dquote_count: usize,
    block_comment_net: isize,
}

impl DelimiterTally {
    fn observe_line(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => self.paren_net += 1,
                b')' => self.paren_net -= 1,
                b'{' => self.brace_net += 1,
                b'}' => self.brace_net -= 1,
                b'[' => self.bracket_net += 1,
                b']' => self.bracket_net -= 1,
                b'"' => self.dquote_count += 1,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    self.block_comment_net += 1;
                    i += 1;
                }
                b'*' if bytes.get(i + 1) == Some(&b'/') => {
                    self.block_comment_net -= 1;
                    i += 1;
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn introduced_unclosed(&self, after: &Self) -> bool {
        after.paren_net > self.paren_net
            || after.brace_net > self.brace_net
            || after.bracket_net > self.bracket_net
            || (after.dquote_count % 2) != (self.dquote_count % 2)
            || after.block_comment_net > self.block_comment_net
    }
}

/// When an analyzer caps pre-existing syntax issues (at ANALYZER_ISSUE_CAP, 512), fixing an earlier error
/// can expose pre-existing errors beyond the old report's cutoff line. Suppress at most
/// `max_suppress` unchanged post-cutoff issues unless the edit introduced unclosed structure.
fn suppress_horizon_exposed_issues(
    diff: &TextDiff<'_, '_, str>,
    old_issues: &[SyntaxIssue],
    net_new: Vec<SyntaxIssue>,
    max_suppress: usize,
    matching_line: impl Fn(usize) -> Option<usize>,
) -> Vec<SyntaxIssue> {
    if net_new.is_empty() || max_suppress == 0 {
        return net_new;
    }
    let Some(old_cutoff) = old_issues.iter().map(|i| (i.line, i.column)).max() else {
        return net_new;
    };

    let mut deleted = DelimiterTally::default();
    let mut inserted = DelimiterTally::default();
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {}
            ChangeTag::Delete => deleted.observe_line(change.value()),
            ChangeTag::Insert => inserted.observe_line(change.value()),
        }
    }
    if deleted.introduced_unclosed(&inserted) {
        return net_new;
    }
    let mut suppressed = 0usize;
    let mut kept = Vec::with_capacity(net_new.len());
    for issue in net_new {
        if suppressed < max_suppress
            && let Some(old_line) = matching_line(issue.line)
            && (old_line, issue.column) > old_cutoff
        {
            suppressed += 1;
            continue;
        }
        kept.push(issue);
    }
    kept
}

fn format_issue_line(rel_path: &str, issue: &SyntaxIssue, sep: &str) -> String {
    if issue.snippet.is_empty() {
        format!(
            "{rel_path}:{}:{} [{}]",
            issue.line, issue.column, issue.kind
        )
    } else {
        format!(
            "{rel_path}:{}:{} [{}]{sep}{}",
            issue.line, issue.column, issue.kind, issue.snippet
        )
    }
}

fn check_plan_net_new_issues(plan: &PlannedWrite, analyzer: &dyn AstAnalyzer) -> PlanSyntax {
    if plan.is_delete()
        || plan.is_no_op
        || (plan.is_rename() && plan.source.symlink_target().is_some())
    {
        return PlanSyntax::Skipped;
    }

    let target_path = plan.effective_path();
    if !analyzer.is_supported_path(target_path) {
        return agyrs_core::lang::missing_grammar(analyzer, target_path)
            .map_or(PlanSyntax::Skipped, PlanSyntax::MissingGrammar);
    }
    let display_path = plan.effective_rel_path();
    let new_text: Cow<'_, str> = if let Some(ref pre) = plan.diff_new_text {
        Cow::Borrowed(pre.as_str())
    } else {
        let Ok(new_decoded) = decode_text_buffer_with_gb_fallback(
            &plan.new_bytes,
            display_path,
            RequestedEncoding::Auto,
            true,
        ) else {
            return PlanSyntax::Skipped;
        };
        Cow::Owned(new_decoded.raw_content)
    };
    let new_report = analyzer.check_syntax(target_path, &new_text);
    if !new_report.supported {
        return PlanSyntax::Skipped;
    }
    if new_report.issues.is_empty() {
        return PlanSyntax::Checked(Vec::new());
    }

    let old_text: Option<Cow<'_, str>> = if plan.source.existed() {
        if let Some(ref pre) = plan.diff_old_text {
            Some(Cow::Borrowed(pre.as_str()))
        } else if let Some(orig_bytes) = plan.source.bytes() {
            decode_text_buffer_with_gb_fallback(
                orig_bytes,
                &plan.rel_path,
                RequestedEncoding::Auto,
                true,
            )
            .ok()
            .map(|d| Cow::Owned(d.raw_content))
        } else {
            None
        }
    } else {
        None
    };
    let Some(old_src) = old_text else {
        return PlanSyntax::Checked(new_report.issues);
    };
    let old_report = analyzer.check_syntax(&plan.write_target_path, &old_src);
    if old_report.supported {
        PlanSyntax::Checked(filter_net_new_syntax_issues(
            &HunkSource::new(&plan.write_target_path, &old_src, Some(analyzer)),
            &HunkSource::new(target_path, &new_text, Some(analyzer)),
            &old_report.issues,
            new_report.issues,
        ))
    } else {
        PlanSyntax::Checked(new_report.issues)
    }
}

pub(crate) fn run_syntax_preflight(
    plans: Vec<PlannedWrite>,
    mode: SyntaxCheckMode,
    analyzer: &dyn AstAnalyzer,
    best_effort: bool,
) -> SyntaxPreflightResult {
    if mode == SyntaxCheckMode::Off {
        return SyntaxPreflightResult {
            valid_plans: plans,
            errors: Vec::new(),
            warnings: Vec::new(),
            status: "not_run",
        };
    }
    let issues_per_plan: Vec<_> = if plans.len() >= 2 {
        plans
            .par_iter()
            .map(|plan| check_plan_net_new_issues(plan, analyzer))
            .collect()
    } else {
        plans
            .iter()
            .map(|plan| check_plan_net_new_issues(plan, analyzer))
            .collect()
    };

    let checked = issues_per_plan
        .iter()
        .filter(|result| matches!(result, PlanSyntax::Checked(_)))
        .count();
    let status = if checked == 0 {
        "not_run"
    } else if checked
        < plans
            .iter()
            .filter(|plan| !plan.is_delete() && !plan.is_no_op)
            .count()
    {
        "partial"
    } else {
        "passed"
    };
    match mode {
        SyntaxCheckMode::Off => unreachable!(),
        SyntaxCheckMode::Warn => {
            let mut warnings = Vec::new();
            for (plan, result) in plans.iter().zip(issues_per_plan) {
                let rel_path = plan.effective_rel_path();
                match result {
                    PlanSyntax::MissingGrammar(name) => warnings.push(SyntaxWarningEntry {
                        target_key: plan_target_key(plan),
                        message: format!(
                            "{rel_path}: {}",
                            agyrs_core::lang::grammar_unavailable(name)
                        ),
                    }),
                    PlanSyntax::Checked(issues) if !issues.is_empty() => {
                        let target_key = plan_target_key(plan);
                        for issue in issues.iter().take(MAX_REPORTED_SYNTAX_ISSUES) {
                            warnings.push(SyntaxWarningEntry {
                                target_key: target_key.clone(),
                                message: format_issue_line(rel_path, issue, ": "),
                            });
                        }
                    }
                    _ => {}
                }
            }
            SyntaxPreflightResult {
                valid_plans: plans,
                errors: Vec::new(),
                status: if warnings.is_empty() {
                    status
                } else {
                    "warning"
                },
                warnings,
            }
        }
        SyntaxCheckMode::Strict => {
            let mut valid_plans = Vec::with_capacity(plans.len());
            let mut errors = Vec::new();
            let mut dropped_vacator_keys: HashMap<String, String> = HashMap::new();

            for (plan, result) in plans.into_iter().zip(issues_per_plan) {
                let rel_path = plan.effective_rel_path();
                match result {
                    PlanSyntax::MissingGrammar(name) => errors.push(EditFailure::for_plan(
                        &plan,
                        rel_path,
                        format!(
                            "{rel_path}: {}",
                            agyrs_core::lang::grammar_unavailable(name)
                        ),
                    )),
                    PlanSyntax::Skipped if plan.has_ast && !plan.is_no_op => {
                        errors.push(EditFailure::for_plan(
                            &plan,
                            rel_path,
                            format!("{rel_path}: AST rewrite requires an available syntax check"),
                        ))
                    }
                    PlanSyntax::Checked(issues) if !issues.is_empty() => {
                        for issue in issues.iter().take(MAX_REPORTED_SYNTAX_ISSUES) {
                            errors.push(EditFailure::for_plan(
                                &plan,
                                rel_path,
                                format_issue_line(rel_path, issue, " "),
                            ));
                        }
                        if issues.len() > MAX_REPORTED_SYNTAX_ISSUES {
                            errors.push(EditFailure::for_plan(
                                &plan,
                                rel_path,
                                format!(
                                    "{rel_path}: ... (+{} more syntax issue(s))",
                                    issues.len() - MAX_REPORTED_SYNTAX_ISSUES
                                ),
                            ));
                        }
                    }
                    _ => {
                        valid_plans.push(plan);
                        continue;
                    }
                }
                if best_effort && matches!(plan.op, PlanOp::MoveRename(_)) {
                    insert_dropped_vacator_keys(
                        &mut dropped_vacator_keys,
                        &plan.write_target_path,
                        &plan.rel_path,
                    );
                }
            }

            // In best_effort mode, skip any remaining plan whose destination or ancestor depended on a dropped rename.
            if best_effort && !dropped_vacator_keys.is_empty() {
                loop {
                    let mut changed = false;
                    let mut next_valid = Vec::with_capacity(valid_plans.len());
                    for plan in valid_plans {
                        if let Some(vacator_rel) =
                            find_dropped_vacator_for_plan(&plan, &dropped_vacator_keys)
                        {
                            let target = plan.effective_rel_path();
                            errors.push(EditFailure::for_plan(
                                &plan,
                                target,
                                format!(
                                    "{target}: skipped because vacating rename '{vacator_rel}' failed syntax check"
                                ),
                            ));
                            if matches!(plan.op, PlanOp::MoveRename(_)) {
                                insert_dropped_vacator_keys(
                                    &mut dropped_vacator_keys,
                                    &plan.write_target_path,
                                    &plan.rel_path,
                                );
                            }
                            changed = true;
                            continue;
                        }
                        next_valid.push(plan);
                    }
                    valid_plans = next_valid;
                    if !changed {
                        break;
                    }
                }
            }

            SyntaxPreflightResult {
                valid_plans,
                status: if errors.is_empty() { status } else { "failed" },
                errors,
                warnings: Vec::new(),
            }
        }
    }
}

pub(crate) fn retain_warnings_for_plans(
    warnings: Vec<SyntaxWarningEntry>,
    active_plans: &[PlannedWrite],
) -> Vec<SyntaxWarningEntry> {
    if warnings.is_empty() {
        return warnings;
    }
    let active_keys: HashSet<String> = active_plans
        .iter()
        .filter(|p| !p.is_delete() && !p.is_no_op)
        .map(plan_target_key)
        .collect();
    warnings
        .into_iter()
        .filter(|w| active_keys.contains(&w.target_key))
        .collect()
}
