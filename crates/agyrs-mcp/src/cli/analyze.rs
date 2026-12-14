//! `agyrs analyze` CLI subcommand adapter.

use super::clap_args::{
    CommonClapArgs, DefFileArg, ExcludeTestsArg, GitDiffSeedArgs, MaxFilesArg, MaxResultsArg,
    PathFlagsArgs, SemanticPositionArgs, normalize_from_deps_args, ordered_paths,
    parse_subcommand_args_with,
};
use super::dep_graph::DepGraphFlags;
use super::diagnostics::DiagnosticsFlags;
use super::diff_impact::DiffImpactFlags;
use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd, try_forward_cli_ipc,
};
use super::pack::PackFlags;
use super::refs::RefsFlags;
use super::repo_map::RepoMapFlags;
use super::semantic_refs::SemanticRefsFlags;
use crate::tools::ANALYZE_ACTIONS;
use agyrs_analyze::run_analyze;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{FromArgMatches, Parser};
use serde_json::{Map, Value, json};
use std::sync::Arc;

fn parse_action_flag(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if ANALYZE_ACTIONS.contains(&trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(format!(
            "invalid action '{trimmed}' for `analyze` (supported: {}).",
            ANALYZE_ACTIONS.join(", ")
        ))
    }
}

#[derive(Debug, Parser)]
struct AnalyzeCliArgs {
    #[arg(long, value_parser = parse_action_flag)]
    action: Option<String>,
    #[arg(long)]
    query: Option<String>,
    #[arg(long)]
    since_rev: Option<String>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = super::options::parse_cli_bool)]
    history_impact: Option<bool>,
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    git: GitDiffSeedArgs,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[command(flatten)]
    def_file: DefFileArg,
    #[command(flatten)]
    max_files: MaxFilesArg,
    #[command(flatten)]
    diff_impact: DiffImpactFlags,
    #[command(flatten)]
    dep_graph: DepGraphFlags,
    #[command(flatten)]
    refs: RefsFlags,
    #[command(flatten)]
    repo_map: RepoMapFlags,
    #[command(flatten)]
    pack: PackFlags,
    #[command(flatten)]
    diagnostics: DiagnosticsFlags,
    #[command(flatten)]
    semantic_pos: SemanticPositionArgs,
    #[command(flatten)]
    semantic_refs: SemanticRefsFlags,
    #[command(flatten)]
    common: CommonClapArgs,
    positionals: Vec<String>,
}

struct ParsedAnalyzeCli {
    action: Option<String>,
    paths: Vec<String>,
    overrides: Map<String, Value>,
    common: CommonCliFlags,
}

fn parse_analyze_cli(args: &[String]) -> Result<Option<ParsedAnalyzeCli>, CliOutcome> {
    let normalized = normalize_from_deps_args(args);
    let Some((cli, paths)) =
        parse_subcommand_args_with::<AnalyzeCliArgs, _>("analyze", &normalized, |matches| {
            let paths = ordered_paths(matches, "positionals", !matches.contains_id("action"));
            Ok((AnalyzeCliArgs::from_arg_matches_mut(matches)?, paths))
        })?
    else {
        return Ok(None);
    };

    let mut action = cli.action;
    if action.is_none()
        && let Some(first) = cli.positionals.first()
    {
        action = Some(
            parse_action_flag(first).map_err(|e| CliOutcome::usage_err(format!("Error: {e}")))?,
        );
    }

    let mut overrides = Map::new();
    insert_opt(&mut overrides, "query", cli.query);
    insert_opt(&mut overrides, "since_rev", cli.since_rev);
    insert_opt(&mut overrides, "history_impact", cli.history_impact);
    cli.git.insert_into_payload(&mut overrides);
    insert_opt(
        &mut overrides,
        "exclude_tests",
        cli.exclude_tests.exclude_tests,
    );
    insert_opt(&mut overrides, "max_results", cli.max_results.max_results);
    insert_opt(&mut overrides, "def_file", cli.def_file.def_file);
    insert_opt(&mut overrides, "max_files", cli.max_files.max_files);
    cli.diff_impact.insert_into_payload(&mut overrides);
    cli.dep_graph.insert_into_payload(&mut overrides);
    cli.refs.insert_into_payload(&mut overrides);
    cli.repo_map.insert_into_payload(&mut overrides);
    cli.pack.insert_into_payload(&mut overrides);
    cli.diagnostics.insert_into_payload(&mut overrides);
    cli.semantic_pos.insert_into_payload(&mut overrides);
    cli.semantic_refs.insert_into_payload(&mut overrides);

    Ok(Some(ParsedAnalyzeCli {
        action,
        paths,
        overrides,
        common: cli.common.into_common_flags(),
    }))
}

pub(super) async fn run_analyze_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(ParsedAnalyzeCli {
        mut action,
        paths,
        overrides,
        mut common,
    }) = parse_analyze_cli(args)?
    else {
        return Ok(CliOutcome::ok(
            subcommand_help_text("analyze").unwrap_or(""),
        ));
    };

    let has_pos = action.is_some() || !paths.is_empty();
    let (mut payload, json_cwd) = if common.wants_json(has_pos, stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "analyze",
                None,
                None,
                "Error: `analyze` JSON input must be an object ({action,...}).",
            )
            .await?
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
    payload.extend(overrides);

    let cfg = if matches!(
        payload.get("action").and_then(Value::as_str),
        Some("semantic_refs" | "diagnostics")
    ) {
        common.lsp_runtime_config(&mut payload)?
    } else {
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        insert_opt(&mut payload, "max_chars", common.max_chars);
        common.runtime_config()
    };

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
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
    async fn semantic_refs_single_file_flags_and_positionals_find_external_callers() {
        let dir = std::env::temp_dir().join(format!("agyrs-analyze-refs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // PowerShell exercises the real static fallback without starting a language server.
        std::fs::write(dir.join("api.ps1"), "function Read-Data { return 42 }\n").unwrap();
        std::fs::write(dir.join("caller.ps1"), "Read-Data\n").unwrap();
        std::fs::write(dir.join("other.ps1"), "Read-Data\n").unwrap();
        std::fs::write(dir.join("empty.ps1"), "Write-Output 1\n").unwrap();
        let cwd = dir.to_string_lossy();
        for (target, expected, scoped) in [
            (vec!["--path", "api.ps1"], "caller.ps1:1", false),
            (vec!["api.ps1"], "caller.ps1:1", false),
            (vec!["--path", "caller.ps1"], "caller.ps1:1", true),
            (vec!["empty.ps1"], "0/0 hits", true),
        ] {
            let mut args = vec_s(&[
                "semantic_refs",
                "--symbol",
                "Read-Data",
                "--cwd",
                &cwd,
                "--no-ipc",
            ]);
            args.extend(vec_s(&target));
            let out = run_analyze_cli(&args, None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert!(out.stdout.contains(expected), "{}", out.stdout);
            assert_eq!(out.stdout.contains("[scoped]"), scoped, "{}", out.stdout);
            assert_eq!(
                out.stdout.contains("other.ps1:1"),
                !scoped,
                "{}",
                out.stdout
            );
        }
        let _ = std::fs::remove_dir_all(dir);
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
        let context = run_analyze_cli(
            &vec_s(&[
                "task_context",
                "--query",
                "helper",
                "--no-ipc",
                "--cwd",
                &cwd,
            ]),
            None,
        )
        .await
        .expect("task_context flag mode");
        assert!(
            context.stdout.contains("caller -> helper"),
            "{}",
            context.stdout
        );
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

    #[test]
    fn analyze_cli_parses_from_deps_without_stealing_paths_and_emits_hints() {
        let parsed = parse_analyze_cli(&vec_s(&[
            "pack_context",
            "--from-deps",
            "src/lib.rs",
            "--no-line-numbers",
        ]))
        .expect("parse ok")
        .expect("not help");
        assert_eq!(parsed.action.as_deref(), Some("pack_context"));
        assert_eq!(parsed.paths, vec_s(&["src/lib.rs"]));
        assert_eq!(parsed.overrides.get("from_deps"), Some(&json!(1)));
        assert_eq!(parsed.overrides.get("line_numbers"), Some(&json!(false)));

        let with_depth = parse_analyze_cli(&vec_s(&[
            "--action",
            "pack_context",
            "--from-deps",
            "3",
            "src/lib.rs",
        ]))
        .expect("parse depth ok")
        .expect("not help");
        assert_eq!(with_depth.paths, vec_s(&["src/lib.rs"]));
        assert_eq!(with_depth.overrides.get("from_deps"), Some(&json!(3)));

        let hint_err = parse_analyze_cli(&vec_s(&["diff_impact", "--withCallers"]))
            .err()
            .expect("camelCase flag must fail");
        assert_eq!(hint_err.exit_code, 2);
        assert!(hint_err.stderr.contains("Hint:"));
        assert!(hint_err.stderr.contains("--with-callers"));
    }
}
