//! Phase 0 argument parsing, option validation, and typed batch preparation.

#[cfg(test)]
pub(crate) use crate::commit::fs_ops::parse_outside_cwd_env_value;
use crate::commit::fs_ops::{
    anchor_workspace_boundary, collect_read_only_dir_boundaries, is_path_within_dir,
    resolve_and_validate_verify_cwd,
};
use crate::parse::batch_merge::merge_and_validate_entries;
use crate::parse::diagnostics::{
    TOP_LEVEL_EXTRA_ALLOWED, TOP_LEVEL_FOLDED_HINTS, TOP_LEVEL_KEYS, VERIFY_SPEC_FOLDED_HINTS,
    VERIFY_SPEC_KEYS, collect_unknown_key_errors,
};
use crate::parse::hunk_parse::parse_and_normalize_input_edits;
use crate::render::format::format_error_bullets_within_bytes;
use crate::types::{
    ApplyEditsRequest, EXAMPLE_APPLY_EDITS, FileEditInput, MAX_EDITS_PER_CALL, PreparedBatch,
    SyntaxCheckMode, VerifySpec,
};
use agyrs_core::args::with_validation_example;
use agyrs_core::budget::clamp_output_to_bytes;
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MCP_CALL_BUDGET_SEC, MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS,
    compute_max_verify_chars_upper,
};
use agyrs_core::paths::validate_existing_dir;
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const VALIDATION_FAILED_HEADING: &str = "Validation failed (0 files modified) [effects: none]:";

pub(crate) fn example_error_result(message: &str, max_bytes: usize) -> ToolOutput {
    clamp_output_to_bytes(
        ToolOutput::err(with_validation_example(message, EXAMPLE_APPLY_EDITS)),
        max_bytes,
    )
}

fn validation_example_err(detail: &str, max_bytes: usize) -> ToolOutput {
    example_error_result(
        &format!("{VALIDATION_FAILED_HEADING}\n- {detail}"),
        max_bytes,
    )
}

fn validation_plain_err(detail: &str, max_bytes: usize) -> ToolOutput {
    clamp_output_to_bytes(
        ToolOutput::err(format!("{VALIDATION_FAILED_HEADING}\n- {detail}")),
        max_bytes,
    )
}

pub(super) fn bool_or_default(value: Option<&Value>) -> Result<bool, &Value> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value.as_bool().ok_or(value),
    }
}

pub(crate) fn parse_bool_field(
    obj: &Map<String, Value>,
    key: &str,
    errors: &mut Vec<String>,
) -> bool {
    bool_or_default(obj.get(key)).unwrap_or_else(|_| {
        errors.push(format!("'{key}' must be a boolean"));
        false
    })
}

fn format_validation_errors_with_example(errors: &[String], max_bytes: usize) -> ToolOutput {
    let example_suffix = format!("\nExample: {EXAMPLE_APPLY_EDITS}");
    let body_budget = max_bytes.saturating_sub(example_suffix.len());
    let formatted =
        format_error_bullets_within_bytes(VALIDATION_FAILED_HEADING, errors, body_budget);
    example_error_result(&formatted, max_bytes)
}

pub(crate) fn parse_positive_u64(val: &Value, field: &str) -> Result<u64, String> {
    if let Value::Number(n) = val {
        if let Some(u) = n.as_u64()
            && u >= 1
        {
            return Ok(u);
        }
        if let Some(f) = n.as_f64()
            && f.is_finite()
            && f >= 1.0
            && f.fract() == 0.0
            && f <= u64::MAX as f64
        {
            return Ok(f as u64);
        }
    }
    Err(format!(
        "Invalid '{field}': {val} (must be an integer >= 1)"
    ))
}

fn parse_ms_in_range(val: &Value, field: &str, min_ms: u64) -> Result<u64, String> {
    let ms = parse_positive_u64(val, field)?;
    if !(min_ms..=MAX_VERIFY_TIMEOUT_MS).contains(&ms) {
        return Err(format!(
            "Invalid '{field}': {val} (must be an integer between {min_ms} and {MAX_VERIFY_TIMEOUT_MS} ms)"
        ));
    }
    Ok(ms)
}

fn parse_verify_timeout_ms_val(val: &Value, field: &str) -> Result<u64, String> {
    parse_ms_in_range(val, field, MIN_VERIFY_TIMEOUT_MS)
}

struct TopLevelOptions {
    dry_run: bool,
    plan_id: Option<String>,
    preview_format: bool,
    auto_mark: bool,
    best_effort: bool,
    show_diff: bool,
    format: bool,
    rollback_on_verify_fail: bool,
    strict_rev: bool,
    syntax_check: SyntaxCheckMode,
    verify_foreground_wait_ms: Option<u64>,
    verify_timeout_ms: Option<u64>,
    max_verify_chars: Option<usize>,
    session_id: Option<String>,
}

fn parse_opt_session_id(obj: &Map<String, Value>, errors: &mut Vec<String>) -> Option<String> {
    match obj.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() && !s.chars().any(char::is_control) => {
            Some(s.trim().to_owned())
        }
        Some(_) => {
            errors.push(
                "'session_id' must be a non-empty string without control characters".to_string(),
            );
            None
        }
    }
}

fn validate_top_level_options(
    obj: &Map<String, Value>,
    max_bytes: usize,
) -> Result<TopLevelOptions, ToolOutput> {
    let mut errors = Vec::new();
    let dry_run = parse_bool_field(obj, "dry_run", &mut errors);
    let preview_format = parse_bool_field(obj, "preview_format", &mut errors);
    let auto_mark = parse_bool_field(obj, "auto_mark", &mut errors);
    let plan_id = match obj.get("plan_id") {
        None => None,
        Some(Value::String(id)) if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(id.to_ascii_lowercase())
        }
        _ => {
            errors.push("'plan_id' requires the 64-hex identifier from an atomic dry_run".into());
            None
        }
    };
    let best_effort = parse_bool_field(obj, "best_effort", &mut errors);
    let show_diff = parse_bool_field(obj, "show_diff", &mut errors);
    let format = parse_bool_field(obj, "format", &mut errors);
    let rollback_on_verify_fail = parse_bool_field(obj, "rollback_on_verify_fail", &mut errors);
    let strict_rev = parse_bool_field(obj, "strict_rev", &mut errors);
    let session_id = parse_opt_session_id(obj, &mut errors);
    let syntax_check = match obj.get("syntax_check") {
        None | Some(Value::Null) => SyntaxCheckMode::Warn,
        Some(Value::Bool(true)) => SyntaxCheckMode::Warn,
        Some(Value::Bool(false)) => SyntaxCheckMode::Off,
        Some(Value::String(s)) => s.parse::<SyntaxCheckMode>().unwrap_or_else(|()| {
            errors.push(format!(
                "Invalid 'syntax_check' value \"{s}\": expected \"off\", \"warn\", or \"strict\""
            ));
            SyntaxCheckMode::Warn
        }),
        Some(other) => {
            errors.push(format!(
                "Invalid 'syntax_check' value {other}: expected \"off\", \"warn\", or \"strict\""
            ));
            SyntaxCheckMode::Warn
        }
    };
    let verify_foreground_wait_ms = match obj.get("verify_foreground_wait_ms") {
        None | Some(Value::Null) => None,
        Some(v) => match parse_ms_in_range(v, "verify_foreground_wait_ms", 1) {
            Ok(ms) => Some(ms),
            Err(err) => {
                errors.push(err);
                None
            }
        },
    };
    if rollback_on_verify_fail && verify_foreground_wait_ms.is_some() {
        errors.push(
            "'verify_foreground_wait_ms' cannot be combined with 'rollback_on_verify_fail: true' (rollback requires synchronous verification)."
                .to_string(),
        );
    }
    let verify_timeout_ms = match obj.get("verify_timeout_ms") {
        None | Some(Value::Null) => None,
        Some(v) => match parse_verify_timeout_ms_val(v, "verify_timeout_ms") {
            Ok(ms) => Some(ms),
            Err(err) => {
                errors.push(err);
                None
            }
        },
    };
    let verify_chars_upper = compute_max_verify_chars_upper(max_bytes);
    let verify_chars_min = MIN_VERIFY_MAX_CHARS.min(verify_chars_upper);
    let max_verify_chars = match obj.get("max_verify_chars") {
        None | Some(Value::Null) => None,
        Some(v) => match parse_positive_u64(v, "max_verify_chars") {
            Ok(raw) => Some(
                usize::try_from(raw)
                    .unwrap_or(usize::MAX)
                    .clamp(verify_chars_min, verify_chars_upper),
            ),
            Err(err) => {
                errors.push(err);
                None
            }
        },
    };
    if !errors.is_empty() {
        return Err(validation_example_err(&errors.join("\n- "), max_bytes));
    }
    Ok(TopLevelOptions {
        dry_run,
        plan_id,
        preview_format,
        auto_mark,
        best_effort,
        show_diff,
        format,
        rollback_on_verify_fail,
        strict_rev,
        syntax_check,
        verify_foreground_wait_ms,
        verify_timeout_ms,
        max_verify_chars,
        session_id,
    })
}

fn parse_opt_non_empty_cwd(
    map: &Map<String, Value>,
    key: &str,
    label: &str,
    max_bytes: usize,
) -> Result<Option<String>, ToolOutput> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        Some(Value::String(_)) => Err(validation_example_err(
            &format!(
                "'{label}' must be a non-empty string (omit or pass null to use workspace cwd)."
            ),
            max_bytes,
        )),
        Some(_) => Err(validation_example_err(
            &format!("'{label}' must be a non-empty string."),
            max_bytes,
        )),
    }
}

fn parse_verify_spec_json(
    obj: &Map<String, Value>,
    foreground_wait_ms: Option<u64>,
    max_bytes: usize,
) -> Result<Option<VerifySpec>, ToolOutput> {
    let top_verify_cwd = parse_opt_non_empty_cwd(obj, "verify_cwd", "verify_cwd", max_bytes)?;
    let record = match obj.get("verify_record") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(record)) => *record,
        _ => {
            return Err(validation_example_err(
                "'verify_record' must be a boolean.",
                max_bytes,
            ));
        }
    };
    let shell = match obj.get("verify_shell") {
        None | Some(Value::Null) => None,
        Some(v) => Some(match v.as_str() {
            Some("bash") => crate::VerifyShell::Bash,
            Some("pwsh") => crate::VerifyShell::Pwsh,
            Some("python") => crate::VerifyShell::Python,
            _ => {
                return Err(validation_example_err(
                    "'verify_shell' must be bash, pwsh, or python.",
                    max_bytes,
                ));
            }
        }),
    };
    let parsed = match obj.get("verify") {
        None | Some(Value::Null) if shell.is_some() || foreground_wait_ms.is_some() || record => {
            return Err(validation_example_err(
                "Verification options require a verify command.",
                max_bytes,
            ));
        }
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => {
            return Err(validation_example_err(
                "'verify' must be a non-empty command string (omit or pass null to skip).",
                max_bytes,
            ));
        }
        Some(Value::String(s)) => Some(VerifySpec {
            record,
            shell,
            foreground_wait_ms,
            command: s.clone(),
            cwd: None,
            timeout_ms: None,
        }),
        Some(Value::Object(map)) => {
            let unknown = collect_unknown_key_errors(
                map,
                VERIFY_SPEC_KEYS,
                &[],
                VERIFY_SPEC_FOLDED_HINTS,
                "verify.",
            );
            if !unknown.is_empty() {
                return Err(format_validation_errors_with_example(&unknown, max_bytes));
            }
            let cmd = match map.get("command") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                _ => {
                    return Err(validation_example_err(
                        "'verify.command' must be a non-empty string.",
                        max_bytes,
                    ));
                }
            };
            let cwd = parse_opt_non_empty_cwd(map, "cwd", "verify.cwd", max_bytes)?;
            let timeout_ms = match map.get("timeout_ms") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    parse_verify_timeout_ms_val(v, "verify.timeout_ms")
                        .map_err(|err| validation_example_err(&err, max_bytes))?,
                ),
            };
            Some(VerifySpec {
                record,
                shell,
                foreground_wait_ms,
                command: cmd,
                cwd,
                timeout_ms,
            })
        }
        Some(_) => {
            return Err(validation_example_err(
                "'verify' must be a command string (set 'verify_cwd' / 'verify_timeout_ms' at top level).",
                max_bytes,
            ));
        }
    };

    match (parsed, top_verify_cwd) {
        (None, Some(_)) => Err(validation_example_err(
            "'verify_cwd' requires 'verify'.",
            max_bytes,
        )),
        (Some(mut spec), Some(top_cwd)) => {
            if let Some(ref nested_cwd) = spec.cwd {
                if nested_cwd != &top_cwd {
                    return Err(validation_example_err(
                        "Conflicting 'verify_cwd' and 'verify.cwd' values (omit legacy 'verify.cwd' or pass matching paths).",
                        max_bytes,
                    ));
                }
            } else {
                spec.cwd = Some(top_cwd);
            }
            Ok(Some(spec))
        }
        (spec, None) => Ok(spec),
    }
}

fn validate_verify_timeout_conflict(
    top_timeout: Option<u64>,
    nested_timeout: Option<u64>,
    max_bytes: usize,
) -> Result<(), ToolOutput> {
    if let (Some(top), Some(nested)) = (top_timeout, nested_timeout)
        && top != nested
    {
        return Err(validation_example_err(
            "Conflicting 'verify_timeout_ms' and 'verify.timeout_ms' values (omit legacy 'verify.timeout_ms' or pass matching ms).",
            max_bytes,
        ));
    }
    Ok(())
}

fn validate_verify_consistency(
    verify: Option<&VerifySpec>,
    rollback_on_verify_fail: bool,
    verify_timeout_ms: Option<u64>,
    max_verify_chars: Option<usize>,
    max_bytes: usize,
) -> Result<(), ToolOutput> {
    if let Some(spec) = verify {
        // Reject incompatible options before checking host handoff support.
        if spec.record && spec.foreground_wait_ms.is_some() {
            return Err(validation_example_err(
                "verify_record requires synchronous verification. Omit verify_foreground_wait_ms.",
                max_bytes,
            ));
        }
        return Ok(());
    }
    let mut orphaned = Vec::new();
    if rollback_on_verify_fail {
        orphaned.push("'rollback_on_verify_fail: true'");
    }
    if verify_timeout_ms.is_some() {
        orphaned.push("'verify_timeout_ms'");
    }
    if max_verify_chars.is_some() {
        orphaned.push("'max_verify_chars'");
    }
    let detail = match orphaned.as_slice() {
        [] => return Ok(()),
        [single] => format!("{single} requires 'verify'."),
        many => format!("{} require 'verify'.", many.join(", ")),
    };
    Err(validation_example_err(&detail, max_bytes))
}

/// Parses untyped JSON arguments into a strongly-typed [`ApplyEditsRequest`], detecting
/// host serialization corruption and hunk alias conflicts while preserving exact diagnostics.
pub fn parse_apply_edits_from_json(
    args: &Value,
    max_bytes: usize,
) -> Result<ApplyEditsRequest, ToolOutput> {
    let Some(obj) = args.as_object() else {
        return Err(example_error_result(
            "Error: arguments must be a JSON object with an 'edits' array.",
            max_bytes,
        ));
    };

    if obj.get("lsp_check") == Some(&Value::Bool(true)) {
        return Err(validation_example_err(
            "'lsp_check' unavailable: no isolated in-memory LSP session. Use dry_run with syntax_check: \"strict\" for a syntax-only preview.",
            max_bytes,
        ));
    }
    let unknown_top = collect_unknown_key_errors(
        obj,
        TOP_LEVEL_KEYS,
        TOP_LEVEL_EXTRA_ALLOWED,
        TOP_LEVEL_FOLDED_HINTS,
        "",
    );
    if !unknown_top.is_empty() {
        return Err(format_validation_errors_with_example(
            &unknown_top,
            max_bytes,
        ));
    }

    let opts = validate_top_level_options(obj, max_bytes)?;
    // An IPC client can forward just the digest. Local execution still requires edits.
    let parsed_edits = if opts.plan_id.is_some() && !obj.contains_key("edits") {
        Vec::new()
    } else {
        parse_and_normalize_input_edits(obj.get("edits"), max_bytes)?
    };
    let verify = parse_verify_spec_json(obj, opts.verify_foreground_wait_ms, max_bytes)?;
    validate_verify_consistency(
        verify.as_ref(),
        opts.rollback_on_verify_fail,
        opts.verify_timeout_ms,
        opts.max_verify_chars,
        max_bytes,
    )?;
    validate_verify_timeout_conflict(
        opts.verify_timeout_ms,
        verify.as_ref().and_then(|v| v.timeout_ms),
        max_bytes,
    )?;

    let mut entry_validation_errors = Vec::new();
    let mut edits = Vec::with_capacity(parsed_edits.len());
    for (i, entry) in parsed_edits.into_iter().enumerate() {
        let Some(raw_path) = entry.path else {
            entry_validation_errors.push(format!("edits[{i}]: 'path' must be a non-empty string"));
            entry_validation_errors.extend(
                entry
                    .entry_errors
                    .into_iter()
                    .map(|e| format!("edits[{i}] {e}")),
            );
            continue;
        };
        if !entry.entry_errors.is_empty() {
            for err in entry.entry_errors {
                let sep = if err.starts_with("hunk #") { " " } else { ": " };
                entry_validation_errors.push(format!("{raw_path}{sep}{err}"));
            }
            continue;
        }
        edits.push(FileEditInput {
            path: raw_path,
            expected_rev: entry.expected_rev,
            ast: entry.ast,
            patch: entry.patch,
            ignore_indentation: entry.ignore_indentation,
            hunks: entry.hunks,
            create: entry.create,
            overwrite: entry.overwrite,
            allow_truncation: entry.allow_truncation,
            delete: entry.delete,
            rename_to: entry.rename_to,
            replace_symbol: entry.replace_symbol,
            insert_symbol: entry.insert_symbol,
            symbol_edits: entry.symbol_edits,
        });
    }
    if !entry_validation_errors.is_empty() {
        return Err(format_validation_errors_with_example(
            &entry_validation_errors,
            max_bytes,
        ));
    }

    let mut request = ApplyEditsRequest {
        edits,
        dry_run: opts.dry_run,
        plan_id: opts.plan_id,
        preview_format: opts.preview_format,
        auto_mark: opts.auto_mark,
        best_effort: opts.best_effort,
        show_diff: opts.show_diff,
        format: opts.format,
        syntax_check: opts.syntax_check,
        rollback_on_verify_fail: opts.rollback_on_verify_fail,
        strict_rev: opts.strict_rev,
        verify,
        verify_timeout_ms: opts.verify_timeout_ms,
        max_verify_chars: opts.max_verify_chars,
        session_id: opts.session_id,
    };
    enforce_ast_policy(&mut request, Some(obj), max_bytes)?;
    Ok(request)
}

fn enforce_ast_policy(
    request: &mut ApplyEditsRequest,
    raw: Option<&Map<String, Value>>,
    max_bytes: usize,
) -> Result<(), ToolOutput> {
    let mut has_ast = false;
    for entry in request.edits.iter().filter(|entry| entry.ast.is_some()) {
        has_ast = true;
        if entry.expected_rev.is_none() {
            return Err(validation_example_err(
                &format!("{}: 'ast' requires 'expected_rev'.", entry.path),
                max_bytes,
            ));
        }
        if entry.create.is_some()
            || entry.delete
            || entry.patch.is_some()
            || entry.rename_to.is_some()
        {
            return Err(validation_example_err(
                "'ast' cannot be combined with 'create', 'delete', 'patch', or 'rename_to'.",
                max_bytes,
            ));
        }
    }
    if !has_ast {
        return Ok(());
    }
    if request.best_effort {
        return Err(validation_example_err(
            "'ast' requires an atomic batch without best_effort.",
            max_bytes,
        ));
    }
    if let Some(obj) = raw
        && (obj.get("strict_rev") == Some(&Value::Bool(false))
            || (obj
                .get("syntax_check")
                .is_some_and(|value| !value.is_null())
                && request.syntax_check != SyntaxCheckMode::Strict))
    {
        return Err(validation_example_err(
            "'ast' requires strict_rev: true and syntax_check: \"strict\" (both implicit).",
            max_bytes,
        ));
    }
    request.syntax_check = SyntaxCheckMode::Strict;
    request.strict_rev = true;
    request.show_diff |= request.dry_run;
    Ok(())
}

pub(crate) fn prepare_request_batch(
    mut request: ApplyEditsRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
    services: crate::EditServices<'_>,
) -> Result<PreparedBatch, ToolOutput> {
    let max_bytes = config.inline_max_bytes;

    enforce_ast_policy(&mut request, None, max_bytes)?;

    if request.plan_id.is_some() && (request.dry_run || request.best_effort) {
        return Err(validation_plain_err(
            "'plan_id' requires an atomic commit after dry_run.",
            max_bytes,
        ));
    }
    if request.preview_format && !(request.dry_run && request.format) {
        return Err(validation_plain_err(
            "'preview_format' requires dry_run and format.",
            max_bytes,
        ));
    }

    if request.edits.is_empty() {
        if request.plan_id.is_some() {
            return Err(validation_plain_err(
                crate::preview_cache::CACHE_MISS,
                max_bytes,
            ));
        }
        return Err(example_error_result(
            "Error: 'edits' must be a non-empty array of file edit objects.",
            max_bytes,
        ));
    }
    if request.edits.len() > MAX_EDITS_PER_CALL {
        return Err(clamp_output_to_bytes(
            ToolOutput::err(format!(
                "Error: 'edits' supports at most {MAX_EDITS_PER_CALL} file entries per call."
            )),
            max_bytes,
        ));
    }
    let session_id = match request.session_id {
        None => None,
        Some(ref sid) if !sid.trim().is_empty() && !sid.chars().any(char::is_control) => {
            Some(sid.trim().to_owned())
        }
        Some(_) => {
            return Err(validation_example_err(
                "'session_id' must be a non-empty string without control characters.",
                max_bytes,
            ));
        }
    };
    if let Err(err) = validate_existing_dir(base_cwd, "cwd") {
        return Err(clamp_output_to_bytes(ToolOutput::err(err), max_bytes));
    }
    let (norm_base, canon_base) = anchor_workspace_boundary(base_cwd);
    let writable_roots = crate::commit::fs_ops::collect_writable_roots(
        (&norm_base, &canon_base),
        services.extra_writable_dirs,
    )
    .map_err(|err| validation_plain_err(&err, max_bytes))?;
    let mut read_only_dirs =
        collect_read_only_dir_boundaries(&norm_base, services.extra_read_only_dirs);
    let nested_roots = nested_roots(services, &canon_base);
    for root in &nested_roots {
        for boundary in collect_read_only_dir_boundaries(root, services.extra_read_only_dirs) {
            if !read_only_dirs.contains(&boundary) {
                read_only_dirs.push(boundary);
            }
        }
    }

    if let Some(ref v) = request.verify {
        if v.command.trim().is_empty() {
            return Err(validation_example_err(
                "'verify' must be a non-empty command string (omit or pass null to skip).",
                max_bytes,
            ));
        }
        if let Some(ref raw_cwd) = v.cwd
            && raw_cwd.trim().is_empty()
        {
            return Err(validation_example_err(
                "'verify_cwd' must be a non-empty string (omit or pass null to use workspace cwd).",
                max_bytes,
            ));
        }
        if !request.dry_run
            && let Some(ref raw_cwd) = v.cwd
        {
            resolve_and_validate_verify_cwd(
                raw_cwd,
                &norm_base,
                (!allow_outside_cwd).then_some(writable_roots.as_slice()),
                &read_only_dirs,
            )
            .map_err(|err| validation_plain_err(&err, max_bytes))?;
        }
    }

    for (bad_val, field) in [
        (request.verify_timeout_ms, "verify_timeout_ms"),
        (
            request.verify.as_ref().and_then(|v| v.timeout_ms),
            "verify.timeout_ms",
        ),
    ] {
        if let Some(ms) = bad_val
            && !(MIN_VERIFY_TIMEOUT_MS..=MAX_VERIFY_TIMEOUT_MS).contains(&ms)
        {
            return Err(validation_example_err(
                &format!(
                    "Invalid '{field}': {ms} (must be an integer between {MIN_VERIFY_TIMEOUT_MS} and {MAX_VERIFY_TIMEOUT_MS} ms)"
                ),
                max_bytes,
            ));
        }
    }
    if let Some(ms) = request.verify.as_ref().and_then(|v| v.foreground_wait_ms) {
        if !(1..=MAX_VERIFY_TIMEOUT_MS).contains(&ms) {
            return Err(validation_example_err(
                &format!(
                    "Invalid 'verify_foreground_wait_ms': {ms} (must be an integer between 1 and {MAX_VERIFY_TIMEOUT_MS} ms)"
                ),
                max_bytes,
            ));
        }
        if request.rollback_on_verify_fail {
            return Err(validation_example_err(
                "'verify_foreground_wait_ms' cannot be combined with 'rollback_on_verify_fail: true' (rollback requires synchronous verification).",
                max_bytes,
            ));
        }
    }
    if request.max_verify_chars == Some(0) {
        return Err(validation_example_err(
            "Invalid 'max_verify_chars': 0 (must be an integer >= 1)",
            max_bytes,
        ));
    }

    validate_verify_consistency(
        request.verify.as_ref(),
        request.rollback_on_verify_fail,
        request.verify_timeout_ms,
        request.max_verify_chars,
        max_bytes,
    )?;
    validate_verify_timeout_conflict(
        request.verify_timeout_ms,
        request.verify.as_ref().and_then(|v| v.timeout_ms),
        max_bytes,
    )?;
    let effective_call_budget = if config.call_timeout_secs > 0 {
        config.call_timeout_secs
    } else {
        MCP_CALL_BUDGET_SEC
    };
    let call_budget_ms = effective_call_budget.saturating_mul(1_000);
    let verify_timeout_ms = request
        .verify
        .as_ref()
        .and_then(|v| v.timeout_ms)
        .or(request.verify_timeout_ms)
        .unwrap_or(DEFAULT_VERIFY_TIMEOUT_MS)
        .clamp(
            MIN_VERIFY_TIMEOUT_MS,
            call_budget_ms.max(MIN_VERIFY_TIMEOUT_MS),
        );
    let verify_chars_upper = compute_max_verify_chars_upper(max_bytes);
    let max_verify_chars = request
        .max_verify_chars
        .unwrap_or(DEFAULT_VERIFY_MAX_CHARS)
        .clamp(
            MIN_VERIFY_MAX_CHARS.min(verify_chars_upper),
            verify_chars_upper,
        );

    let (all_entries, errors) = merge_and_validate_entries(
        request.edits,
        &norm_base,
        (!allow_outside_cwd).then_some(writable_roots.as_slice()),
        &read_only_dirs,
    );
    if !errors.is_empty() {
        return Err(format_validation_errors_with_example(&errors, max_bytes));
    }

    // A cross-root rename or mixed batch must still be one atomic transaction.
    let checkpoint_root = nested_roots
        .into_iter()
        .filter(|root| {
            all_entries.iter().all(|entry| {
                is_path_within_dir(&entry.write_target_path, root)
                    && entry
                        .rename_target_path
                        .as_ref()
                        .is_none_or(|path| is_path_within_dir(path, root))
            })
        })
        .max_by_key(|root| root.components().count())
        .unwrap_or_else(|| canon_base.clone());

    Ok(PreparedBatch {
        dry_run: request.dry_run,
        best_effort: request.best_effort,
        show_diff: request.show_diff,
        format: request.format,
        syntax_check: request.syntax_check,
        rollback_on_verify_fail: request.rollback_on_verify_fail,
        strict_rev: request.strict_rev,
        verify: request.verify,
        verify_timeout_ms,
        max_verify_chars,
        session_id,
        writable_roots,
        norm_base,
        canon_base,
        checkpoint_root,
        read_only_dirs,
        all_entries,
    })
}

fn nested_roots(services: crate::EditServices<'_>, base: &Path) -> Vec<PathBuf> {
    let mut roots = services
        .sessions
        .map(|s| s.registered_roots())
        .unwrap_or_default();
    roots.extend(
        services
            .checkpoint_roots
            .iter()
            .map(|root| anchor_workspace_boundary(root).1),
    );
    roots.retain(|root| {
        root.components().count() > base.components().count() && is_path_within_dir(root, base)
    });
    roots.sort_unstable();
    roots.dedup();
    roots
}

#[cfg(test)]
pub(crate) fn prepare_batch_entries(
    args: &Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
) -> Result<PreparedBatch, ToolOutput> {
    prepare_batch_entries_with_outside_cwd(args, base_cwd, config, false)
}

#[cfg(test)]
pub(crate) fn prepare_batch_entries_with_outside_cwd(
    args: &Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    allow_outside_cwd: bool,
) -> Result<PreparedBatch, ToolOutput> {
    let request = parse_apply_edits_from_json(args, config.inline_max_bytes)?;
    prepare_request_batch(
        request,
        base_cwd,
        config,
        allow_outside_cwd,
        Default::default(),
    )
}
