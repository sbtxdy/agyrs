//! `agyrs analyze` CLI subcommand adapter (unified 8-action AST/LSP analysis dispatcher).

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, parse_enum_flag, parse_inline_bool_flag,
    parse_int_flag, reject_inline_flag_value, resolve_cli_cwd, split_flag, take_int_flag,
    take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_analyze::{
    DepDirection, MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MAX_REFS_RESULTS,
    MAX_REPO_MAP_FILES, MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES,
    MIN_REFS_RESULTS, MIN_REPO_MAP_FILES, parse_pack_compress_mode, parse_repo_map_mode,
    run_analyze,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value, json};
use std::sync::Arc;

const ALLOWED_ANALYZE_ACTIONS: &[&str] = &[
    "diff_impact",
    "dep_graph",
    "affected_tests",
    "symbol_refs",
    "repo_map",
    "pack_context",
    "diagnostics",
    "semantic_refs",
];

fn parse_action_flag(raw: &str) -> Result<String, CliOutcome> {
    let trimmed = raw.trim();
    if ALLOWED_ANALYZE_ACTIONS.contains(&trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(CliOutcome::usage_err(format!(
            "Error: invalid action '{trimmed}' for `analyze` (supported: {}).",
            ALLOWED_ANALYZE_ACTIONS.join(", ")
        )))
    }
}

pub(super) async fn run_analyze_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut action: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut base: Option<String> = None;
    let mut staged: Option<bool> = None;
    let mut with_callers: Option<bool> = None;
    let mut with_tests: Option<bool> = None;
    let mut max_callers_per_symbol: Option<usize> = None;
    let mut direction: Option<String> = None;
    let mut depth: Option<usize> = None;
    let mut detect_cycles: Option<bool> = None;
    let mut include_external: Option<bool> = None;
    let mut exclude_tests: Option<bool> = None;
    let mut symbol: Option<String> = None;
    let mut def_file: Option<String> = None;
    let mut include_imports: Option<bool> = None;
    let mut max_results: Option<usize> = None;
    let mut focus: Vec<String> = Vec::new();
    let mut diff: Option<bool> = None;
    let mut mode: Option<String> = None;
    let mut max_files: Option<usize> = None;
    let mut exported_only: Option<bool> = None;
    let mut include: Vec<String> = Vec::new();
    let mut exclude: Vec<String> = Vec::new();
    let mut from_deps: Option<usize> = None;
    let mut include_rdeps: Option<bool> = None;
    let mut compress: Option<String> = None;
    let mut line_numbers: Option<bool> = None;
    let mut line: Option<usize> = None;
    let mut character: Option<usize> = None;
    let mut include_declaration: Option<bool> = None;
    let mut severity: Option<String> = None;
    let mut common = CommonCliFlags::new();
    let mut after_double_dash = false;
    let mut i = 0;

    let min_files = MIN_REPO_MAP_FILES.min(MIN_PACK_FILES);
    let max_files_cap = MAX_REPO_MAP_FILES.max(MAX_PACK_FILES);

    while i < args.len() {
        if after_double_dash {
            if action.is_none() {
                action = Some(parse_action_flag(&args[i])?);
            } else {
                paths.push(args[i].clone());
            }
            i += 1;
            continue;
        }
        if args[i] == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    subcommand_help_text("analyze").unwrap_or(""),
                ));
            }
            "--action" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                action = Some(parse_action_flag(&raw)?);
            }
            "-p" | "--path" => paths.push(take_value(args, &mut i, inline_val, flag)?),
            "--base" => base = Some(take_value(args, &mut i, inline_val, flag)?),
            "--staged" | "--cached" => staged = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--with-callers" => with_callers = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-callers" => {
                reject_inline_flag_value(flag, inline_val)?;
                with_callers = Some(false);
            }
            "--with-tests" => with_tests = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--max-callers" => {
                max_callers_per_symbol = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-callers",
                    MIN_CALLERS_PER_SYMBOL,
                    MAX_CALLERS_PER_SYMBOL,
                )?);
            }
            "-d" | "--direction" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                let parsed: DepDirection = parse_enum_flag(&raw, "direction", "both, deps, rdeps")?;
                direction = Some(
                    match parsed {
                        DepDirection::Both => "both",
                        DepDirection::Deps => "deps",
                        DepDirection::Rdeps => "rdeps",
                    }
                    .to_owned(),
                );
            }
            "--depth" => {
                depth = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--depth",
                    MIN_DEP_GRAPH_DEPTH,
                    MAX_DEP_GRAPH_DEPTH,
                )?);
            }
            "--cycles" => detect_cycles = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-cycles" => {
                reject_inline_flag_value(flag, inline_val)?;
                detect_cycles = Some(false);
            }
            "--external" => include_external = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--exclude-tests" => exclude_tests = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--symbol" => symbol = Some(take_value(args, &mut i, inline_val, flag)?),
            "--def-file" => def_file = Some(take_value(args, &mut i, inline_val, flag)?),
            "--imports" => include_imports = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-imports" => {
                reject_inline_flag_value(flag, inline_val)?;
                include_imports = Some(false);
            }
            "--max-results" => {
                max_results = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-results",
                    MIN_REFS_RESULTS,
                    MAX_REFS_RESULTS,
                )?);
            }
            "--focus" => focus.push(take_value(args, &mut i, inline_val, flag)?),
            "--diff" => diff = Some(parse_inline_bool_flag(flag, inline_val)?),
            "-m" | "--mode" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                let parsed = parse_repo_map_mode(&raw).map_err(CliOutcome::usage_err)?;
                mode = Some(parsed.as_str().to_owned());
            }
            "--max-files" => {
                max_files = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-files",
                    min_files,
                    max_files_cap,
                )?);
            }
            "--exported-only" => exported_only = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--all-symbols" => {
                reject_inline_flag_value(flag, inline_val)?;
                exported_only = Some(false);
            }
            "--include" => include.push(take_value(args, &mut i, inline_val, flag)?),
            "--exclude" => exclude.push(take_value(args, &mut i, inline_val, flag)?),
            "--from-deps" => {
                if let Some(val) = inline_val {
                    from_deps = Some(parse_int_flag(
                        val,
                        "--from-deps",
                        MIN_DEP_GRAPH_DEPTH,
                        MAX_DEP_GRAPH_DEPTH,
                    )?);
                } else if let Some(next) = args.get(i + 1)
                    && !next.is_empty()
                    && next.chars().all(|c| c.is_ascii_digit())
                {
                    i += 1;
                    from_deps = Some(parse_int_flag(
                        &args[i],
                        "--from-deps",
                        MIN_DEP_GRAPH_DEPTH,
                        MAX_DEP_GRAPH_DEPTH,
                    )?);
                } else {
                    from_deps = Some(1);
                }
            }
            "--include-rdeps" => include_rdeps = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--compress" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                let parsed = parse_pack_compress_mode(&raw).map_err(CliOutcome::usage_err)?;
                compress = Some(parsed.as_str().to_owned());
            }
            "--line-numbers" => line_numbers = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-line-numbers" => {
                reject_inline_flag_value(flag, inline_val)?;
                line_numbers = Some(false);
            }
            "--line" => {
                line = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    1,
                    usize::MAX,
                )?)
            }
            "--character" => {
                character = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    0,
                    usize::MAX,
                )?)
            }
            "--include-declaration" => {
                include_declaration = Some(parse_inline_bool_flag(flag, inline_val)?)
            }
            "--severity" => severity = Some(take_value(args, &mut i, inline_val, flag)?),
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("analyze", other));
            }
            pos => {
                if action.is_none() {
                    action = Some(parse_action_flag(pos)?);
                } else {
                    paths.push(pos.to_string());
                }
            }
        }
        i += 1;
    }

    let has_pos = action.is_some() || !paths.is_empty();
    let (mut payload, json_cwd) = if common.wants_json(has_pos, stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "analyze",
                None,
                None,
                "Error: `analyze` JSON input must be an object ({action,...}).",
            )
            .await?;
        (payload, json_cwd)
    } else {
        let Some(act) = action.take() else {
            return Err(CliOutcome::usage_err(
                "Error: `analyze` requires --action <ACTION> (or positional action) or --json-stdin/--json-file. Run `agyrs analyze --help`.",
            ));
        };
        let mut map = Map::new();
        map.insert("action".to_string(), json!(act));
        (map, None)
    };

    insert_opt(&mut payload, "action", action);
    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    insert_opt(&mut payload, "base", base);
    insert_opt(&mut payload, "staged", staged);
    insert_opt(&mut payload, "with_callers", with_callers);
    insert_opt(&mut payload, "with_tests", with_tests);
    insert_opt(
        &mut payload,
        "max_callers_per_symbol",
        max_callers_per_symbol,
    );
    insert_opt(&mut payload, "direction", direction);
    insert_opt(&mut payload, "depth", depth);
    insert_opt(&mut payload, "detect_cycles", detect_cycles);
    insert_opt(&mut payload, "include_external", include_external);
    insert_opt(&mut payload, "exclude_tests", exclude_tests);
    insert_opt(&mut payload, "symbol", symbol);
    insert_opt(&mut payload, "def_file", def_file);
    insert_opt(&mut payload, "include_imports", include_imports);
    insert_opt(&mut payload, "max_results", max_results);
    if !focus.is_empty() {
        payload.insert("focus".to_string(), json!(focus));
    }
    insert_opt(&mut payload, "diff", diff);
    insert_opt(&mut payload, "mode", mode);
    insert_opt(&mut payload, "max_files", max_files);
    insert_opt(&mut payload, "exported_only", exported_only);
    if !include.is_empty() {
        payload.insert("include".to_string(), json!(include));
    }
    if !exclude.is_empty() {
        payload.insert("exclude".to_string(), json!(exclude));
    }
    insert_opt(&mut payload, "from_deps", from_deps);
    insert_opt(&mut payload, "include_rdeps", include_rdeps);
    insert_opt(&mut payload, "compress", compress);
    insert_opt(&mut payload, "line_numbers", line_numbers);
    insert_opt(&mut payload, "line", line);
    insert_opt(&mut payload, "character", character);
    insert_opt(&mut payload, "include_declaration", include_declaration);
    insert_opt(&mut payload, "severity", severity);

    common.raise_default_max_bytes_for_json_max_chars(&payload);
    insert_opt(&mut payload, "max_chars", common.max_chars);

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) = try_forward_cli_ipc("analyze", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let act = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let out = match act.as_str() {
        "diagnostics" => {
            let v = Value::Object(payload);
            let res = crate::lsp_tools::run_diagnostics_tool(v, &cwd, cfg, analyzer, None).await;
            agyrs_lsp::LspManager::global().shutdown_all().await;
            res
        }
        "semantic_refs" => {
            let v = Value::Object(payload);
            let res = crate::lsp_tools::run_semantic_refs_tool(v, &cwd, cfg, analyzer, None).await;
            agyrs_lsp::LspManager::global().shutdown_all().await;
            res
        }
        _ => run_analyze(Value::Object(payload), &cwd, cfg, analyzer).await,
    };
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn analyze_cli_runs_via_json_stdin_and_flags_without_spilling() {
        let dir = std::env::temp_dir().join(format!("agyrs-analyze-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn helper() -> usize { 1 }\npub fn caller() -> usize { helper() }\n",
        )
        .expect("write lib.rs");
        let cwd = dir.to_string_lossy().into_owned();

        let json_out = run_analyze_cli(
            &vec_s(&["--cwd", &cwd, "--no-ipc", "--json-stdin"]),
            Some(r#"{"action":"symbol_refs","symbol":"helper"}"#),
        )
        .await
        .expect("json stdin ok");
        assert_eq!(json_out.exit_code, 0, "stderr={}", json_out.stderr);
        assert!(
            json_out.stdout.contains("src/lib.rs"),
            "{}",
            json_out.stdout
        );

        let flag_out = run_analyze_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--no-ipc",
                "--action",
                "repo_map",
                "--exported-only=false",
                "--max-files",
                "5",
            ]),
            None,
        )
        .await
        .expect("flag mode ok");
        assert_eq!(flag_out.exit_code, 0, "stderr={}", flag_out.stderr);
        assert!(
            flag_out.stdout.contains("src/lib.rs"),
            "{}",
            flag_out.stdout
        );

        let err = run_analyze_cli(&vec_s(&["--cwd", &cwd, "--no-ipc"]), None)
            .await
            .expect_err("missing action should fail");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
