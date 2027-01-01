//! Shared flag parsing, cwd resolution, bounded JSON input, and shell quoting helpers.

use agyrs_core::ToolOutput;
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::encoding::{RequestedEncoding, normalize_requested_encoding};
use agyrs_core::limits::{MCP_CALL_BUDGET_SEC, MIN_INLINE_MAX_BYTES, resolve_inline_max_bytes};
use agyrs_core::paths::{resolve_checked_path, resolve_path, validate_existing_dir};
use serde_json::{Map, Value, json};
use std::fmt::Display;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tokio::io::AsyncReadExt;

pub(crate) const CLI_JSON_STDIN_CAP: usize = 16 * 1024 * 1024;
pub(crate) const CLI_MAX_BYTES_CEILING: usize = 1_024 * 1_024;

/// Exit codes: `0` = success, `1` = tool failure (including validation), `2` = CLI usage or parsing error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            exit_code: 0,
            stdout: text.into(),
            stderr: String::new(),
        }
    }

    pub fn tool_err(text: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            stdout: String::new(),
            stderr: text.into(),
        }
    }

    pub fn usage_err(text: impl Into<String>) -> Self {
        Self {
            exit_code: 2,
            stdout: String::new(),
            stderr: text.into(),
        }
    }

    pub(crate) fn from_tool_output(out: ToolOutput) -> Self {
        if out.is_error {
            Self::tool_err(out.text)
        } else {
            Self::ok(out.text)
        }
    }
}

pub(crate) struct CommonCliFlags {
    pub cwd: Option<String>,
    pub max_chars: Option<usize>,
    pub max_bytes: usize,
    pub max_bytes_explicit: bool,
    pub timeout_secs: u64,
    pub json_file: Option<String>,
    pub json_stdin: bool,
    pub no_ipc: bool,
}

impl Default for CommonCliFlags {
    fn default() -> Self {
        Self::new()
    }
}

impl CommonCliFlags {
    pub(crate) fn new() -> Self {
        Self {
            cwd: None,
            max_chars: None,
            max_bytes: resolve_inline_max_bytes(None),
            max_bytes_explicit: false,
            timeout_secs: MCP_CALL_BUDGET_SEC,
            json_file: None,
            json_stdin: false,
            no_ipc: false,
        }
    }

    pub(crate) fn raise_default_max_bytes(&mut self, needed: usize) {
        if !self.max_bytes_explicit {
            self.max_bytes = self.max_bytes.max(needed).min(CLI_MAX_BYTES_CEILING);
        }
    }

    pub(crate) fn raise_default_max_bytes_for_json_max_chars(
        &mut self,
        payload: &Map<String, Value>,
    ) {
        if self.max_chars.is_none()
            && let Some(mc) = extract_json_positive_usize(payload.get("max_chars"))
            && mc <= CLI_MAX_BYTES_CEILING
        {
            self.raise_default_max_bytes(mc);
        }
    }

    /// Merge flags and JSON before checking the effective byte cap for local and IPC calls.
    pub(super) fn lsp_runtime_config(
        &mut self,
        payload: &mut Map<String, Value>,
    ) -> Result<ToolRuntimeConfig, CliOutcome> {
        self.raise_default_max_bytes_for_json_max_chars(payload);
        insert_opt(payload, "max_chars", self.max_chars);
        let cfg = self.runtime_config();
        if let Some(value) = payload.get("max_chars").filter(|v| !v.is_null()) {
            let chars = value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    CliOutcome::usage_err("Error: 'max_chars' must be an unsigned integer.")
                })?;
            crate::lsp_tools::check_inline_chars(Some(chars), cfg.inline_max_bytes)
                .map_err(CliOutcome::usage_err)?;
        }
        Ok(cfg)
    }

    pub(crate) fn runtime_config(&self) -> ToolRuntimeConfig {
        let effective_max_bytes = if self.max_bytes_explicit {
            self.max_bytes
        } else {
            self.max_bytes
                .max(self.max_chars.unwrap_or(0))
                .min(CLI_MAX_BYTES_CEILING)
        };
        ToolRuntimeConfig {
            inline_max_bytes: effective_max_bytes,
            call_timeout_secs: self.timeout_secs,
            ..ToolRuntimeConfig::default()
        }
    }

    pub(crate) fn try_parse_flag(
        &mut self,
        flag: &str,
        inline_val: Option<&str>,
        args: &[String],
        idx: &mut usize,
        allow_max_chars: bool,
        allow_timeout: bool,
    ) -> Result<bool, CliOutcome> {
        match flag {
            "--cwd" => {
                self.cwd = Some(take_value(args, idx, inline_val, "--cwd")?);
                Ok(true)
            }
            "--max-chars" if allow_max_chars => {
                self.max_chars = Some(take_int_flag(
                    args,
                    idx,
                    inline_val,
                    "--max-chars",
                    1,
                    CLI_MAX_BYTES_CEILING,
                )?);
                Ok(true)
            }
            "--max-bytes" => {
                self.max_bytes = take_int_flag(
                    args,
                    idx,
                    inline_val,
                    "--max-bytes",
                    MIN_INLINE_MAX_BYTES,
                    CLI_MAX_BYTES_CEILING,
                )?;
                self.max_bytes_explicit = true;
                Ok(true)
            }
            "--timeout" if allow_timeout => {
                self.timeout_secs = take_int_flag(args, idx, inline_val, "--timeout", 1, 600)?;
                Ok(true)
            }
            "--json-file" => {
                self.json_file = Some(take_value(args, idx, inline_val, "--json-file")?);
                Ok(true)
            }
            "--json-stdin" => {
                reject_inline_flag_value("--json-stdin", inline_val)?;
                self.json_stdin = true;
                Ok(true)
            }
            "--no-ipc" => {
                reject_inline_flag_value("--no-ipc", inline_val)?;
                self.no_ipc = true;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn wants_json(&self, has_positionals: bool, stdin_override: Option<&str>) -> bool {
        self.json_file.is_some()
            || self.json_stdin
            || (!has_positionals && stdin_override.is_some())
    }

    pub(crate) async fn load_json_object(
        &self,
        stdin_override: Option<&str>,
        subcmd: &str,
        array_wrap_key: Option<&str>,
        single_obj_wrap: Option<(&str, &str)>,
        type_err_msg: &str,
    ) -> Result<(Map<String, Value>, Option<String>), CliOutcome> {
        let val = load_json_payload(
            self.json_file.as_deref(),
            self.json_stdin,
            stdin_override,
            subcmd,
        )
        .await?;
        let map = match val {
            Value::Object(mut map) => {
                if let Some((wrap_key, marker_key)) = single_obj_wrap
                    && !map.contains_key(wrap_key)
                    && map.contains_key(marker_key)
                {
                    let mut wrapped = Map::new();
                    if let Some(cwd_val) = map.remove("cwd") {
                        wrapped.insert("cwd".to_string(), cwd_val);
                    }
                    if let Some(mc_val) = map.remove("max_chars") {
                        wrapped.insert("max_chars".to_string(), mc_val);
                    }
                    wrapped.insert(wrap_key.to_string(), Value::Array(vec![Value::Object(map)]));
                    wrapped
                } else {
                    map
                }
            }
            Value::Array(arr) if array_wrap_key.is_some() => {
                let mut map = Map::new();
                map.insert(
                    array_wrap_key.unwrap_or_default().to_string(),
                    Value::Array(arr),
                );
                map
            }
            _ => return Err(CliOutcome::usage_err(type_err_msg)),
        };
        let json_cwd = map.get("cwd").and_then(Value::as_str).map(str::to_string);
        Ok((map, json_cwd))
    }
}

pub(crate) fn extract_json_positive_usize(val: Option<&Value>) -> Option<usize> {
    let Value::Number(n) = val? else {
        return None;
    };
    if let Some(u) = n.as_u64()
        && u >= 1
    {
        return usize::try_from(u).ok();
    }
    if let Some(f) = n.as_f64()
        && f.is_finite()
        && f >= 1.0
        && f.fract() == 0.0
        && f <= usize::MAX as f64
    {
        return Some(f as usize);
    }
    None
}

pub(crate) fn unknown_option_error(subcmd: &str, flag: &str) -> CliOutcome {
    let hint = mcp_camel_flag_hint(subcmd, flag);
    let msg = match hint {
        Some(h) => format!(
            "Error: unknown option '{flag}' for `{subcmd}`. {h} Run `agyrs {subcmd} --help`."
        ),
        None => {
            format!("Error: unknown option '{flag}' for `{subcmd}`. Run `agyrs {subcmd} --help`.")
        }
    };
    CliOutcome::usage_err(msg)
}

pub(crate) fn mcp_camel_flag_hint(subcmd: &str, flag: &str) -> Option<&'static str> {
    match flag {
        "--maxChars" | "--max_chars"
            if matches!(
                subcmd,
                "search"
                    | "outline"
                    | "read"
                    | "verify"
                    | "analyze"
                    | "diff-impact"
                    | "dep-graph"
                    | "affected-tests"
                    | "refs"
                    | "pack"
                    | "diagnostics"
                    | "semantic-refs"
            ) =>
        {
            Some("Hint: MCP field 'max_chars' maps to CLI flag '--max-chars'.")
        }
        "--maxChars" | "--max_chars" if subcmd == "apply" => {
            Some("Hint: `apply` uses '--max-verify-chars <N>' or '--max-bytes <N>'.")
        }
        "--maxChars" | "--max_chars" if subcmd == "snapshot" => {
            Some("Hint: `snapshot` uses '--max-bytes <N>'.")
        }
        "--maxChars" | "--max_chars" if subcmd == "checkpoint" => {
            Some("Hint: `checkpoint` uses '--max-bytes <N>'.")
        }
        "--maxBytes" | "--max_bytes" if subcmd == "verify-delta" => {
            Some("Hint: omit the byte limit for verify-delta.")
        }
        "--maxBytes" | "--max_bytes" => Some("Hint: use '--max-bytes'."),
        "--toolSummary" | "--tool_summary" => {
            Some("Hint: 'toolSummary' is MCP-only metadata; omit it in CLI.")
        }
        "--queries" if subcmd == "search" => {
            Some("Hint: pass batch queries JSON via --json-stdin or --json-file <FILE>.")
        }
        "--edits" if subcmd == "apply" => {
            Some("Hint: pass edits JSON via --json-stdin or --json-file <FILE>.")
        }
        "--slices" if subcmd == "read" => Some(
            "Hint: pass slice locators as positional arguments or via --json-stdin / --json-file <FILE>.",
        ),
        "--paths"
            if matches!(
                subcmd,
                "outline"
                    | "analyze"
                    | "diff-impact"
                    | "dep-graph"
                    | "affected-tests"
                    | "refs"
                    | "pack"
            ) =>
        {
            Some(
                "Hint: pass paths as positional arguments or via --json-stdin / --json-file <FILE>.",
            )
        }
        "--paths" if subcmd == "checkpoint" => Some(
            "Hint: use repeatable '--path <FILE>' (or pass JSON via --json-stdin / --json-file <FILE>).",
        ),
        "-p" | "--path"
            if matches!(
                subcmd,
                "outline" | "diff-impact" | "dep-graph" | "affected-tests" | "read"
            ) =>
        {
            Some(
                "Hint: pass paths as positional arguments or via --json-stdin / --json-file <FILE>.",
            )
        }
        "-p" if matches!(subcmd, "apply" | "checkpoint") => Some("Hint: use '--path <FILE>'."),
        "--outputMode" | "--output_mode" if subcmd == "search" => {
            Some("Hint: use '-m' / '--mode'.")
        }
        "--fileType" | "--file_type" if subcmd == "search" => Some("Hint: use '--file-type'."),
        "--sortBy" | "--sort_by" if subcmd == "search" => Some("Hint: use '--sort'."),
        "--caseSensitive" | "--case_sensitive" if subcmd == "search" => {
            Some("Hint: use '--case-sensitive' (-s) or '--ignore-case' (-i).")
        }
        "--contextLines" | "--context_lines" if matches!(subcmd, "search" | "read") => {
            Some("Hint: use '-C' / '--context'.")
        }
        "--maxResults" | "--max_results" if matches!(subcmd, "search" | "refs" | "analyze") => {
            Some("Hint: use '--max-results'.")
        }
        "--maxLineChars" | "--max_line_chars" if subcmd == "search" => {
            Some("Hint: use '--max-line-chars'.")
        }
        "--maxDepth" | "--max_depth" if subcmd == "search" => Some("Hint: use '--max-depth'."),
        "--includeIgnored" | "--include_ignored" if subcmd == "search" => {
            Some("Hint: use '--include-ignored'.")
        }
        "--withStats" | "--with_stats" if subcmd == "search" => Some("Hint: use '--with-stats'."),
        "--wordBoundary" | "--word_boundary" if subcmd == "search" => {
            Some("Hint: use '-w' / '--word'.")
        }
        "--enclosingRole" | "--enclosing_role" if subcmd == "search" => Some("Hint: use '--role'."),
        "--definitionBody" | "--definition_body" if subcmd == "search" => {
            Some("Hint: use '--definition-body'.")
        }
        "--excludeComments" | "--exclude_comments" if subcmd == "search" => {
            Some("Hint: use '--no-comments' (or '--code-only').")
        }
        "--excludeStrings" | "--exclude_strings" if subcmd == "search" => {
            Some("Hint: use '--no-strings' (or '--code-only').")
        }
        "--exportedOnly" | "--exported_only" if subcmd == "outline" => {
            Some("Hint: use '-e' / '--exported'.")
        }
        "--exportedOnly" | "--exported_only" | "--exported-only" | "--all-symbols"
            if subcmd == "analyze" =>
        {
            Some(
                "Hint: analyze has no export filter. Use 'agyrs outline --exported <PATH>' for exported symbols.",
            )
        }
        "--skeletonFallback" | "--skeleton_fallback" if subcmd == "read" => {
            Some("Hint: use '--skeleton-fallback'.")
        }
        "--sessionId" | "--session_id" if matches!(subcmd, "apply" | "checkpoint") => {
            Some("Hint: use '--session-id <ID>'.")
        }
        "--dryRun" | "--dry_run" if matches!(subcmd, "apply" | "checkpoint") => {
            Some("Hint: use '--dry-run'.")
        }
        "--read-only" if subcmd == "apply" => Some(
            "Hint: use '--dry-run' to preview edits without committing them, or '--read-only-dir <DIR>' to guard a directory.",
        ),
        "--bestEffort" | "--best_effort" if subcmd == "apply" => Some("Hint: use '--best-effort'."),
        "--showDiff" | "--show_diff" if subcmd == "apply" => Some("Hint: use '--show-diff'."),
        "--syntaxCheck" | "--syntax_check" if subcmd == "apply" => {
            Some("Hint: use '--syntax-check <off|warn|strict>'.")
        }
        "--rollbackOnVerifyFail" | "--rollback_on_verify_fail" if subcmd == "apply" => {
            Some("Hint: use '--rollback-on-verify-fail'.")
        }
        "--strictRev" | "--strict_rev" if subcmd == "apply" => Some("Hint: use '--strict-rev'."),
        "--verifyCwd" | "--verify_cwd" if subcmd == "apply" => {
            Some("Hint: use '--verify-cwd <DIR>'.")
        }
        "--verifyShell" | "--verify_shell" if subcmd == "apply" => {
            Some("Hint: use '--verify-shell <SHELL>'.")
        }
        "--verifyForegroundWaitMs" | "--verify_foreground_wait_ms" if subcmd == "apply" => {
            Some("Hint: use '--verify-foreground-wait-ms <MS>'.")
        }
        "--verify-timeout" | "--verifyTimeoutSec" | "--verifyTimeoutMs" | "--verify_timeout_ms"
            if subcmd == "apply" =>
        {
            Some("Hint: use '--verify-timeout-ms <MS>'.")
        }
        "--maxVerifyChars" | "--max_verify_chars" if subcmd == "apply" => {
            Some("Hint: use '--max-verify-chars <N>'.")
        }
        "--withTests" | "--with_tests" if matches!(subcmd, "diff-impact" | "analyze") => {
            Some("Hint: use '--with-tests'.")
        }
        "--withCallers" | "--with_callers" if matches!(subcmd, "diff-impact" | "analyze") => {
            Some("Hint: use '--with-callers' or '--no-callers'.")
        }
        "--maxCallersPerSymbol" | "--max_callers_per_symbol"
            if matches!(subcmd, "diff-impact" | "analyze") =>
        {
            Some("Hint: use '--max-callers <N>'.")
        }
        "--detectCycles" | "--detect_cycles" | "--detect-cycles"
            if matches!(subcmd, "dep-graph" | "analyze") =>
        {
            Some("Hint: use '--cycles' or '--no-cycles'.")
        }
        "--includeExternal" | "--include_external" if matches!(subcmd, "dep-graph" | "analyze") => {
            Some("Hint: use '--external'.")
        }
        "--defFile" | "--def_file" if matches!(subcmd, "refs" | "analyze") => {
            Some("Hint: use '--def-file <FILE>'.")
        }
        "--includeImports" | "--include_imports" if matches!(subcmd, "refs" | "analyze") => {
            Some("Hint: use '--imports' or '--no-imports'.")
        }
        "--maxFiles" | "--max_files" if matches!(subcmd, "pack" | "analyze") => {
            Some("Hint: use '--max-files <N>'.")
        }
        "--excludeTests" | "--exclude_tests"
            if matches!(subcmd, "search" | "dep-graph" | "refs" | "pack" | "analyze") =>
        {
            Some("Hint: use '--exclude-tests'.")
        }
        "--fromDeps" | "--from_deps" if subcmd == "analyze" => {
            Some("Hint: use '--from-deps[=<N>]' with pack_context.")
        }
        "--fromDeps" | "--from_deps" if subcmd == "pack" => {
            Some("Hint: use '--from-deps[=<N>]' or '--deps'.")
        }
        "--includeRdeps" | "--include_rdeps" if matches!(subcmd, "pack" | "analyze") => {
            Some("Hint: use '--include-rdeps'.")
        }
        "--lineNumbers" | "--line_numbers" if matches!(subcmd, "pack" | "analyze") => {
            Some("Hint: use '--line-numbers' or '--no-line-numbers'.")
        }
        "--gitTimeoutMs" | "--git_timeout_ms" if subcmd == "snapshot" => {
            Some("Hint: use '--git-timeout-ms <MS>'.")
        }
        "--stablePrefix" | "--stable_prefix" if subcmd == "snapshot" => {
            Some("Hint: use '--stable-prefix'.")
        }
        _ => None,
    }
}

pub fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if let Some((k, v)) = arg.split_once('=')
        && k.starts_with('-')
    {
        return (k, Some(v));
    }
    (arg, None)
}

pub(crate) fn parse_cli_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "expected a boolean value (true/false/1/0, got {raw:?})"
        )),
    }
}

/// Parses a switch flag that optionally accepts `=true`/`=1` or `=false`/`=0`.
pub(crate) fn parse_inline_bool_flag(
    flag: &str,
    inline_val: Option<&str>,
) -> Result<bool, CliOutcome> {
    let Some(raw) = inline_val else {
        return Ok(true);
    };
    parse_cli_bool(raw).map_err(|_| {
        CliOutcome::usage_err(format!(
            "Error: option '{flag}' expects a boolean value (true/false/1/0, got {raw:?})."
        ))
    })
}

/// Rejects an inline `=VALUE` suffix on pure switch/negation flags.
pub(crate) fn reject_inline_flag_value(
    flag: &str,
    inline_val: Option<&str>,
) -> Result<(), CliOutcome> {
    if inline_val.is_some() {
        return Err(CliOutcome::usage_err(format!(
            "Error: option '{flag}' does not take a value."
        )));
    }
    Ok(())
}

pub(crate) fn take_value(
    args: &[String],
    idx: &mut usize,
    inline_val: Option<&str>,
    flag_name: &str,
) -> Result<String, CliOutcome> {
    if let Some(v) = inline_val {
        return Ok(v.to_string());
    }
    *idx += 1;
    args.get(*idx).cloned().ok_or_else(|| {
        CliOutcome::usage_err(format!("Error: option '{flag_name}' requires a value."))
    })
}

pub(crate) fn parse_ranged_int<T>(raw: &str, flag_name: &str, min: T, max: T) -> Result<T, String>
where
    T: FromStr + Ord + Display,
{
    let parsed = raw
        .trim()
        .parse::<T>()
        .map_err(|_| format!("option '{flag_name}' expects an integer (got {raw:?})"))?;
    if !(&min..=&max).contains(&&parsed) {
        return Err(format!(
            "option '{flag_name}' must be in range {min}..={max} (got {parsed})"
        ));
    }
    Ok(parsed)
}

pub(crate) fn parse_enum_flag<T: FromStr>(
    raw: &str,
    label: &str,
    supported: &str,
) -> Result<T, CliOutcome> {
    raw.parse::<T>().map_err(|_| {
        CliOutcome::usage_err(format!(
            "Error: invalid {label} '{raw}' (supported: {supported})."
        ))
    })
}

pub(crate) fn take_int_flag<T>(
    args: &[String],
    idx: &mut usize,
    inline_val: Option<&str>,
    flag_name: &str,
    min: T,
    max: T,
) -> Result<T, CliOutcome>
where
    T: FromStr + Ord + Display,
{
    let raw = take_value(args, idx, inline_val, flag_name)?;
    parse_ranged_int(&raw, flag_name, min, max)
        .map_err(|msg| CliOutcome::usage_err(format!("Error: {msg}.")))
}

pub(crate) fn take_enum_flag<T: FromStr>(
    args: &[String],
    idx: &mut usize,
    inline_val: Option<&str>,
    flag_name: &str,
    label: &str,
    supported: &str,
) -> Result<T, CliOutcome> {
    let raw = take_value(args, idx, inline_val, flag_name)?;
    parse_enum_flag(&raw, label, supported)
}

pub(crate) fn insert_opt<T: serde::Serialize>(
    map: &mut Map<String, Value>,
    key: &str,
    val: Option<T>,
) {
    if let Some(v) = val {
        map.insert(key.to_string(), json!(v));
    }
}

pub(crate) fn insert_if_true(map: &mut Map<String, Value>, key: &str, flag: bool) {
    if flag {
        map.insert(key.to_string(), json!(true));
    }
}

pub(crate) async fn try_forward_request(
    tool: &str,
    request: &impl serde::Serialize,
    cwd: &Path,
    config: &ToolRuntimeConfig,
    no_ipc: bool,
) -> Option<CliOutcome> {
    if no_ipc {
        return None;
    }
    let mut payload = serde_json::to_value(request).ok()?;
    try_forward_cli_ipc(tool, payload.as_object_mut()?, cwd, config, false).await
}

pub(crate) fn has_write_dir_policy_flags(
    has_ro_dirs: bool,
    has_writable_dirs: bool,
    allow_outside_cwd: bool,
) -> bool {
    has_ro_dirs || has_writable_dirs || allow_outside_cwd
}

/// Returns true when process-local write directory policy env vars require bypassing resident IPC
/// so the CLI evaluates its own directory restrictions locally.
pub(crate) fn has_env_write_dir_policy() -> bool {
    has_write_dir_policy_flags(
        std::env::var_os(agyrs_edits::ENV_READ_ONLY_DIRS).is_some_and(|v| !v.is_empty()),
        std::env::var_os(agyrs_edits::ENV_WRITABLE_DIRS).is_some_and(|v| !v.is_empty()),
        agyrs_edits::is_outside_cwd_write_allowed(),
    )
}

pub(crate) async fn try_forward_cli_ipc(
    tool: &str,
    payload: &mut Map<String, Value>,
    base_cwd: &Path,
    cfg: &ToolRuntimeConfig,
    no_ipc: bool,
) -> Option<CliOutcome> {
    try_forward_cli_ipc_in_dir(tool, payload, base_cwd, cfg, no_ipc, None).await
}

pub(crate) async fn try_forward_cli_ipc_in_dir(
    tool: &str,
    payload: &mut Map<String, Value>,
    base_cwd: &Path,
    cfg: &ToolRuntimeConfig,
    no_ipc: bool,
    runtime_dir_override: Option<&Path>,
) -> Option<CliOutcome> {
    if no_ipc || crate::ipc::ipc_disabled_by_env() || !crate::ipc::is_forwardable_tool(tool) {
        return None;
    }
    payload.insert(
        "cwd".to_string(),
        Value::String(base_cwd.to_string_lossy().into_owned()),
    );
    crate::ipc::client::try_forward_tool_in_dir(
        tool,
        payload,
        base_cwd,
        cfg.inline_max_bytes,
        cfg.call_timeout_secs,
        runtime_dir_override,
    )
    .await
    .map(CliOutcome::from_tool_output)
}

pub(crate) fn parse_encoding_flag(raw: &str) -> Result<(RequestedEncoding, String), CliOutcome> {
    let normalized = normalize_requested_encoding(raw).ok_or_else(|| {
        CliOutcome::usage_err(format!(
            "Error: unsupported encoding '{raw}' (supported: auto, utf-8, utf-16le, utf-16be, gb18030, gbk)."
        ))
    })?;
    Ok((normalized, raw.trim().to_ascii_lowercase()))
}

pub(crate) fn resolve_cli_cwd(
    flag_cwd: Option<&str>,
    json_cwd: Option<&str>,
) -> Result<PathBuf, CliOutcome> {
    let proc_cwd = std::env::current_dir().map_err(|e| {
        CliOutcome::usage_err(format!("Error: failed to read current directory: {e}"))
    })?;
    let chosen = flag_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| json_cwd.map(str::trim).filter(|s| !s.is_empty()));

    let target = match chosen {
        None => proc_cwd,
        Some(raw) => resolve_checked_path(raw, &proc_cwd).map_err(|err| {
            CliOutcome::usage_err(err.replacen("Error: path ", "Error: --cwd ", 1))
        })?,
    };

    validate_existing_dir(&target, "cwd").map_err(CliOutcome::usage_err)
}

pub(super) async fn read_bounded_stdin() -> Result<String, CliOutcome> {
    let mut stdin = tokio::io::stdin();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stdin.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > CLI_JSON_STDIN_CAP {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: stdin JSON payload exceeds {} MiB limit.",
                        CLI_JSON_STDIN_CAP / (1024 * 1024)
                    )));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) => {
                return Err(CliOutcome::usage_err(format!(
                    "Error: failed to read stdin: {e}"
                )));
            }
        }
    }
    String::from_utf8(buf).map_err(|e| {
        CliOutcome::usage_err(format!("Error: stdin JSON payload is not valid UTF-8: {e}"))
    })
}

pub(crate) async fn load_json_payload(
    json_file: Option<&str>,
    use_stdin: bool,
    stdin_override: Option<&str>,
    subcmd: &str,
) -> Result<Value, CliOutcome> {
    if json_file.is_some() && use_stdin {
        return Err(CliOutcome::usage_err(
            "Error: specify either --json-file or --json-stdin, not both.",
        ));
    }

    let raw = if let Some(path_str) = json_file {
        let proc_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let abs = resolve_path(path_str, &proc_cwd);
        let bytes = tokio::fs::read(&abs).await.map_err(|e| {
            CliOutcome::usage_err(format!(
                "Error: failed to read --json-file '{}': {e}",
                abs.display()
            ))
        })?;
        if bytes.len() > CLI_JSON_STDIN_CAP {
            return Err(CliOutcome::usage_err(format!(
                "Error: --json-file exceeds {} MiB limit.",
                CLI_JSON_STDIN_CAP / (1024 * 1024)
            )));
        }
        String::from_utf8(bytes).map_err(|e| {
            CliOutcome::usage_err(format!("Error: --json-file is not valid UTF-8: {e}"))
        })?
    } else if let Some(mocked) = stdin_override {
        mocked.to_string()
    } else {
        if !use_stdin && std::io::stdin().is_terminal() {
            return Err(CliOutcome::usage_err(format!(
                "Error: '{subcmd}' expects input via --json-file <FILE> or piped stdin (--json-stdin). Run `agyrs {subcmd} --help` for usage."
            )));
        }
        read_bounded_stdin().await?
    };

    // Strip optional UTF-8 BOM (common in Windows PowerShell redirected files/pipes).
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(CliOutcome::usage_err(format!(
            "Error: empty JSON input for '{subcmd}'."
        )));
    }
    serde_json::from_str::<Value>(trimmed).map_err(|e| {
        CliOutcome::usage_err(format!("Error: invalid JSON input for '{subcmd}': {e}"))
    })
}

fn is_shell_safe_token(arg: &str) -> bool {
    !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
        })
}

pub(crate) fn join_shell_tokens(parts: &[String]) -> String {
    if parts.len() == 1 {
        return parts[0].clone();
    }
    parts
        .iter()
        .map(|arg| {
            if is_shell_safe_token(arg) {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Joins CLI tokens for `search -t git` using double quotes compatible with
/// `agyrs_core::git::tokenize_args` (which supports `\"` and `\\` inside `"..."` and
/// treats `'` literally inside double quotes, unlike POSIX `'\''`).
pub(crate) fn join_git_tokens(parts: &[String]) -> String {
    if parts.len() == 1 {
        return parts[0].clone();
    }
    parts
        .iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '\'' | '"'))
            {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::{join_git_tokens, join_shell_tokens, unknown_option_error};
    use agyrs_core::git::tokenize_args;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn join_shell_tokens_quotes_shell_metacharacters_and_preserves_single_command() {
        assert_eq!(
            join_shell_tokens(&vec_s(&["echo hi && exit 1"])),
            "echo hi && exit 1"
        );
        assert_eq!(
            join_shell_tokens(&vec_s(&[
                "cargo",
                "test",
                "--workspace",
                "src/lib.rs:10",
                "a+b=c,d@e%f",
            ])),
            "cargo test --workspace src/lib.rs:10 a+b=c,d@e%f"
        );
        assert_eq!(
            join_shell_tokens(&vec_s(&["node", "-e", "console.log(1)"])),
            "node -e 'console.log(1)'"
        );
        assert_eq!(
            join_shell_tokens(&vec_s(&["node", "-e", "console.log('hi')"])),
            "node -e 'console.log('\\''hi'\\'')'"
        );
        assert_eq!(
            join_shell_tokens(&vec_s(&[
                "echo",
                "",
                "a;b",
                "a&b",
                "a|b",
                "a<b>c",
                "$HOME",
                "`id`",
                "*.rs",
                "a?b",
                "[a]",
                "{a}",
                "~root",
                "#tag",
                "!bang",
                "\"q\"",
                "C:\\dir",
                "two words",
            ])),
            "echo '' 'a;b' 'a&b' 'a|b' 'a<b>c' '$HOME' '`id`' '*.rs' 'a?b' '[a]' '{a}' '~root' '#tag' '!bang' '\"q\"' 'C:\\dir' 'two words'"
        );
    }

    #[test]
    fn join_git_tokens_round_trips_quotes_and_escapes_via_tokenize_args() {
        assert_eq!(
            join_git_tokens(&vec_s(&["log -n 5 --oneline"])),
            "log -n 5 --oneline"
        );

        let apostrophe = vec_s(&["log", "--oneline", "--grep=don't"]);
        let joined = join_git_tokens(&apostrophe);
        assert_eq!(joined, "log --oneline \"--grep=don't\"");
        assert_eq!(
            tokenize_args(&joined).expect("tokenize apostrophe"),
            apostrophe
        );

        let complex = vec_s(&["log", "--grep", "a \"quoted\" \\ path's end\\", "-n", "5"]);
        let joined_complex = join_git_tokens(&complex);
        assert_eq!(
            tokenize_args(&joined_complex).expect("tokenize complex"),
            complex
        );

        let with_empty = vec_s(&["status", ""]);
        let joined_empty = join_git_tokens(&with_empty);
        assert_eq!(joined_empty, "status \"\"");
        assert_eq!(
            tokenize_args(&joined_empty).expect("tokenize empty"),
            vec_s(&["status"])
        );
    }

    #[tokio::test]
    async fn single_object_wrap_hoists_top_level_cwd_and_max_chars() {
        let common = super::CommonCliFlags::new();
        let (map, json_cwd) = common
            .load_json_object(
                Some(r#"{"type":"text","pattern":"foo","cwd":"D:/demo","max_chars":4000}"#),
                "search",
                Some("queries"),
                Some(("queries", "pattern")),
                "err",
            )
            .await
            .expect("load_json_object");
        assert_eq!(json_cwd.as_deref(), Some("D:/demo"));
        assert_eq!(map.get("cwd").and_then(|v| v.as_str()), Some("D:/demo"));
        assert_eq!(map.get("max_chars").and_then(|v| v.as_u64()), Some(4000));
        let q0 = map["queries"].as_array().expect("queries")[0]
            .as_object()
            .expect("query obj");
        assert!(!q0.contains_key("cwd"));
        assert!(!q0.contains_key("max_chars"));
    }

    #[test]
    fn max_chars_raises_default_max_bytes_unless_max_bytes_is_explicit() {
        let mut implicit = super::CommonCliFlags::new();
        let baseline = implicit.max_bytes;
        let args = vec_s(&["--max-chars", "20000"]);
        let mut idx = 0;
        assert!(
            implicit
                .try_parse_flag("--max-chars", None, &args, &mut idx, true, false)
                .expect("parse max-chars")
        );
        assert_eq!(
            implicit.runtime_config().inline_max_bytes,
            baseline.max(20_000)
        );

        let mut explicit = super::CommonCliFlags::new();
        let args2 = vec_s(&["--max-chars", "20000", "--max-bytes", "12000"]);
        let mut idx2 = 0;
        while idx2 < args2.len() {
            assert!(
                explicit
                    .try_parse_flag(&args2[idx2], None, &args2, &mut idx2, true, false)
                    .expect("parse flag")
            );
            idx2 += 1;
        }
        assert_eq!(explicit.runtime_config().inline_max_bytes, 12_000);
    }

    #[test]
    fn json_max_chars_raises_default_max_bytes_unless_overridden() {
        use serde_json::{Map, json};

        let mut payload = Map::new();
        payload.insert("max_chars".to_string(), json!(20_000));

        let mut implicit = super::CommonCliFlags::new();
        let baseline = implicit.max_bytes;
        implicit.raise_default_max_bytes_for_json_max_chars(&payload);
        assert_eq!(
            implicit.runtime_config().inline_max_bytes,
            baseline.max(20_000)
        );

        let mut explicit_bytes = super::CommonCliFlags::new();
        let bytes_args = vec_s(&["--max-bytes", "9800"]);
        let mut idx = 0;
        assert!(
            explicit_bytes
                .try_parse_flag("--max-bytes", None, &bytes_args, &mut idx, true, false)
                .expect("parse max-bytes")
        );
        explicit_bytes.raise_default_max_bytes_for_json_max_chars(&payload);
        assert_eq!(explicit_bytes.runtime_config().inline_max_bytes, 9_800);

        let mut explicit_chars = super::CommonCliFlags::new();
        let baseline_chars = explicit_chars.runtime_config().inline_max_bytes;
        let chars_args = vec_s(&["--max-chars", "4000"]);
        let mut idx2 = 0;
        assert!(
            explicit_chars
                .try_parse_flag("--max-chars", None, &chars_args, &mut idx2, true, false)
                .expect("parse max-chars")
        );
        explicit_chars.raise_default_max_bytes_for_json_max_chars(&payload);
        assert_eq!(
            explicit_chars.runtime_config().inline_max_bytes,
            baseline_chars.max(4_000)
        );

        for bad in [
            json!(0),
            json!(-10),
            json!("20000"),
            json!(super::CLI_MAX_BYTES_CEILING + 1),
        ] {
            let mut flags = super::CommonCliFlags::new();
            let baseline = flags.runtime_config().inline_max_bytes;
            let mut bad_payload = Map::new();
            bad_payload.insert("max_chars".to_string(), bad);
            flags.raise_default_max_bytes_for_json_max_chars(&bad_payload);
            assert_eq!(flags.runtime_config().inline_max_bytes, baseline);
        }
    }

    #[test]
    fn option_hints_respect_command_specific_flags() {
        for flag in [
            "--exportedOnly",
            "--exported_only",
            "--exported-only",
            "--all-symbols",
        ] {
            let error = unknown_option_error("analyze", flag);
            assert!(error.stderr.contains("agyrs outline --exported <PATH>"));
        }
        for flag in ["--fromDeps", "--from_deps"] {
            let analyze = unknown_option_error("analyze", flag);
            assert!(analyze.stderr.contains("--from-deps"));
            assert!(!analyze.stderr.contains("--deps"));
            assert!(unknown_option_error("pack", flag).stderr.contains("--deps"));
        }
        for flag in ["--maxBytes", "--max_bytes"] {
            let delta = unknown_option_error("verify-delta", flag);
            assert!(!delta.stderr.contains("--max-bytes"));
            assert!(
                unknown_option_error("verify", flag)
                    .stderr
                    .contains("--max-bytes")
            );
        }
    }

    #[test]
    fn camel_case_flag_hints_cover_read_verify_and_diff_impact() {
        for (subcmd, flag, expected) in [
            ("read", "--max_chars", "'--max-chars'"),
            ("read", "--slices", "positional arguments"),
            ("verify", "--max_chars", "'--max-chars'"),
            ("diff-impact", "--withTests", "'--with-tests'"),
            ("checkpoint", "--dryRun", "'--dry-run'"),
            ("checkpoint", "--paths", "'--path <FILE>'"),
            ("checkpoint", "--max_chars", "'--max-bytes <N>'"),
            ("affected-tests", "--paths", "positional arguments"),
            ("affected-tests", "--max_chars", "'--max-chars'"),
            ("snapshot", "--stablePrefix", "'--stable-prefix'"),
            ("apply", "--strictRev", "'--strict-rev'"),
            ("apply", "--verifyTimeoutMs", "'--verify-timeout-ms <MS>'"),
            ("apply", "--verifyShell", "'--verify-shell <SHELL>'"),
            (
                "apply",
                "--verify_foreground_wait_ms",
                "'--verify-foreground-wait-ms <MS>'",
            ),
            ("search", "--excludeTests", "'--exclude-tests'"),
            ("search", "--definitionBody", "'--definition-body'"),
            ("search", "--definition_body", "'--definition-body'"),
            (
                "dep-graph",
                "--detect-cycles",
                "'--cycles' or '--no-cycles'",
            ),
            ("dep-graph", "--excludeTests", "'--exclude-tests'"),
            ("dep-graph", "-p", "positional arguments"),
            ("outline", "--path", "positional arguments"),
            ("diff-impact", "-p", "positional arguments"),
            ("affected-tests", "-p", "positional arguments"),
            ("read", "-p", "positional arguments"),
            ("apply", "-p", "'--path <FILE>'"),
            ("checkpoint", "-p", "'--path <FILE>'"),
        ] {
            let outcome = unknown_option_error(subcmd, flag);
            assert_eq!(outcome.exit_code, 2, "subcmd={subcmd}, flag={flag}");
            assert!(
                outcome.stderr.contains("Hint:") && outcome.stderr.contains(expected),
                "subcmd={subcmd}, flag={flag}, stderr={}",
                outcome.stderr
            );
        }

        let non_search = unknown_option_error("outline", "--definitionBody");
        assert_eq!(non_search.exit_code, 2);
        assert!(
            !non_search.stderr.contains("Hint:"),
            "non-search subcommand must not emit --definition-body hint: {}",
            non_search.stderr
        );
    }

    #[test]
    fn inline_bool_and_pure_switch_helpers_validate_inline_values() {
        assert_eq!(super::parse_inline_bool_flag("--flag", None), Ok(true));
        assert_eq!(
            super::parse_inline_bool_flag("--flag", Some("true")),
            Ok(true)
        );
        assert_eq!(super::parse_inline_bool_flag("--flag", Some("1")), Ok(true));
        assert_eq!(
            super::parse_inline_bool_flag("--flag", Some(" FALSE ")),
            Ok(false)
        );
        assert_eq!(
            super::parse_inline_bool_flag("--flag", Some("0")),
            Ok(false)
        );
        let bad_bool = super::parse_inline_bool_flag("--flag", Some("maybe"))
            .expect_err("invalid inline bool must fail");
        assert_eq!(bad_bool.exit_code, 2);

        assert!(super::reject_inline_flag_value("--no-ipc", None).is_ok());
        let bad_inline = super::reject_inline_flag_value("--no-ipc", Some("false"))
            .expect_err("pure switch with inline value must fail");
        assert_eq!(bad_inline.exit_code, 2);

        for flag_arg in ["--json-stdin=false", "--json-stdin=true"] {
            let mut common = super::CommonCliFlags::new();
            let args = vec_s(&[flag_arg]);
            let mut idx = 0;
            let (flag, inline_val) = super::split_flag(&args[0]);
            let err = common
                .try_parse_flag(flag, inline_val, &args, &mut idx, true, false)
                .expect_err("--json-stdin with inline value must fail");
            assert_eq!(err.exit_code, 2, "flag_arg={flag_arg}");
        }
    }

    #[test]
    fn one_shot_cli_runtime_config_keeps_workspace_engine_none() {
        let cfg = super::CommonCliFlags::default().runtime_config();
        assert!(
            cfg.workspace_engine.is_none(),
            "one-shot CLI must never implicitly attach a resident WorkspaceEngine"
        );
    }

    #[test]
    fn write_dir_policy_bypass_triggers_on_any_ro_writable_or_outside_cwd_flag() {
        assert!(!super::has_write_dir_policy_flags(false, false, false));
        assert!(super::has_write_dir_policy_flags(true, false, false));
        assert!(super::has_write_dir_policy_flags(false, true, false));
        assert!(super::has_write_dir_policy_flags(false, false, true));
    }
}
