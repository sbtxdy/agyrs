//! Read-only preview for Codex native patches. The caller scan consumes only the proposed texts.
mod joint;
mod overlay;
mod parse;
mod tests_impact;

use super::callers::{CallerScanResult, CallerSource, ScanMode, scan};
use super::{
    DiffImpactRenderInput, DiffImpactRequest, FileDiffStatus, FileVersionPair,
    MAX_CALLERS_PER_SYMBOL, MIN_CALLERS_PER_SYMBOL, ParsedFileDiff, analyze_file_symbols,
    collect_caller_targets, format_diff_impact_output, parse_diff_impact_from_json,
};
use crate::workspace_io::{
    DualBudget, Report, compute_analyze_budget, parse_max_chars, validate_checked_cwd,
};
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, enforce_char_and_byte_budget,
    slice_prefix_for_json_budget,
};
use agyrs_core::continuation;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::is_code_file_for_callers;
use agyrs_core::limits::MIN_INLINE_MAX_BYTES;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::rev::content_rev;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

fn is_config(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.ends_with(".json")
        || name.ends_with(".jsonc")
        || matches!(
            name.as_str(),
            "cargo.toml"
                | "go.mod"
                | "go.work"
                | "pnpm-workspace.yaml"
                | "pyproject.toml"
                | "setup.py"
                | "setup.cfg"
                | ".gitignore"
                | ".ignore"
        )
}

fn check_syntax(
    root: &Path,
    pair: &FileVersionPair,
    analyzer: &dyn AstAnalyzer,
    notes: &mut Report,
    missing_grammars: &mut BTreeSet<&'static str>,
) {
    for (side, rel, source) in [
        ("before", &pair.diff.old_path, &pair.old_text),
        ("after", &pair.diff.new_path, &pair.new_text),
    ] {
        let Some(text) = source else { continue };
        let path = root.join(rel);
        if !analyzer.is_supported_path(&path) {
            notes.coverage.scan_gap("unsupported_ast");
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, &path) {
                missing_grammars.insert(name);
            }
            continue;
        }
        let syntax = analyzer.check_syntax(&path, text);
        if let Some(issue) = syntax.issues.first() {
            notes.coverage.scan_gap("syntax_error");
            let _ = writeln!(
                notes.text,
                "[partial] Syntax error {side} {rel}:{}:{} ({})",
                issue.line, issue.column, issue.kind
            );
        } else if !syntax.supported {
            notes.coverage.scan_gap("syntax_unavailable");
            let _ = writeln!(
                notes.text,
                "[partial] Syntax check unavailable {side} {rel}"
            );
        }
    }
}

const VERSION_HEADER: &str = "\n\nSource versions";

// Reserve complete path/revision pairs before rendering optional details. A
// truncated hash is not a usable version, even when only the byte cap is tight.
fn source_versions(rows: &[String], budget: DualBudget) -> Report {
    if rows.is_empty() {
        return Report::complete("");
    }
    let mut text = rows.concat();
    if budget.fits(&text) {
        if budget.sub(&text).fits(VERSION_HEADER) {
            text.insert_str(0, VERSION_HEADER);
        }
        return Report::complete(text);
    }

    let mut report = Report::complete("\n\n[partial]");
    let heading = report.text.len();
    report.coverage.omit("source_versions_omitted");
    report.coverage.omit("output_budget");
    for row in rows {
        if budget.sub(&report.text).fits(row) {
            report.text.push_str(row);
        }
    }
    if budget.sub(&report.text).fits(" Source versions") {
        report.text.insert_str(heading, " Source versions");
    }
    Report::bounded(report.text, budget, report.coverage)
}

fn fit_preview(
    mut body: Report,
    rows: &[String],
    mut versions: Report,
    mut budget: DualBudget,
) -> Report {
    let inline = budget.bytes;
    loop {
        body.coverage.merge(&versions.coverage);
        body = Report::bounded(body.text, budget.sub(&versions.text), body.coverage);
        // Smaller in-process budgets limit plain text only. MCP hosts always
        // reserve the envelope, coverage metadata and JSON escapes as well.
        if inline >= MIN_INLINE_MAX_BYTES {
            let json_bytes = inline
                .saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES)
                .saturating_sub(continuation::overhead(&body.coverage.metadata()));
            // Measure rows before the optional heading and impact details.
            // Each overflow strictly reduces the raw cap, even if adding an
            // omission reason changes the metadata on the next pass.
            let (rows_first, heading) = versions
                .text
                .strip_prefix(VERSION_HEADER)
                .map_or((versions.text.as_str(), ""), |s| (s, VERSION_HEADER));
            let priority = [rows_first, heading, &body.text].concat();
            let bytes = slice_prefix_for_json_budget(&priority, json_bytes).len();
            if bytes < priority.len() {
                budget.bytes = bytes;
                body.coverage.omit("output_budget");
                versions = source_versions(rows, budget);
                continue;
            }
        }
        body.text.push_str(&versions.text);
        return body;
    }
}

fn preview(
    root: &Path,
    patch: &str,
    request: DiffImpactRequest,
    analyzer: &dyn AstAnalyzer,
    deadline: Instant,
    budget: DualBudget,
) -> Result<Report, String> {
    let overlay::Overlay { pairs, owners } = overlay::apply(root, patch, analyzer, deadline)?;
    let mut notes = Report::complete("");
    let mut missing_grammars = BTreeSet::new();
    let mut revisions = Vec::new();
    let mut summaries = Vec::new();
    for pair in &pairs {
        if Instant::now() >= deadline {
            return Err("preview deadline exceeded during symbol extraction".into());
        }
        if let Some(source) = &pair.old_text {
            let rev = content_rev(&normalize_crlf_cow(source));
            revisions.push(format!("\n- {} rev={rev}", pair.diff.old_path));
        }
        check_syntax(root, pair, analyzer, &mut notes, &mut missing_grammars);
        summaries.push(analyze_file_symbols(pair, root, analyzer));
    }
    let versions = source_versions(&revisions, budget);
    let remaining = budget.sub(&versions.text);
    let targets = collect_caller_targets(if request.with_callers {
        &summaries
    } else {
        &[]
    });
    let need_callers = !targets.targets.is_empty();
    let mut joint = joint::Analysis::new(&pairs, &owners, &summaries, &targets.targets);
    let check_paths = request.with_callers && joint.needs_imports();
    let mut snapshot = if request.with_tests || need_callers || check_paths {
        overlay::snapshot(root, &pairs, analyzer, deadline)
    } else {
        overlay::Snapshot::default()
    };
    missing_grammars.extend(snapshot.missing_grammars.iter().copied());
    for name in &missing_grammars {
        notes.coverage.scan_gap("missing_grammar");
        let _ = writeln!(
            notes.text,
            "[partial] {}",
            agyrs_core::lang::grammar_unavailable(name)
        );
    }
    let tests = if request.with_tests {
        tests_impact::suggest(
            root,
            &pairs,
            &snapshot,
            notes.coverage.scan_complete(),
            analyzer,
            deadline,
            DualBudget::new(remaining.chars / 3, remaining.bytes / 3),
        )
    } else {
        Report::complete("")
    };
    if joint.enabled() && (need_callers || check_paths) {
        joint.inspect_js(&mut snapshot, analyzer, deadline, &mut notes)?;
    }
    let scan = if need_callers {
        snapshot.files.retain(|(rel, _)| {
            is_code_file_for_callers(Path::new(rel)) && analyzer.is_supported_path(Path::new(rel))
        });
        let observe_hits = joint.needs_observer();
        let mut observe = |index, hit: &super::callers::CallerHit| joint.observe(index, hit);
        scan(
            root,
            &targets.targets,
            request
                .max_callers_per_symbol
                .clamp(MIN_CALLERS_PER_SYMBOL, MAX_CALLERS_PER_SYMBOL),
            analyzer,
            CallerSource::Snapshot {
                files: std::mem::take(&mut snapshot.files),
                partial: snapshot.partial,
            },
            deadline,
            if observe_hits {
                ScanMode::Joint(&mut observe)
            } else {
                ScanMode::Impact
            },
        )
    } else {
        CallerScanResult::default()
    };
    joint.render(
        &mut notes,
        scan.truncated || (check_paths && snapshot.partial),
    );
    overlay::validate_sources(root, &pairs, &snapshot, deadline)?;
    // Replacing "Diff" with "Patch" below adds one ASCII character.
    let main = remaining.sub(&notes.text).sub(&tests.text).sub(" ");
    let mut report = format_diff_impact_output(&DiffImpactRenderInput {
        scope_label: "read-only patch preview",
        summaries: &summaries,
        caller_reports: &scan.reports,
        with_callers: request.with_callers,
        caller_scan_truncated: scan.truncated,
        skipped_caller_symbols: &targets.skipped_symbols,
        noise_skipped_symbols: &targets.noise_skipped_symbols,
        diff_truncated: false,
        untracked_files: &[],
        untracked_incomplete_reason: None,
        max_chars: main.chars,
        max_bytes: main.bytes,
    });
    report.coverage.merge(&notes.coverage);
    report.coverage.merge(&tests.coverage);
    report.text = report.text.replacen("Diff Impact", "Patch Impact", 1);
    report.text.insert_str(0, &notes.text);
    report.text.push_str(&tests.text);
    Ok(fit_preview(report, &revisions, versions, budget))
}

pub(crate) async fn run(
    mut args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let patch = args.as_object_mut().and_then(|m| m.remove("patch"));
    // Even a malformed option must respect the caller's output ceiling.
    let requested = parse_max_chars(args.get("max_chars")).ok().flatten();
    let (budget, deadline) = compute_analyze_budget(&config, requested);
    let error = |message: &str| {
        ToolOutput::err(enforce_char_and_byte_budget(
            message,
            budget.chars,
            budget.bytes,
        ))
    };
    let Some(Value::String(patch)) = patch else {
        return error("patch_impact requires 'patch' containing a Codex *** Begin Patch block");
    };
    let request = match parse_diff_impact_from_json(&args) {
        Ok(request) => request,
        Err(err) => return error(&err.text),
    };
    let root = match validate_checked_cwd(base_cwd) {
        Ok(root) => root,
        Err(err) => return error(&err.text),
    };
    match spawn_rayon(move || preview(&root, &patch, request, analyzer.as_ref(), deadline, budget))
        .await
    {
        Some(Ok(report)) => report.into_output(),
        Some(Err(message)) => error(&format!("patch_impact: {message}")),
        None => error("Internal error: patch_impact worker panicked."),
    }
}
