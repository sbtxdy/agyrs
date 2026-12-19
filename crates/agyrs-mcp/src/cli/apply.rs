//! `agyrs apply` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CLI_JSON_STDIN_CAP, CLI_MAX_BYTES_CEILING, CliOutcome, CommonCliFlags,
    extract_json_positive_usize, parse_inline_bool_flag, read_bounded_stdin, resolve_cli_cwd,
    split_flag, take_enum_flag, take_int_flag, take_value, try_forward_cli_ipc_in_dir,
    unknown_option_error,
};
use crate::edit_services::EditServices;
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::limits::{MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS};
use agyrs_edits::{ApplyEditsRequest, SyntaxCheckMode, parse_apply_edits_from_json};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Map, Value, json};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Instant;

struct PreparedApplyCli {
    request: ApplyEditsRequest,
    ipc_payload: Map<String, Value>,
    base_cwd: PathBuf,
    runtime_cfg: ToolRuntimeConfig,
    read_only_dirs: Vec<PathBuf>,
    writable_dirs: Vec<PathBuf>,
    no_ipc: bool,
}

enum PrepareApplyOutcome {
    Ready(Box<PreparedApplyCli>),
    Immediate(CliOutcome),
}

async fn load_apply_input(
    common: &CommonCliFlags,
    inline_edit: Map<String, Value>,
    json_b64: Option<String>,
    has_plan_id: bool,
    stdin_override: Option<&str>,
) -> Result<(Map<String, Value>, Option<String>), CliOutcome> {
    let modes = [
        common.json_file.is_some(),
        common.json_stdin,
        json_b64.is_some(),
        !inline_edit.is_empty(),
    ];
    let explicit_inputs = modes.iter().filter(|&&used| used).count();
    if explicit_inputs > 1 {
        return Err(CliOutcome::usage_err(
            "Error: choose one input: --json-file, --json-stdin, --json-b64, or --path with --target and --replacement.",
        ));
    }
    if !inline_edit.is_empty() {
        if inline_edit.len() != 3 {
            return Err(CliOutcome::usage_err(
                "Error: a literal edit requires --path, --target and --replacement (which may be empty).",
            ));
        }
        let mut payload = Map::new();
        payload.insert(
            "edits".into(),
            Value::Array(vec![Value::Object(inline_edit)]),
        );
        return Ok((payload, None));
    }
    let buffer;
    let input = if let Some(encoded) = json_b64 {
        if encoded.len() > CLI_JSON_STDIN_CAP.div_ceil(3) * 4 {
            return Err(CliOutcome::usage_err(
                "Error: --json-b64 exceeds the JSON input size limit.",
            ));
        }
        let bytes = BASE64
            .decode(encoded)
            .map_err(|e| CliOutcome::usage_err(format!("Error: invalid --json-b64: {e}")))?;
        if bytes.len() > CLI_JSON_STDIN_CAP {
            return Err(CliOutcome::usage_err(
                "Error: --json-b64 exceeds the JSON input size limit.",
            ));
        }
        buffer = String::from_utf8(bytes).map_err(|e| {
            CliOutcome::usage_err(format!("Error: --json-b64 is not valid UTF-8: {e}"))
        })?;
        Some(buffer.as_str())
    } else if has_plan_id && explicit_inputs == 0 {
        // A pipe may carry dry_run or a different edit. Only a terminal or zero bytes
        // allow replay without JSON. Explicit --json-stdin always requires a payload.
        let input = match stdin_override {
            Some(raw) => raw,
            None if std::io::stdin().is_terminal() => "",
            None => {
                buffer = read_bounded_stdin().await?;
                buffer.as_str()
            }
        };
        if input.is_empty() {
            return Ok((Map::new(), None));
        }
        Some(input)
    } else {
        stdin_override
    };
    common
        .load_json_object(
            input,
            "apply",
            Some("edits"),
            None,
            "Error: `apply` JSON input must be an object ({edits:[...],...}) or bare edits array.",
        )
        .await
}

fn take_edit_value(
    args: &[String],
    idx: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, CliOutcome> {
    let value = take_value(args, idx, inline, flag)?;
    // Keep literal text such as "-1" or "--other" usable without quoting it as an option.
    let (next, _) = split_flag(&value);
    if inline.is_none()
        && matches!(
            next,
            "-h" | "--help"
                | "--path"
                | "--target"
                | "--replacement"
                | "--json-b64"
                | "--cwd"
                | "--max-bytes"
                | "--json-file"
                | "--json-stdin"
                | "--no-ipc"
                | "--dry-run"
                | "--plan-id"
                | "--preview-format"
                | "--auto-mark"
                | "--best-effort"
                | "--show-diff"
                | "--format"
                | "--session-id"
                | "--strict-rev"
                | "--syntax-check"
                | "--no-syntax-check"
                | "--rollback-on-verify-fail"
                | "--verify"
                | "--verify-cwd"
                | "--verify-shell"
                | "--verify-record"
                | "--verify-foreground-wait-ms"
                | "--verify-timeout-ms"
                | "--max-verify-chars"
                | "--read-only-dir"
                | "--writable-dir"
                | "--read-only"
        )
    {
        return Err(CliOutcome::usage_err(format!(
            "Error: option '{flag}' requires a value before '{next}'. Use '{flag}={value}' for literal text."
        )));
    }
    Ok(value)
}

async fn prepare_apply_cli(
    args: &[String],
    stdin_override: Option<&str>,
    command_execution_allowed: bool,
) -> Result<PrepareApplyOutcome, CliOutcome> {
    let mut common = CommonCliFlags::new();
    let mut json_b64 = None;
    let mut inline_edit = Map::new();
    let mut dry_run: Option<bool> = None;
    let mut plan_id = None;
    let mut preview_format = None;
    let mut auto_mark = None;
    let mut best_effort: Option<bool> = None;
    let mut show_diff: Option<bool> = None;
    let mut format: Option<bool> = None;
    let mut session_id: Option<String> = None;
    let mut syntax_check: Option<SyntaxCheckMode> = None;
    let mut rollback_on_verify_fail: Option<bool> = None;
    let mut strict_rev: Option<bool> = None;
    let mut verify_cmd: Option<String> = None;
    let mut verify_shell = None;
    let mut verify_foreground_wait_ms = None;
    let mut verify_record = None;
    let mut verify_cwd: Option<String> = None;
    let mut verify_timeout_ms: Option<u64> = None;
    let mut max_verify_chars: Option<usize> = None;
    let mut read_only_dirs = Vec::new();
    let mut writable_dirs = Vec::new();
    let mut i = 0;

    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(PrepareApplyOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("apply").unwrap_or(""),
                )));
            }
            "--json-b64" => {
                if json_b64
                    .replace(take_edit_value(args, &mut i, inline_val, flag)?)
                    .is_some()
                {
                    return Err(CliOutcome::usage_err(
                        "Error: --json-b64 may only be specified once.",
                    ));
                }
            }
            "--path" | "--target" | "--replacement" => {
                let key = flag.trim_start_matches('-').to_owned();
                let value = Value::String(take_edit_value(args, &mut i, inline_val, flag)?);
                if inline_edit.insert(key, value).is_some() {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: {flag} may only be specified once per literal edit."
                    )));
                }
            }
            "--dry-run" => dry_run = Some(parse_inline_bool_flag("--dry-run", inline_val)?),
            "--plan-id" => plan_id = Some(take_edit_value(args, &mut i, inline_val, flag)?),
            "--preview-format" => preview_format = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--auto-mark" => auto_mark = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--best-effort" => {
                best_effort = Some(parse_inline_bool_flag("--best-effort", inline_val)?);
            }
            "--show-diff" => {
                show_diff = Some(parse_inline_bool_flag("--show-diff", inline_val)?);
            }
            "--format" => {
                format = Some(parse_inline_bool_flag("--format", inline_val)?);
            }
            "--session-id" => {
                session_id = Some(take_edit_value(args, &mut i, inline_val, flag)?);
            }
            "--syntax-check" => {
                syntax_check = Some(take_enum_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--syntax-check",
                    "--syntax-check",
                    "off, warn, strict",
                )?);
            }
            "--no-syntax-check" => {
                if inline_val.is_some() {
                    return Err(CliOutcome::usage_err(
                        "Error: option '--no-syntax-check' does not take a value (use '--syntax-check <off|warn|strict>').",
                    ));
                }
                syntax_check = Some(SyntaxCheckMode::Off);
            }
            "--rollback-on-verify-fail" => {
                rollback_on_verify_fail = Some(parse_inline_bool_flag(
                    "--rollback-on-verify-fail",
                    inline_val,
                )?);
            }
            "--strict-rev" => {
                strict_rev = Some(parse_inline_bool_flag("--strict-rev", inline_val)?);
            }
            "--verify" => verify_cmd = Some(take_value(args, &mut i, inline_val, "--verify")?),
            "--verify-cwd" => {
                let raw = take_value(args, &mut i, inline_val, "--verify-cwd")?;
                if raw.trim().is_empty() {
                    return Err(CliOutcome::usage_err(
                        "Error: option '--verify-cwd' cannot be empty.",
                    ));
                }
                verify_cwd = Some(raw);
            }
            "--verify-shell" => verify_shell = Some(take_value(args, &mut i, inline_val, flag)?),
            "--verify-record" => verify_record = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--verify-foreground-wait-ms" => {
                verify_foreground_wait_ms = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    1,
                    MAX_VERIFY_TIMEOUT_MS,
                )?)
            }
            "--verify-timeout-ms" => {
                verify_timeout_ms = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--verify-timeout-ms",
                    MIN_VERIFY_TIMEOUT_MS,
                    MAX_VERIFY_TIMEOUT_MS,
                )?);
            }
            "--max-verify-chars" => {
                max_verify_chars = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-verify-chars",
                    MIN_VERIFY_MAX_CHARS,
                    CLI_MAX_BYTES_CEILING,
                )?);
            }
            "--read-only-dir" | "--writable-dir" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                if raw.trim().is_empty() {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: option '{flag}' cannot be empty."
                    )));
                }
                let dirs = if flag == "--read-only-dir" {
                    &mut read_only_dirs
                } else {
                    &mut writable_dirs
                };
                dirs.push(PathBuf::from(raw.trim()));
            }
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, false, false)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("apply", other));
            }
            other => {
                return Err(CliOutcome::usage_err(format!(
                    "Error: unexpected argument '{other}' for `apply`. Run `agyrs apply --help` for input forms."
                )));
            }
        }
        i += 1;
    }

    let (mut ipc_payload, json_cwd) = load_apply_input(
        &common,
        inline_edit,
        json_b64,
        plan_id.is_some(),
        stdin_override,
    )
    .await?;
    if let Some(id) = plan_id {
        ipc_payload.insert("plan_id".into(), json!(id));
    }
    if let Some(val) = preview_format {
        ipc_payload.insert("preview_format".into(), json!(val));
    }
    if let Some(val) = auto_mark {
        ipc_payload.insert("auto_mark".into(), json!(val));
    }
    if let Some(shell) = verify_shell {
        ipc_payload.insert("verify_shell".into(), json!(shell));
    }
    if let Some(ms) = verify_foreground_wait_ms {
        ipc_payload.insert("verify_foreground_wait_ms".into(), json!(ms));
    }
    if let Some(record) = verify_record {
        ipc_payload.insert("verify_record".into(), json!(record));
    }
    let verify_present = verify_cmd.is_some()
        || verify_cwd.is_some()
        || ["verify", "verify_cwd"]
            .iter()
            .any(|key| ipc_payload.get(*key).is_some_and(|v| !v.is_null()));
    let format_requested =
        format.unwrap_or_else(|| ipc_payload.get("format").and_then(Value::as_bool) == Some(true));
    if let Some(out) = agyrs_edits::check_execution_permission(
        command_execution_allowed,
        dry_run
            .unwrap_or_else(|| ipc_payload.get("dry_run").and_then(Value::as_bool) == Some(true))
            && ipc_payload.get("preview_format") != Some(&Value::Bool(true)),
        verify_present,
        format_requested,
    ) {
        return Ok(PrepareApplyOutcome::Immediate(
            CliOutcome::from_tool_output(out),
        ));
    }
    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;

    if let Some(val) = dry_run {
        ipc_payload.insert("dry_run".to_string(), json!(val));
    }
    if let Some(val) = best_effort {
        ipc_payload.insert("best_effort".to_string(), json!(val));
    }
    if let Some(val) = show_diff {
        ipc_payload.insert("show_diff".to_string(), json!(val));
    }
    if let Some(val) = format {
        ipc_payload.insert("format".to_string(), json!(val));
    }
    if let Some(sid) = session_id {
        ipc_payload.insert("session_id".to_string(), json!(sid));
    }
    if let Some(mode) = syntax_check {
        let mode_str = match mode {
            SyntaxCheckMode::Off => "off",
            SyntaxCheckMode::Warn => "warn",
            SyntaxCheckMode::Strict => "strict",
        };
        ipc_payload.insert("syntax_check".to_string(), json!(mode_str));
    }
    if let Some(val) = rollback_on_verify_fail {
        ipc_payload.insert("rollback_on_verify_fail".to_string(), json!(val));
    }
    if let Some(val) = strict_rev {
        ipc_payload.insert("strict_rev".to_string(), json!(val));
    }
    if let Some(cmd) = verify_cmd {
        let (legacy_cwd, legacy_timeout) = match ipc_payload.get("verify") {
            Some(Value::Object(v_map)) => (
                v_map.get("cwd").filter(|v| !v.is_null()).cloned(),
                v_map.get("timeout_ms").filter(|v| !v.is_null()).cloned(),
            ),
            _ => (None, None),
        };
        ipc_payload.insert("verify".to_string(), json!(cmd));
        if let Some(vc) = verify_cwd {
            ipc_payload.insert("verify_cwd".to_string(), json!(vc));
        } else if ipc_payload.get("verify_cwd").is_none_or(Value::is_null)
            && let Some(lc) = legacy_cwd
        {
            ipc_payload.insert("verify_cwd".to_string(), lc);
        }
        if let Some(t) = verify_timeout_ms {
            ipc_payload.insert("verify_timeout_ms".to_string(), json!(t));
        } else if ipc_payload
            .get("verify_timeout_ms")
            .is_none_or(Value::is_null)
            && let Some(lt) = legacy_timeout
        {
            ipc_payload.insert("verify_timeout_ms".to_string(), lt);
        }
    } else {
        if let Some(vc) = verify_cwd {
            if ipc_payload.get("verify").is_none_or(Value::is_null) {
                return Err(CliOutcome::usage_err(
                    "Error: '--verify-cwd' requires '--verify <CMD>' (or 'verify' in JSON input).",
                ));
            }
            if let Some(Value::Object(v_map)) = ipc_payload.get_mut("verify") {
                v_map.remove("cwd");
            }
            ipc_payload.insert("verify_cwd".to_string(), json!(vc));
        }
        if let Some(t) = verify_timeout_ms {
            if let Some(Value::Object(v_map)) = ipc_payload.get_mut("verify") {
                v_map.remove("timeout_ms");
            }
            ipc_payload.insert("verify_timeout_ms".to_string(), json!(t));
        }
    }
    if let Some(mvc) = max_verify_chars {
        ipc_payload.insert("max_verify_chars".to_string(), json!(mvc));
    }

    if let Some(mvc) = extract_json_positive_usize(ipc_payload.get("max_verify_chars"))
        && mvc <= CLI_MAX_BYTES_CEILING
    {
        common.raise_default_max_bytes(mvc.saturating_add(1_300));
    }

    // Parse merged payload (with CLI overrides applied) so valid JSON+CLI combinations pass
    // and common.max_bytes reflects the final effective max_verify_chars.
    let request =
        match parse_apply_edits_from_json(&Value::Object(ipc_payload.clone()), common.max_bytes) {
            Ok(req) => req,
            Err(err_out) => {
                return Ok(PrepareApplyOutcome::Immediate(
                    CliOutcome::from_tool_output(err_out),
                ));
            }
        };

    let runtime_cfg = common.runtime_config();
    ipc_payload.insert(
        "cwd".to_string(),
        Value::String(base_cwd.to_string_lossy().into_owned()),
    );
    Ok(PrepareApplyOutcome::Ready(Box::new(PreparedApplyCli {
        request,
        ipc_payload,
        base_cwd,
        runtime_cfg,
        read_only_dirs,
        writable_dirs,
        no_ipc: common.no_ipc,
    })))
}

fn collect_mutated_path_groups(
    edit_targets: &[(String, Option<String>)],
    applied: Option<&[Value]>,
    base_cwd: &std::path::Path,
    writable_dirs: &[PathBuf],
) -> Vec<(PathBuf, Vec<PathBuf>)> {
    use agyrs_core::paths::{
        canonicalize_best_effort, normalize_lexical, rel_posix_under, resolve_path,
        strip_windows_verbatim,
    };

    let norm_base = normalize_lexical(&strip_windows_verbatim(base_cwd.to_path_buf()));
    let canon_base = canonicalize_best_effort(&norm_base);
    let resolved_writable: Vec<(PathBuf, PathBuf)> = writable_dirs
        .iter()
        .map(|dir| {
            let lex = resolve_path(&dir.to_string_lossy(), &norm_base);
            let canon = canonicalize_best_effort(&lex);
            (lex, canon)
        })
        .collect();

    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut push_to_group = |root: PathBuf, path: PathBuf| {
        if let Some((_, list)) = groups.iter_mut().find(|(r, _)| *r == root) {
            if !list.contains(&path) {
                list.push(path);
            }
        } else {
            groups.push((root, vec![path]));
        }
    };

    let raw_iter = edit_targets
        .iter()
        .enumerate()
        .filter(|(index, _)| applied.is_none_or(|indices| indices.iter().any(|i| i == index)))
        .flat_map(|(_, (path, rename_to))| {
            std::iter::once(path.as_str()).chain(rename_to.as_deref())
        });

    for raw in raw_iter {
        let resolved = resolve_path(raw, &norm_base);
        if rel_posix_under(&norm_base, &resolved).is_some()
            || rel_posix_under(&canon_base, &canonicalize_best_effort(&resolved)).is_some()
        {
            push_to_group(base_cwd.to_path_buf(), resolved);
            continue;
        }
        let canon_resolved = canonicalize_best_effort(&resolved);
        if let Some((w_lex, _)) = resolved_writable.iter().find(|(w_lex, w_canon)| {
            rel_posix_under(w_lex, &resolved).is_some()
                || rel_posix_under(w_canon, &canon_resolved).is_some()
        }) {
            push_to_group(w_lex.clone(), resolved);
            continue;
        }
        if let Some(parent) = resolved.parent().filter(|p| p.is_absolute()) {
            push_to_group(parent.to_path_buf(), resolved);
        }
    }

    groups
}

pub(crate) async fn run_apply_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    run_apply_cli_with_services(args, stdin_override, &EditServices::default()).await
}

pub(super) async fn run_apply_cli_with_services(
    args: &[String],
    stdin_override: Option<&str>,
    services: &EditServices,
) -> Result<CliOutcome, CliOutcome> {
    run_apply_cli_with_services_and_ipc_dir(args, stdin_override, services, None, true).await
}

async fn run_apply_cli_with_services_and_ipc_dir(
    args: &[String],
    stdin_override: Option<&str>,
    services: &EditServices,
    ipc_runtime_dir: Option<&std::path::Path>,
    respect_env_dir_policy: bool,
) -> Result<CliOutcome, CliOutcome> {
    let entered_at = Instant::now();
    let mut prepared = match prepare_apply_cli(
        args,
        stdin_override,
        services.command_execution_allowed(),
    )
    .await?
    {
        PrepareApplyOutcome::Immediate(outcome) => return Ok(outcome),
        PrepareApplyOutcome::Ready(p) => *p,
    };

    let env_writable_raw = respect_env_dir_policy
        .then(|| std::env::var_os(agyrs_edits::ENV_WRITABLE_DIRS))
        .flatten();
    let has_env_dir_policy = respect_env_dir_policy && super::options::has_env_write_dir_policy();
    let bypassed_ipc_for_dir_policy = should_bypass_ipc_for_dir_policy(
        !prepared.read_only_dirs.is_empty(),
        !prepared.writable_dirs.is_empty(),
        has_env_dir_policy,
    );
    if !bypassed_ipc_for_dir_policy
        && let Some(out) = try_forward_cli_ipc_in_dir(
            "apply_edits",
            &mut prepared.ipc_payload,
            &prepared.base_cwd,
            &prepared.runtime_cfg,
            prepared.no_ipc,
            ipc_runtime_dir,
        )
        .await
    {
        return Ok(out);
    }

    let dry_run = prepared.request.dry_run;
    let edit_targets: Vec<(String, Option<String>)> = if !prepared.no_ipc && !dry_run {
        prepared
            .request
            .edits
            .iter()
            .map(|edit| (edit.path.clone(), edit.rename_to.clone()))
            .collect()
    } else {
        Vec::new()
    };

    let out = services
        .apply_request(
            prepared.request,
            &prepared.base_cwd,
            prepared.runtime_cfg,
            &prepared.read_only_dirs,
            &prepared.writable_dirs,
            entered_at,
        )
        .await;
    let effects = out
        .structured_content
        .as_ref()
        .and_then(|v| v["effects"].as_str());
    let may_have_mutated_disk = !dry_run && effects != Some("none");
    if may_have_mutated_disk && !edit_targets.is_empty() {
        let applied = out
            .structured_content
            .as_ref()
            .and_then(|v| v["applied_edit_indices"].as_array());
        let mut notify_writable_dirs = prepared.writable_dirs.clone();
        if let Some(raw) = env_writable_raw.as_deref() {
            notify_writable_dirs
                .extend(std::env::split_paths(raw).filter(|p| !p.as_os_str().is_empty()));
        }
        let mutated_groups = collect_mutated_path_groups(
            &edit_targets,
            applied.map(Vec::as_slice),
            &prepared.base_cwd,
            &notify_writable_dirs,
        );
        for (target_cwd, paths) in mutated_groups {
            if let Some(dir) = ipc_runtime_dir {
                crate::ipc::client::notify_external_writes_in_dir(&target_cwd, &paths, Some(dir))
                    .await;
            } else {
                crate::ipc::client::notify_external_writes(&target_cwd, &paths).await;
            }
        }
    }
    Ok(CliOutcome::from_tool_output(out))
}

fn should_bypass_ipc_for_dir_policy(
    has_cli_ro: bool,
    has_cli_writable: bool,
    has_env_dir_policy: bool,
) -> bool {
    has_cli_ro || has_cli_writable || has_env_dir_policy
}

#[cfg(test)]
pub(super) async fn parse_readme_args(args: &[String]) -> Result<(), CliOutcome> {
    // Keep the real file/pipe options, but never read paths or stdin supplied by documentation.
    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/readme_apply.json");
    let mut args = args.to_vec();
    for i in 0..args.len() {
        if args[i] == "--json-file" {
            let path = args
                .get_mut(i + 1)
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
                .ok_or_else(|| CliOutcome::usage_err("missing --json-file value"))?;
            *path = FIXTURE.into();
        } else if let Some(path) = args[i].strip_prefix("--json-file=") {
            if path.is_empty() {
                return Err(CliOutcome::usage_err("missing --json-file value"));
            }
            args[i] = format!("--json-file={FIXTURE}");
        }
    }
    let stdin = include_str!("../../../../tests/readme_apply.json");
    match prepare_apply_cli(&args, Some(stdin), true).await? {
        PrepareApplyOutcome::Ready(_) => Ok(()),
        PrepareApplyOutcome::Immediate(out) => Err(out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn apply_cli_short_inputs_keep_json_and_literal_semantics() {
        let base =
            std::env::temp_dir().join(format!("agyrs-apply-cli-short-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let path = base.join("中文.txt");
        let cwd = base.to_str().unwrap();
        let edits = json!([{"path":"中文.txt","target":"line 1\n","replacement":"one\n"}]);
        for (value, expected) in [
            (edits.clone(), "one\n--help\n尾\n"),
            (
                json!({"edits": edits, "dry_run": true}),
                "line 1\n--help\n尾\n",
            ),
        ] {
            fs::write(&path, "line 1\n--help\n尾\n").unwrap();
            let encoded = BASE64.encode(format!("\u{feff}{value}"));
            let args = vec_s(&["--cwd", cwd, "--no-ipc", "--json-b64", &encoded]);
            let out = run_apply_cli(&args, None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{out:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
        let args = vec_s(&[
            "--cwd",
            cwd,
            "--no-ipc",
            "--path",
            "中文.txt",
            "--target=--help",
            "--replacement=",
        ]);
        let out = run_apply_cli(&args, None).await.unwrap();
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "line 1\n\n尾\n");
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn missing_literal_value_does_not_consume_protection_flags_or_write() {
        let base =
            std::env::temp_dir().join(format!("agyrs-apply-cli-protection-{}", std::process::id()));
        fs::create_dir_all(&base).expect("create workspace");
        let path = base.join("data.txt");
        fs::write(&path, "-old").expect("write fixture");
        let args = vec_s(&[
            "--cwd",
            base.to_str().unwrap(),
            "--no-ipc",
            "--path",
            "data.txt",
            "--target",
            "-old",
            "--replacement",
        ]);
        for flag in [
            "--dry-run",
            "--strict-rev=true",
            "--read-only-dir",
            "--help",
        ] {
            let mut missing = args.clone();
            missing.push(flag.to_string());
            let error = run_apply_cli(&missing, None)
                .await
                .expect_err("missing value");
            assert_eq!(error.exit_code, 2);
            assert!(error.stderr.contains("requires a value before"));
            assert_eq!(fs::read_to_string(&path).expect("read file"), "-old");
        }
        let mut explicit = args;
        *explicit.last_mut().unwrap() = "--replacement=--dry-run".into();
        let out = run_apply_cli(&explicit, None)
            .await
            .expect("literal option value");
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert_eq!(fs::read_to_string(&path).expect("read file"), "--dry-run");
        fs::remove_dir_all(base).expect("clean workspace");
    }

    #[tokio::test]
    async fn apply_cli_short_inputs_reject_malformed_or_mixed_sources() {
        for (args, reason) in [
            (vec!["--path", "a", "--target", "v"], "requires --path"),
            (vec!["--json-b64", "!!!!"], "invalid --json-b64"),
            (vec!["--json-b64", "/w=="], "not valid UTF-8"),
            (vec!["--json-b64", "bm9wZQ=="], "invalid JSON"),
            (
                vec!["--json-b64", "W10=", "--json-file", "unused"],
                "choose one input",
            ),
            (vec!["--json-stdin", "--replacement="], "choose one input"),
            (
                vec!["--path", "a", "--json-b64", "W10="],
                "choose one input",
            ),
            (vec!["--path", "a", "--path", "b"], "only be specified once"),
        ] {
            let err = run_apply_cli(&vec_s(&args), None).await.unwrap_err();
            assert_eq!(err.exit_code, 2, "{args:?}");
            assert!(err.stderr.contains(reason), "{args:?}: {}", err.stderr);
        }
    }

    #[tokio::test]
    async fn apply_cli_supports_flat_ipc_verify_cwd_override_and_json_max_verify_chars_budget() {
        let base =
            std::env::temp_dir().join(format!("agyrs-apply-cli-f1f3-{}", std::process::id()));
        let sub = base.join("sub");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sub).expect("mkdir sub");
        let cwd_str = base.to_string_lossy().into_owned();

        // 1. CLI --verify + --verify-cwd builds flat ipc_payload (no nested verify object).
        let flat_args = vec_s(&[
            "--cwd",
            &cwd_str,
            "--verify",
            "cargo test",
            "--verify-cwd",
            "sub",
            "--verify-timeout-ms",
            "30000",
            "--strict-rev",
        ]);
        let flat_stdin = r#"{"edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Ready(flat) =
            prepare_apply_cli(&flat_args, Some(flat_stdin), true)
                .await
                .expect("flat prepare ok")
        else {
            panic!("expected Ready");
        };
        assert_eq!(flat.ipc_payload.get("verify"), Some(&json!("cargo test")));
        assert_eq!(flat.ipc_payload.get("verify_cwd"), Some(&json!("sub")));
        assert_eq!(
            flat.ipc_payload.get("verify_timeout_ms"),
            Some(&json!(30_000))
        );
        assert_eq!(flat.ipc_payload.get("strict_rev"), Some(&json!(true)));
        assert!(flat.request.strict_rev);
        assert_eq!(
            flat.request.verify.as_ref().map(|v| v.command.as_str()),
            Some("cargo test")
        );
        assert_eq!(
            flat.request.verify.as_ref().and_then(|v| v.cwd.as_deref()),
            Some("sub")
        );

        // 2. CLI --verify-cwd works when verify is supplied inside JSON (string or legacy object).
        let json_verify_args = vec_s(&["--cwd", &cwd_str, "--verify-cwd", "sub"]);
        let json_verify_stdin = r#"{"verify":"echo ok","edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Ready(from_json_verify) =
            prepare_apply_cli(&json_verify_args, Some(json_verify_stdin), true)
                .await
                .expect("verify-cwd with json verify")
        else {
            panic!("expected Ready");
        };
        assert_eq!(
            from_json_verify
                .request
                .verify
                .as_ref()
                .and_then(|v| v.cwd.as_deref()),
            Some("sub")
        );
        assert_eq!(
            from_json_verify.ipc_payload.get("verify_cwd"),
            Some(&json!("sub"))
        );

        let legacy_obj_stdin = r#"{"verify":{"command":"echo ok","cwd":"."},"edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Ready(from_legacy) =
            prepare_apply_cli(&json_verify_args, Some(legacy_obj_stdin), true)
                .await
                .expect("verify-cwd overrides legacy verify.cwd")
        else {
            panic!("expected Ready");
        };
        assert_eq!(
            from_legacy
                .request
                .verify
                .as_ref()
                .and_then(|v| v.cwd.as_deref()),
            Some("sub")
        );
        assert_eq!(
            from_legacy.ipc_payload.get("verify_cwd"),
            Some(&json!("sub"))
        );
        assert!(
            from_legacy.ipc_payload["verify"]
                .as_object()
                .is_some_and(|m| !m.contains_key("cwd")),
            "legacy verify.cwd must be cleared on IPC payload when CLI overrides --verify-cwd"
        );

        // 2b. CLI --verify overriding legacy verify object preserves timeout_ms in ipc_payload.
        let legacy_timeout_stdin = r#"{"edits":[{"path":"a.txt","create":"hi"}],"verify":{"command":"old","timeout_ms":15000}}"#;
        let PrepareApplyOutcome::Ready(override_legacy) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--verify", "cargo test"]),
            Some(legacy_timeout_stdin),
            true,
        )
        .await
        .expect("override legacy verify ok") else {
            panic!("expected Ready");
        };
        assert_eq!(
            override_legacy.ipc_payload.get("verify"),
            Some(&json!("cargo test"))
        );
        assert_eq!(
            override_legacy.ipc_payload.get("verify_timeout_ms"),
            Some(&json!(15_000))
        );
        assert_eq!(override_legacy.request.verify_timeout_ms, Some(15_000));
        assert_eq!(
            override_legacy
                .request
                .verify
                .as_ref()
                .map(|v| v.command.as_str()),
            Some("cargo test")
        );

        // 3. CLI --verify-cwd with no verify anywhere still exits 2 with usage error.
        let no_verify_err = prepare_apply_cli(&json_verify_args, Some(flat_stdin), true)
            .await
            .err()
            .expect("expected usage error when verify missing");
        assert_eq!(no_verify_err.exit_code, 2);
        assert!(
            no_verify_err.stderr.contains("--verify-cwd")
                && no_verify_err.stderr.contains("--verify")
        );

        // 4. F3: JSON max_verify_chars raises default max_bytes unless --max-bytes is explicit.
        let big_mvc_stdin = r#"{"verify":"echo ok","max_verify_chars":20000,"edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Ready(raised) =
            prepare_apply_cli(&vec_s(&["--cwd", &cwd_str]), Some(big_mvc_stdin), true)
                .await
                .expect("json max_verify_chars prepare ok")
        else {
            panic!("expected Ready");
        };
        assert_eq!(
            raised.runtime_cfg.inline_max_bytes,
            CommonCliFlags::new().max_bytes.max(21_300)
        );
        assert_eq!(raised.request.max_verify_chars, Some(20_000));

        // Explicit --max-bytes caps JSON max_verify_chars without raising.
        let PrepareApplyOutcome::Ready(capped) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--max-bytes", "9800"]),
            Some(big_mvc_stdin),
            true,
        )
        .await
        .expect("explicit max-bytes prepare ok") else {
            panic!("expected Ready");
        };
        assert_eq!(capped.runtime_cfg.inline_max_bytes, 9_800);
        assert_eq!(capped.request.max_verify_chars, Some(8_500));

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn local_apply_with_dir_policy_notifies_cache_and_skips_dry_run_or_errors() {
        use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
        use crate::protocol::McpServer;
        use agyrs_core::paths::canonicalize_best_effort;
        use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
        use std::sync::Arc;

        let base = std::env::temp_dir().join(format!(
            "agyrs-apply-dir-policy-unit-{}",
            std::process::id()
        ));
        let ws = base.join("ws");
        let ro = ws.join("ro");
        let extra = base.join("extra");
        let ipc_dir = base.join("rt");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&ro).expect("mkdir ro");
        fs::create_dir_all(&extra).expect("mkdir extra");
        fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

        let file_a = ws.join("a.txt");
        let file_b = ws.join("b.txt");
        let file_c = ws.join("c.txt");
        let file_ro = ro.join("locked.txt");
        let file_ext = extra.join("ext.txt");
        fs::write(&file_a, "alpha\n").expect("write a");
        fs::write(&file_b, "beta\n").expect("write b");
        fs::write(&file_ro, "locked\n").expect("write ro");
        fs::write(&file_ext, "ext_v1\n").expect("write ext");

        let handle = start_ipc_server_with_options(
            Arc::new(McpServer::new(vec![])),
            IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![ws.clone(), extra.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
                ..Default::default()
            },
        )
        .await
        .expect("start ipc");

        let ast_cache = WorkspaceEngine::global().ast_cache();
        let canon_a = canonicalize_best_effort(&file_a);
        let canon_b = canonicalize_best_effort(&file_b);
        let canon_c = canonicalize_best_effort(&file_c);
        let canon_ro = canonicalize_best_effort(&file_ro);
        let canon_ext = canonicalize_best_effort(&file_ext);

        let fp_a = FileFingerprint::from_path(&canon_a).expect("stat a");
        let fp_b = FileFingerprint::from_path(&canon_b).expect("stat b");
        let fp_ro = FileFingerprint::from_path(&canon_ro).expect("stat ro");
        let fp_ext = FileFingerprint::from_path(&canon_ext).expect("stat ext");

        for (p, fp) in [
            (&canon_a, fp_a),
            (&canon_b, fp_b),
            (&canon_ro, fp_ro),
            (&canon_ext, fp_ext),
        ] {
            let source = fs::read_to_string(p).expect("read source for the cached outline");
            ast_cache.put_outline_canonical(p, fp, Arc::from(source), Arc::from([]));
            assert!(ast_cache.get_outline_canonical(p, fp).is_some());
        }

        let cwd_str = ws.to_string_lossy().into_owned();
        let ro_str = ro.to_string_lossy().into_owned();
        let extra_str = extra.to_string_lossy().into_owned();
        let services = EditServices::default();

        // 1. Dry-run with dir policy must NOT invalidate cache.
        let dry_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--read-only-dir", &ro_str, "--dry-run"]),
            Some(r#"{"edits":[{"path":"a.txt","hunks":[{"target":"alpha","replacement":"alpha2"}]}]}"#),
            &services,
            Some(&ipc_dir),
            true,
        )
        .await
        .expect("dry run ok");
        assert_eq!(dry_res.exit_code, 0);
        assert!(ast_cache.get_outline_canonical(&canon_a, fp_a).is_some());

        // 2. Failing apply against --read-only-dir must NOT invalidate cache.
        let fail_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--read-only-dir", &ro_str]),
            Some(r#"{"edits":[{"path":"ro/locked.txt","hunks":[{"target":"locked","replacement":"nope"}]}]}"#),
            &services,
            Some(&ipc_dir),
            true,
        )
        .await
        .expect("fail outcome");
        assert_eq!(fail_res.exit_code, 1);
        assert!(ast_cache.get_outline_canonical(&canon_ro, fp_ro).is_some());

        // 3. Successful apply bypassing IPC via --read-only-dir + --writable-dir notifies both path and rename_to.
        fs::write(&file_c, "pre_c\n").expect("seed c for fp");
        let fp_c = FileFingerprint::from_path(&canon_c).expect("stat c");
        ast_cache.put_outline_canonical(&canon_c, fp_c, Arc::from("pre_c\n"), Arc::from([]));
        assert!(ast_cache.get_outline_canonical(&canon_c, fp_c).is_some());
        fs::remove_file(&file_c).expect("remove seed c");

        let ok_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&[
                "--cwd",
                &cwd_str,
                "--read-only-dir",
                &ro_str,
                "--writable-dir",
                &extra_str,
            ]),
            Some(
                r#"{"edits":[
                    {"path":"a.txt","hunks":[{"target":"alpha","replacement":"alpha_v2"}]},
                    {"path":"b.txt","rename_to":"c.txt"},
                    {"path":"../extra/ext.txt","hunks":[{"target":"ext_v1","replacement":"ext_v2"}]}
                ]}"#,
            ),
            &services,
            Some(&ipc_dir),
            true,
        )
        .await
        .expect("apply ok");
        assert_eq!(ok_res.exit_code, 0, "stderr: {}", ok_res.stderr);
        assert!(ast_cache.get_outline_canonical(&canon_a, fp_a).is_none());
        assert!(ast_cache.get_outline_canonical(&canon_b, fp_b).is_none());
        assert!(ast_cache.get_outline_canonical(&canon_c, fp_c).is_none());
        assert!(
            ast_cache
                .get_outline_canonical(&canon_ext, fp_ext)
                .is_none()
        );

        // 4. best_effort partial apply (a.txt succeeds, c.txt fails Phase 1) invalidates only applied files.
        let fp_a_v2 = FileFingerprint::from_path(&canon_a).expect("stat a v2");
        let fp_c_v2 = FileFingerprint::from_path(&canon_c).expect("stat c v2");
        ast_cache.put_outline_canonical(&canon_a, fp_a_v2, Arc::from("alpha_v2\n"), Arc::from([]));
        ast_cache.put_outline_canonical(&canon_c, fp_c_v2, Arc::from("beta\n"), Arc::from([]));
        assert!(ast_cache.get_outline_canonical(&canon_a, fp_a_v2).is_some());
        assert!(ast_cache.get_outline_canonical(&canon_c, fp_c_v2).is_some());
        let partial_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--read-only-dir", &ro_str]),
            Some(
                r#"{"best_effort":true,"edits":[
                    {"path":"a.txt","hunks":[{"target":"alpha_v2","replacement":"alpha_v3"}]},
                    {"path":"c.txt","hunks":[{"target":"MISSING_TARGET","replacement":"nope"}]}
                ]}"#,
            ),
            &services,
            Some(&ipc_dir),
            true,
        )
        .await
        .expect("partial outcome");
        assert_eq!(partial_res.exit_code, 1);
        assert!(
            partial_res
                .stderr
                .contains("edits[1] c.txt hunk #1: target text not found"),
            "stderr: {}",
            partial_res.stderr
        );
        assert!(
            partial_res.stderr.contains("Partial edit applied ("),
            "stderr: {}",
            partial_res.stderr
        );
        assert_eq!(fs::read_to_string(&file_a).unwrap(), "alpha_v3\n");
        assert!(
            ast_cache.get_outline_canonical(&canon_a, fp_a_v2).is_none(),
            "partial best_effort apply must still invalidate modified file cache"
        );
        assert!(
            ast_cache.get_outline_canonical(&canon_c, fp_c_v2).is_some(),
            "partial best_effort apply must not invalidate failed file cache"
        );

        // 5. Full apply with a no-op edit invalidates only the actually changed file.
        let fp_a_v3 = FileFingerprint::from_path(&canon_a).expect("stat a v3");
        ast_cache.put_outline_canonical(&canon_a, fp_a_v3, Arc::from("alpha_v3\n"), Arc::from([]));
        let noop_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--read-only-dir", &ro_str]),
            Some(
                r#"{"edits":[
                    {"path":"a.txt","hunks":[{"target":"alpha_v3","replacement":"alpha_v4"}]},
                    {"path":"c.txt","hunks":[{"target":"beta","replacement":"beta"}]}
                ]}"#,
            ),
            &services,
            Some(&ipc_dir),
            true,
        )
        .await
        .expect("noop outcome");
        assert_eq!(noop_res.exit_code, 0, "stderr: {}", noop_res.stderr);
        assert!(
            ast_cache.get_outline_canonical(&canon_a, fp_a_v3).is_none(),
            "modified file cache must be invalidated"
        );
        assert!(
            ast_cache.get_outline_canonical(&canon_c, fp_c_v2).is_some(),
            "no-op file cache must not be invalidated"
        );

        handle.shutdown().await;
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn local_apply_fallback_without_dir_policy_notifies_cache() {
        use crate::ipc::{
            IPC_PROTOCOL_VERSION, SessionDiscoveryRecord, extract_validated_invalidate_paths,
            now_unix_ms, read_bounded_ndjson_line_buf, write_discovery_file_atomic,
            write_ndjson_value,
        };
        use agyrs_core::paths::canonicalize_best_effort;
        use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
        use parking_lot::Mutex;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::BufReader;
        use tokio::net::windows::named_pipe::ServerOptions;
        use tokio_util::sync::CancellationToken;

        let base =
            std::env::temp_dir().join(format!("agyrs-apply-fallback-unit-{}", std::process::id()));
        let ws = base.join("ws");
        let ipc_dir = base.join("rt");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&ws).expect("mkdir ws");
        fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

        let file_a = ws.join("a.txt");
        fs::write(&file_a, "alpha\n").expect("write a");
        let canon_a = canonicalize_best_effort(&file_a);
        let fp_a = FileFingerprint::from_path(&canon_a).expect("stat a");
        let ast_cache = WorkspaceEngine::global().ast_cache();
        ast_cache.put_outline_canonical(&canon_a, fp_a, Arc::from("alpha\n"), Arc::from([]));

        let pipe_name = format!(r"\\.\pipe\agyrs-apply-fallback-test-{}", std::process::id());
        let first_pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)
            .expect("create first test pipe");
        let rec = SessionDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            endpoint: pipe_name.clone(),
            token: "0123456789abcdef0123456789abcdef".to_string(),
            roots: vec![canonicalize_best_effort(&ws).to_string_lossy().into_owned()],
            roots_verified: true,
            default_scopes: Vec::new(),
            sessions: Vec::new(),
            created_at_ms: now_unix_ms(),
            process_creation_100ns: None,
            build_profile: None,
        };
        write_discovery_file_atomic(
            &ipc_dir.join(format!("session-{}.json", std::process::id())),
            &rec,
        )
        .expect("write discovery record");

        let hello_count = Arc::new(AtomicUsize::new(0));
        let invalidated_paths: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let hello_c = Arc::clone(&hello_count);
        let inv_c = Arc::clone(&invalidated_paths);
        let pipe_name_bg = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            let mut current = Some(first_pipe);
            while let Some(pipe) = current.take() {
                let connected = tokio::select! {
                    () = server_cancel.cancelled() => break,
                    res = pipe.connect() => res.is_ok(),
                };
                current = ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(&pipe_name_bg)
                    .ok();
                if !connected {
                    continue;
                }
                let hello_conn = Arc::clone(&hello_c);
                let inv_conn = Arc::clone(&inv_c);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = tokio::io::split(pipe);
                    let mut reader = BufReader::new(read_half);
                    let Ok(Some(line)) = read_bounded_ndjson_line_buf(&mut reader, 65_536).await
                    else {
                        return;
                    };
                    let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                        return;
                    };
                    match frame.get("op").and_then(Value::as_str) {
                        Some("hello") => {
                            hello_conn.fetch_add(1, Ordering::SeqCst);
                            let _ = write_ndjson_value(
                                &mut write_half,
                                &json!({
                                    "v": IPC_PROTOCOL_VERSION,
                                    "ok": false,
                                    "fallback": true,
                                    "error": "simulated fallback"
                                }),
                            )
                            .await;
                        }
                        Some("InvalidatePaths") => {
                            if let (Some(cwd_s), Some(raw)) = (
                                frame.get("cwd").and_then(Value::as_str),
                                frame.get("paths").and_then(Value::as_array),
                            ) && let Ok(paths) =
                                extract_validated_invalidate_paths(std::path::Path::new(cwd_s), raw)
                            {
                                WorkspaceEngine::global().invalidate_paths(&paths);
                                inv_conn.lock().push(paths);
                            }
                            let _ = write_ndjson_value(
                                &mut write_half,
                                &json!({"v": IPC_PROTOCOL_VERSION, "ok": true}),
                            )
                            .await;
                        }
                        _ => {}
                    }
                });
            }
        });

        let cwd_str = ws.to_string_lossy().into_owned();
        let services = EditServices::default();

        // 1. `--no-ipc` skips both forwarding and invalidation.
        let no_ipc_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--no-ipc"]),
            Some(r#"{"edits":[{"path":"a.txt","hunks":[{"target":"alpha","replacement":"alpha_no_ipc"}]}]}"#),
            &services,
            Some(&ipc_dir),
            false,
        )
        .await
        .expect("no-ipc apply ok");
        assert_eq!(no_ipc_res.exit_code, 0, "stderr: {}", no_ipc_res.stderr);
        assert_eq!(hello_count.load(Ordering::SeqCst), 0);
        assert!(invalidated_paths.lock().is_empty());
        assert!(ast_cache.get_outline_canonical(&canon_a, fp_a).is_some());

        let fp_after_no_ipc = FileFingerprint::from_path(&canon_a).expect("stat a2");
        ast_cache.put_outline_canonical(
            &canon_a,
            fp_after_no_ipc,
            Arc::from("alpha_no_ipc\n"),
            Arc::from([]),
        );

        // 2. `--dry-run` without dir policy tries IPC hello, falls back locally, and skips invalidation.
        let dry_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str, "--dry-run"]),
            Some(r#"{"edits":[{"path":"a.txt","hunks":[{"target":"alpha_no_ipc","replacement":"alpha_dry"}]}]}"#),
            &services,
            Some(&ipc_dir),
            false,
        )
        .await
        .expect("dry-run apply ok");
        assert_eq!(dry_res.exit_code, 0, "stderr: {}", dry_res.stderr);
        assert_eq!(hello_count.load(Ordering::SeqCst), 1);
        assert!(invalidated_paths.lock().is_empty());
        assert!(
            ast_cache
                .get_outline_canonical(&canon_a, fp_after_no_ipc)
                .is_some()
        );

        // 3. Normal write without dir policy falls back locally and sends InvalidatePaths to IPC.
        let fallback_res = run_apply_cli_with_services_and_ipc_dir(
            &vec_s(&["--cwd", &cwd_str]),
            Some(r#"{"edits":[{"path":"a.txt","hunks":[{"target":"alpha_no_ipc","replacement":"alpha_fallback"}]}]}"#),
            &services,
            Some(&ipc_dir),
            false,
        )
        .await
        .expect("fallback apply ok");
        assert_eq!(fallback_res.exit_code, 0, "stderr: {}", fallback_res.stderr);
        assert_eq!(hello_count.load(Ordering::SeqCst), 2);
        assert_eq!(
            fs::read_to_string(&file_a).expect("read a"),
            "alpha_fallback\n"
        );
        assert_eq!(
            invalidated_paths.lock().len(),
            1,
            "local fallback write without dir policy must notify resident IPC cache"
        );
        assert!(
            ast_cache
                .get_outline_canonical(&canon_a, fp_after_no_ipc)
                .is_none(),
            "resident IPC cache must be invalidated after local fallback write"
        );

        cancel.cancel();
        let _ = server_task.await;
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn apply_cli_validates_inline_bool_flags_and_rejects_invalid_values() {
        let base =
            std::env::temp_dir().join(format!("agyrs-apply-cli-bools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("mkdir base");
        let cwd_str = base.to_string_lossy().into_owned();
        let stdin_all_true = r#"{"dry_run":true,"best_effort":true,"show_diff":true,"rollback_on_verify_fail":true,"strict_rev":true,"edits":[{"path":"a.txt","create":"hi"}]}"#;
        let stdin_plain = r#"{"edits":[{"path":"a.txt","create":"hi"}]}"#;

        // 1. Bare switches and `=true`/`=1` enable flags cleanly.
        let PrepareApplyOutcome::Ready(enabled) = prepare_apply_cli(
            &vec_s(&[
                "--cwd",
                &cwd_str,
                "--dry-run=true",
                "--best-effort=1",
                "--show-diff",
                "--verify",
                "echo ok",
                "--rollback-on-verify-fail=TRUE",
                "--strict-rev=1",
                "--no-syntax-check",
            ]),
            Some(stdin_plain),
            true,
        )
        .await
        .expect("bool true flags ok") else {
            panic!("expected Ready");
        };
        assert!(enabled.request.dry_run);
        assert!(enabled.request.best_effort);
        assert!(enabled.request.show_diff);
        assert!(enabled.request.rollback_on_verify_fail);
        assert!(enabled.request.strict_rev);
        assert_eq!(enabled.request.syntax_check, SyntaxCheckMode::Off);
        assert_eq!(enabled.ipc_payload.get("dry_run"), Some(&json!(true)));
        assert_eq!(enabled.ipc_payload.get("best_effort"), Some(&json!(true)));
        assert_eq!(enabled.ipc_payload.get("show_diff"), Some(&json!(true)));
        assert_eq!(
            enabled.ipc_payload.get("rollback_on_verify_fail"),
            Some(&json!(true))
        );
        assert_eq!(enabled.ipc_payload.get("strict_rev"), Some(&json!(true)));

        // 2. `=false`/`=0` explicitly disable flags and override JSON true values.
        let PrepareApplyOutcome::Ready(disabled) = prepare_apply_cli(
            &vec_s(&[
                "--cwd",
                &cwd_str,
                "--dry-run=false",
                "--best-effort=0",
                "--show-diff=False",
                "--rollback-on-verify-fail=0",
                "--strict-rev=false",
            ]),
            Some(stdin_all_true),
            true,
        )
        .await
        .expect("bool false flags ok") else {
            panic!("expected Ready");
        };
        assert!(!disabled.request.dry_run);
        assert!(!disabled.request.best_effort);
        assert!(!disabled.request.show_diff);
        assert!(!disabled.request.rollback_on_verify_fail);
        assert!(!disabled.request.strict_rev);
        assert_eq!(disabled.ipc_payload.get("dry_run"), Some(&json!(false)));
        assert_eq!(disabled.ipc_payload.get("best_effort"), Some(&json!(false)));
        assert_eq!(disabled.ipc_payload.get("show_diff"), Some(&json!(false)));
        assert_eq!(
            disabled.ipc_payload.get("rollback_on_verify_fail"),
            Some(&json!(false))
        );
        assert_eq!(disabled.ipc_payload.get("strict_rev"), Some(&json!(false)));

        // 3. `--dry-run=false` overrides JSON dry_run=true during verify permission check.
        let verify_stdin =
            r#"{"dry_run":true,"verify":"echo ok","edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Immediate(blocked) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--dry-run=false"]),
            Some(verify_stdin),
            false,
        )
        .await
        .expect("immediate tool error expected") else {
            panic!("expected Immediate");
        };
        assert_eq!(blocked.exit_code, 1);
        assert!(
            blocked.stderr.contains("Command execution is disabled"),
            "stderr: {}",
            blocked.stderr
        );

        // 4. Invalid boolean values and inline values on `--no-syntax-check` return exit 2.
        for bad_flag in [
            "--dry-run=maybe",
            "--best-effort=",
            "--show-diff=2",
            "--rollback-on-verify-fail=yes",
            "--no-syntax-check=false",
            "--no-syntax-check=true",
        ] {
            let err = prepare_apply_cli(
                &vec_s(&["--cwd", &cwd_str, bad_flag]),
                Some(stdin_plain),
                true,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("expected usage error for {bad_flag}"));
            assert_eq!(err.exit_code, 2, "flag={bad_flag}, stderr={}", err.stderr);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn apply_cli_bool_dry_run_bypasses_verify_denial_and_string_dry_run_is_rejected() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-apply-cli-bool-dry-run-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("mkdir base");
        let cwd_str = base.to_string_lossy().into_owned();

        // Boolean `true` and `--dry-run=true` under `--profile code` (`command_execution_allowed = false`)
        // bypass verify denial and produce Ready / clean dry-run execution.
        let code_services = EditServices::default().with_command_execution(false);
        for (args, payload) in [
            (
                vec_s(&["--cwd", &cwd_str]),
                r#"{"dry_run":true,"verify":"echo ok","edits":[{"path":"a.txt","create":"hi"}]}"#,
            ),
            (
                vec_s(&["--cwd", &cwd_str, "--dry-run=true"]),
                r#"{"verify":"echo ok","edits":[{"path":"a.txt","create":"hi"}]}"#,
            ),
        ] {
            let PrepareApplyOutcome::Ready(ready) = prepare_apply_cli(&args, Some(payload), false)
                .await
                .expect("bool dry_run=true prepare ok")
            else {
                panic!("expected Ready for args={args:?}");
            };
            assert!(ready.request.dry_run);

            let mut no_ipc_args = args.clone();
            no_ipc_args.push("--no-ipc".to_string());
            let cli_out = run_apply_cli_with_services_and_ipc_dir(
                &no_ipc_args,
                Some(payload),
                &code_services,
                None,
                false,
            )
            .await
            .expect("cli outcome");
            assert_eq!(cli_out.exit_code, 0, "stderr={}", cli_out.stderr);
            assert!(
                !cli_out.stderr.contains("Command execution is disabled"),
                "dry_run=true CLI must bypass verify denial, stderr={}",
                cli_out.stderr
            );
            assert!(!base.join("a.txt").exists());
        }

        // String `"true"`, `"false"`, `"yes"`, and `--dry-run=false` do not bypass verify denial
        // under `--profile code`, and `"dry_run": "true"` fails consistently with `must be a boolean`
        // when command execution is enabled.
        for (args, raw_dry) in [
            (vec_s(&["--cwd", &cwd_str]), r#""true""#),
            (vec_s(&["--cwd", &cwd_str]), r#""false""#),
            (vec_s(&["--cwd", &cwd_str]), r#""yes""#),
            (vec_s(&["--cwd", &cwd_str, "--dry-run=false"]), "true"),
        ] {
            let payload = format!(
                r#"{{"dry_run":{raw_dry},"verify":"echo ok","edits":[{{"path":"a.txt","create":"hi"}}]}}"#
            );
            let PrepareApplyOutcome::Immediate(blocked) =
                prepare_apply_cli(&args, Some(&payload), false)
                    .await
                    .expect("immediate permission denial expected")
            else {
                panic!("expected Immediate for args={args:?}, dry_run={raw_dry}");
            };
            assert_eq!(blocked.exit_code, 1);
            assert!(
                blocked.stderr.contains("Command execution is disabled"),
                "args={args:?}, dry_run={raw_dry}, stderr={}",
                blocked.stderr
            );
        }

        let str_payload =
            r#"{"dry_run":"true","verify":"echo ok","edits":[{"path":"a.txt","create":"hi"}]}"#;
        let PrepareApplyOutcome::Immediate(type_err) =
            prepare_apply_cli(&vec_s(&["--cwd", &cwd_str]), Some(str_payload), true)
                .await
                .expect("string dry_run type rejection expected")
        else {
            panic!("expected Immediate type error for string dry_run");
        };
        assert_eq!(type_err.exit_code, 1);
        assert!(
            type_err.stderr.contains("'dry_run' must be a boolean"),
            "stderr={}",
            type_err.stderr
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn apply_cli_merges_overrides_before_json_validation_and_budgeting() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-apply-cli-merge-order-{}",
            std::process::id()
        ));
        let sub = base.join("sub");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sub).expect("mkdir sub");
        let cwd_str = base.to_string_lossy().into_owned();

        // 1. JSON provides `verify_cwd`, CLI provides `--verify`.
        let PrepareApplyOutcome::Ready(merged_verify) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--verify", "cargo test"]),
            Some(r#"{"verify_cwd":"sub","edits":[{"path":"a.txt","create":"hi"}]}"#),
            true,
        )
        .await
        .expect("json verify_cwd + cli --verify must succeed") else {
            panic!("expected Ready");
        };
        assert_eq!(
            merged_verify
                .request
                .verify
                .as_ref()
                .map(|v| (v.command.as_str(), v.cwd.as_deref())),
            Some(("cargo test", Some("sub")))
        );

        // 2. CLI `--syntax-check` and `--verify-timeout-ms` override invalid JSON values before parse.
        let PrepareApplyOutcome::Ready(overridden_invalid) = prepare_apply_cli(
            &vec_s(&[
                "--cwd",
                &cwd_str,
                "--syntax-check",
                "strict",
                "--verify-timeout-ms",
                "30000",
            ]),
            Some(
                r#"{"verify":"echo ok","syntax_check":"bogus","verify_timeout_ms":9999999,"edits":[{"path":"a.txt","create":"hi"}]}"#,
            ),
            true,
        )
        .await
        .expect("cli overrides must win over invalid JSON values") else {
            panic!("expected Ready");
        };
        assert_eq!(
            overridden_invalid.request.syntax_check,
            SyntaxCheckMode::Strict
        );
        assert_eq!(overridden_invalid.request.verify_timeout_ms, Some(30_000));

        // 3. Smaller CLI `--max-verify-chars` does not let large JSON `max_verify_chars` raise default max_bytes.
        let baseline_max_bytes = CommonCliFlags::new().runtime_config().inline_max_bytes;
        let PrepareApplyOutcome::Ready(shrunk_mvc) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--max-verify-chars", "3000"]),
            Some(r#"{"verify":"echo ok","max_verify_chars":20000,"edits":[{"path":"a.txt","create":"hi"}]}"#),
            true,
        )
        .await
        .expect("cli max-verify-chars override must succeed") else {
            panic!("expected Ready");
        };
        assert_eq!(
            shrunk_mvc.runtime_cfg.inline_max_bytes,
            baseline_max_bytes.max(4_300)
        );
        assert_eq!(shrunk_mvc.request.max_verify_chars, Some(3_000));

        // 4. Legacy object `verify` + CLI `--verify-timeout-ms` avoids top-level/nested conflict.
        let PrepareApplyOutcome::Ready(legacy_timeout) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--verify-timeout-ms", "30000"]),
            Some(
                r#"{"edits":[{"path":"a.txt","create":"hi"}],"verify":{"command":"echo ok","timeout_ms":15000}}"#,
            ),
            true,
        )
        .await
        .expect("legacy verify + cli --verify-timeout-ms must succeed") else {
            panic!("expected Ready");
        };
        assert_eq!(legacy_timeout.request.verify_timeout_ms, Some(30_000));
        assert_eq!(
            legacy_timeout.ipc_payload.get("verify_timeout_ms"),
            Some(&json!(30_000))
        );

        // 5. CLI `--verify ""` reports `'verify'` (not `'verify.command'`).
        let PrepareApplyOutcome::Immediate(empty_verify) = prepare_apply_cli(
            &vec_s(&["--cwd", &cwd_str, "--verify", ""]),
            Some(r#"{"edits":[{"path":"a.txt","create":"hi"}]}"#),
            true,
        )
        .await
        .expect("immediate validation error expected") else {
            panic!("expected Immediate");
        };
        assert_eq!(empty_verify.exit_code, 1);
        assert!(
            empty_verify.stderr.contains("'verify'")
                && !empty_verify.stderr.contains("verify.command"),
            "stderr: {}",
            empty_verify.stderr
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_policy_ipc_bypass_includes_allow_outside_cwd() {
        assert!(!should_bypass_ipc_for_dir_policy(false, false, false));
        assert!(should_bypass_ipc_for_dir_policy(false, false, true));
        assert!(should_bypass_ipc_for_dir_policy(true, false, false));
        assert!(should_bypass_ipc_for_dir_policy(false, true, false));
    }

    #[tokio::test]
    async fn apply_cli_accepts_format_and_session_id_and_gates_format_permission() {
        let base =
            std::env::temp_dir().join(format!("agyrs-apply-format-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("mkdir");
        fs::write(base.join("a.txt"), "old\n").expect("write");
        let cwd = base.to_string_lossy().into_owned();

        let PrepareApplyOutcome::Ready(ready) = prepare_apply_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--path",
                "a.txt",
                "--target",
                "old",
                "--replacement",
                "new",
                "--format",
                "--session-id",
                "cli-sess-1",
            ]),
            None,
            true,
        )
        .await
        .expect("prepare_apply_cli ready") else {
            panic!("expected Ready");
        };
        assert!(ready.request.format);
        assert_eq!(ready.request.session_id.as_deref(), Some("cli-sess-1"));
        assert_eq!(ready.ipc_payload.get("format"), Some(&json!(true)));
        assert_eq!(
            ready.ipc_payload.get("session_id"),
            Some(&json!("cli-sess-1"))
        );

        let PrepareApplyOutcome::Immediate(denied) = prepare_apply_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--path",
                "a.txt",
                "--target",
                "old",
                "--replacement",
                "new",
                "--format",
            ]),
            None,
            false,
        )
        .await
        .expect("prepare_apply_cli denied outcome") else {
            panic!("expected Immediate denial");
        };
        assert_eq!(denied.exit_code, 1);
        assert!(denied.stderr.contains("format"), "stderr={}", denied.stderr);

        let _ = fs::remove_dir_all(&base);
    }
}
