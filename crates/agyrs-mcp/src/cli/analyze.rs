//! `agyrs analyze` CLI subcommand adapter.

use super::clap_args::{
    CommonClapArgs, DefFileArg, ExcludeTestsArg, GitDiffSeedArgs, MaxFilesArg, MaxResultsArg,
    PathFlagsArgs, SemanticPositionArgs, normalize_from_deps_args, ordered_paths,
    parse_subcommand_args_with,
};
use super::dep_graph::DepGraphFlags;
use super::diagnostics::DiagnosticsFlags;
use super::diff_impact::DiffImpactFlags;
use super::help::{PACK_INPUTS, subcommand_help_text};
use super::options::{
    CLI_MAX_BYTES_CEILING, CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd,
    try_forward_cli_ipc,
};
use super::pack::PackFlags;
use super::refs::RefsFlags;
use super::semantic_refs::SemanticRefsFlags;
use crate::lsp_tools::{DEFAULT_LSP_RESULTS, MAX_LSP_CHARS, MAX_RESULTS_CEILING, MIN_LSP_CHARS};
use crate::tools::{ANALYZE_ACTIONS, ANALYZE_PATH_LIMITS};
use agyrs_analyze::{
    DEFAULT_CALLERS_PER_SYMBOL, DEFAULT_DEP_GRAPH_DEPTH, DEFAULT_PACK_FILES, DEFAULT_REFS_RESULTS,
    MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MAX_PACK_GLOBS, MAX_REFS_RESULTS,
    MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES, MIN_REFS_RESULTS, run_analyze,
};
use agyrs_core::limits::{DEFAULT_INLINE_MAX_BYTES, MCP_CALL_BUDGET_SEC, MIN_INLINE_MAX_BYTES};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{CommandFactory, FromArgMatches, Parser};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const ACTION_FLAGS: &[(&str, &str)] = &[
    (
        "patch",
        "--patch <TEXT>           Preview one or more Codex *** Begin Patch blocks on the same base",
    ),
    (
        "query",
        "--query <TEXT>           Task keywords, omit query and symbol for module map",
    ),
    (
        "since_rev",
        "--since-rev <REV>        Show changed task_context sections since view_rev",
    ),
    (
        "language",
        "--language <LANG>        LSP language for project discovery",
    ),
    ("line", "--line <N>               1-based line number"),
    (
        "character",
        "--character <N>          0-based UTF-16 column with --line, omit --symbol",
    ),
    (
        "include_declaration",
        "--include-declaration[=bool] Include declaration (default: true)",
    ),
    (
        "severity",
        "--severity <LEVEL>       Min diagnostic severity: error|warning|info|hint",
    ),
    ("base", "--base <REF>             Git ref or range"),
    (
        "staged",
        "--staged, --cached       Inspect staged index changes",
    ),
    (
        "with_callers",
        "--with-callers[=bool]    Include cross-file callers",
    ),
    (
        "with_callers",
        "--no-callers             Skip cross-file caller scan",
    ),
    (
        "with_tests",
        "--with-tests[=bool]      Suggest affected tests",
    ),
    (
        "history_impact",
        "--history-impact[=bool]   Include recent co-changed tests",
    ),
    (
        "max_callers_per_symbol",
        "--max-callers <N>        Max callers per impacted symbol",
    ),
    (
        "direction",
        "-d, --direction <DIR>    both (default) | deps | rdeps",
    ),
    (
        "depth",
        "--depth <N>              Dependency expansion hops",
    ),
    (
        "detect_cycles",
        "--cycles[=bool]          Run Tarjan SCC cycle detection",
    ),
    (
        "detect_cycles",
        "--no-cycles              Disable cycle detection",
    ),
    (
        "include_external",
        "--external[=bool]        Include external package imports",
    ),
    (
        "exclude_tests",
        "--exclude-tests[=bool]   Skip conventional test files",
    ),
    (
        "symbol",
        "--symbol <SYMBOL>        Target symbol or qualified method",
    ),
    ("def_file", "--def-file <FILE>        Pin a definition"),
    (
        "include_imports",
        "--imports[=bool]         Include import lines",
    ),
    (
        "include_imports",
        "--no-imports             Hide import-only lines",
    ),
    ("diff", "--diff[=bool]            Seed from git diff"),
    ("max_files", "--max-files <N>          Max files to render"),
    ("include", "--include <GLOB>         Include glob filter"),
    ("exclude", "--exclude <GLOB>         Exclude glob filter"),
    (
        "from_deps",
        "--from-deps[=<N>]        Expand dependency closure by N hops",
    ),
    (
        "include_rdeps",
        "--include-rdeps[=bool]   Also expand reverse dependents with --from-deps",
    ),
    (
        "compress",
        "--compress <MODE>        none | deps | skeleton",
    ),
    (
        "line_numbers",
        "--line-numbers[=bool]    Prefix packed lines with numbers",
    ),
    ("line_numbers", "--no-line-numbers        Omit line numbers"),
];

fn path_help(action: Option<&str>) -> String {
    match action {
        Some("lsp_status") => "  -p, --path <FILE>        Resolve one nested project for the read-only snapshot\n".into(),
        None => "  -p, --path <PATH>        Repeat or supply [PATHS...]. See each action's help for scope and limits.\n".into(),
        Some(action) => {
            let Some((_, limit)) = ANALYZE_PATH_LIMITS.iter().find(|(name, _)| *name == action) else {
                return String::new();
            };
            match action {
                "diagnostics" => format!("  -p, --path <FILE>        Up to {limit} files. Omit to check supported Git dirty files.\n"),
                "semantic_refs" => format!("  -p, --path <PATH>        Up to {limit} paths. A single file with a definition or --line searches workspace-wide\n                           unless --def-file names another file. Use agyrs semantic-refs --scope <PATH> to restrict results.\n"),
                _ => format!("  -p, --path <PATH>        Repeat or supply [PATHS...] (max {limit})\n"),
            }
        }
    }
}

fn flag_limits(field: &str, action: Option<&str>) -> String {
    match field {
        "def_file" if action == Some("semantic_refs") => " for static fallback".into(),
        "max_callers_per_symbol" => format!(
            " ({MIN_CALLERS_PER_SYMBOL}..={MAX_CALLERS_PER_SYMBOL}, default: {DEFAULT_CALLERS_PER_SYMBOL})"
        ),
        "depth" => format!(
            " ({MIN_DEP_GRAPH_DEPTH}..={MAX_DEP_GRAPH_DEPTH}, default: {DEFAULT_DEP_GRAPH_DEPTH})"
        ),
        "from_deps" => format!(" ({MIN_DEP_GRAPH_DEPTH}..={MAX_DEP_GRAPH_DEPTH}, pack_context)"),
        "include" | "exclude" => format!(" (repeatable, max {MAX_PACK_GLOBS})"),
        "max_files" => {
            format!(" ({MIN_PACK_FILES}..={MAX_PACK_FILES}, default: {DEFAULT_PACK_FILES})")
        }
        _ => String::new(),
    }
}

pub(super) fn help_text(action: Option<&str>) -> String {
    let fields = action.and_then(agyrs_analyze::arguments::fields);
    let mut text = match action {
        Some(name) => {
            let usage = match name {
                "dep_graph" => "<PATHS...>",
                "diagnostics" => "[FILES...]",
                "pack_context" => PACK_INPUTS,
                "patch_impact" => "--patch <TEXT>",
                "task_context" => "[--query TEXT | --symbol NAME [--def-file FILE]]",
                "lsp_status" => "[--path FILE]",
                "symbol_refs" => "--symbol NAME [PATHS...]",
                "semantic_refs" => {
                    "(--symbol NAME [PATHS...] | FILE --line N [--character COL | --symbol NAME])"
                }
                _ => "[PATHS...]",
            };
            format!("Usage: agyrs analyze {name} {usage} [OPTIONS]\n")
        }
        None => format!(
            "Usage: agyrs analyze --action <ACTION> [OPTIONS] [PATHS...]\n  agyrs analyze <ACTION> --help\n  agyrs analyze --json-stdin|--json-file <FILE> [OPTIONS]\n\nUnified static code and LSP analysis:\n  {}\n",
            ANALYZE_ACTIONS.join(" | ")
        ),
    };
    text.push_str(
        "\nOptions:\n  --action <ACTION>        Analysis action (or first positional argument)\n",
    );
    if fields.is_none_or(|keys| keys.contains(&"max_results")) {
        let defaults = match action {
            Some("symbol_refs") => format!("default: {DEFAULT_REFS_RESULTS}"),
            Some(_) => format!("default: {DEFAULT_LSP_RESULTS}"),
            None => format!(
                "symbol_refs: {DEFAULT_REFS_RESULTS}, semantic_refs/diagnostics: {DEFAULT_LSP_RESULTS}"
            ),
        };
        let upper = match action {
            Some("diagnostics" | "semantic_refs") => MAX_RESULTS_CEILING,
            _ => MAX_REFS_RESULTS,
        };
        text.push_str(&format!(
            "  --max-results <N>        Max hits ({MIN_REFS_RESULTS}..={upper}, {defaults})\n"
        ));
    }
    text.push_str(&path_help(action));
    for &(field, line) in ACTION_FLAGS {
        if fields.is_none_or(|keys| keys.contains(&field)) {
            text.push_str("  ");
            text.push_str(line);
            text.push_str(&flag_limits(field, action));
            text.push('\n');
        }
    }
    text.push_str("  --cwd <DIR>              Repository root (default: current dir)\n  --max-chars <N>          Character budget within max-bytes");
    if matches!(action, Some("diagnostics" | "semantic_refs" | "lsp_status")) {
        text.push_str(&format!(" ({MIN_LSP_CHARS}..={MAX_LSP_CHARS})"));
    }
    text.push_str(&format!("\n  --max-bytes <N>          UTF-8 byte ceiling ({MIN_INLINE_MAX_BYTES}..={CLI_MAX_BYTES_CEILING}, default: {DEFAULT_INLINE_MAX_BYTES} / env)\n  --timeout <SEC>          Requested seconds (1..=600, default: {MCP_CALL_BUDGET_SEC})\n"));
    if !matches!(action, Some("diagnostics" | "lsp_status")) {
        text.push_str("                           Static analysis clamps its scan budget to 5..=300 seconds.\n");
    }
    if matches!(action, None | Some("diagnostics" | "semantic_refs")) {
        text.push_str(&format!("                           LSP budget at most {MCP_CALL_BUDGET_SEC} seconds, subject to shorter query limits.\n"));
    }
    text.push_str("  --json-file <FILE>       Read JSON payload ({action,...}) from file\n  --json-stdin             Read JSON payload from stdin\n  --no-ipc                 Bypass optional resident MCP session IPC (or set AGYRS_NO_IPC=1)\n  -h, --help               Show this help");
    text
}

const RETIRED_MAP: &str =
    "action 'repo_map' is retired; use task_context with dep_graph and outline instead.";

fn parse_action_flag(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed == "repo_map" {
        return Err(RETIRED_MAP.to_owned());
    }
    if ANALYZE_ACTIONS.contains(&trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(format!(
            "invalid action '{trimmed}' for `analyze` (allowed: [{}]).",
            ANALYZE_ACTIONS.join(", ")
        ))
    }
}

#[derive(Debug, Parser)]
#[command(disable_help_flag = true)]
struct AnalyzeCliArgs {
    #[arg(short, long)]
    help: bool,
    #[arg(long, alias = "lang")]
    language: Option<String>,
    #[arg(long, value_parser = parse_action_flag)]
    action: Option<String>,
    #[arg(long)]
    query: Option<String>,
    #[arg(long)]
    patch: Option<String>,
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
    help: bool,
    action: Option<String>,
    paths: Vec<String>,
    overrides: Map<String, Value>,
    common: CommonCliFlags,
}

// Recognize v5 flag arity only on the error path. This keeps a later --action
// authoritative and avoids mistaking a query, path or flag value for an action.
fn analyze_usage_error(args: &[String], error: CliOutcome) -> CliOutcome {
    use clap::{Arg, ArgAction};

    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "repo_map" | "--action=repo_map"))
        && let Ok(legacy) = AnalyzeCliArgs::command()
            .no_binary_name(true)
            .args_override_self(true)
            .arg(Arg::new("mode").long("mode").short('m'))
            .arg(
                Arg::new("focus")
                    .long("focus")
                    .action(ArgAction::Append)
                    .allow_hyphen_values(true),
            )
            .arg(
                Arg::new("exported-only")
                    .long("exported-only")
                    .num_args(0..=1)
                    .require_equals(true),
            )
            .arg(
                Arg::new("all-symbols")
                    .long("all-symbols")
                    .action(ArgAction::SetTrue),
            )
            .mut_arg("action", |arg| {
                arg.value_parser(clap::value_parser!(String))
            })
            .try_get_matches_from(args)
        && legacy
            .get_one::<String>("action")
            .or_else(|| legacy.get_one::<String>("positionals"))
            .is_some_and(|action| action == "repo_map")
    {
        return CliOutcome::usage_err(format!("Error: {RETIRED_MAP}"));
    }
    error
}

fn parse_analyze_cli(args: &[String]) -> Result<Option<ParsedAnalyzeCli>, CliOutcome> {
    let normalized = normalize_from_deps_args(args);
    let Some((cli, paths)) =
        parse_subcommand_args_with::<AnalyzeCliArgs, _>("analyze", &normalized, |matches| {
            let paths = ordered_paths(matches, "positionals", !matches.contains_id("action"));
            Ok((AnalyzeCliArgs::from_arg_matches_mut(matches)?, paths))
        })
        .map_err(|err| analyze_usage_error(&normalized, err))?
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
    insert_opt(&mut overrides, "language", cli.language);
    insert_opt(&mut overrides, "query", cli.query);
    insert_opt(&mut overrides, "patch", cli.patch);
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
    cli.pack.insert_into_payload(&mut overrides);
    cli.diagnostics.insert_into_payload(&mut overrides);
    cli.semantic_pos.insert_into_payload(&mut overrides);
    cli.semantic_refs.insert_into_payload(&mut overrides);

    Ok(Some(ParsedAnalyzeCli {
        help: cli.help,
        action,
        paths,
        overrides,
        common: cli.common.into_common_flags(),
    }))
}

fn insert_analyze_paths(
    payload: &mut Map<String, Value>,
    paths: &[String],
) -> Result<(), CliOutcome> {
    if payload.get("action").and_then(Value::as_str) == Some("lsp_status") {
        match paths {
            [] => {}
            [path] => {
                payload.insert("path".to_owned(), json!(path));
            }
            _ => {
                return Err(CliOutcome::usage_err(
                    "Error: lsp_status accepts at most one path.",
                ));
            }
        }
    } else if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn parse_readme_args(args: &[String]) -> Result<(), CliOutcome> {
    let Some(ParsedAnalyzeCli {
        help: false,
        action: Some(action),
        paths,
        mut overrides,
        common,
    }) = parse_analyze_cli(args)?
    else {
        return Err(CliOutcome::usage_err("expected an analyze action"));
    };
    if common.wants_json(true, None) {
        return Err(CliOutcome::usage_err(
            "add a fixture for analyze JSON input",
        ));
    }
    overrides.insert("action".into(), json!(action));
    insert_analyze_paths(&mut overrides, &paths)?;
    agyrs_analyze::arguments::validate(&action, &overrides)
        .map_err(|error| CliOutcome::usage_err(error.text))
}

pub(super) async fn run_analyze_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(ParsedAnalyzeCli {
        help,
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

    if help {
        return Ok(CliOutcome::ok(help_text(action.as_deref())));
    }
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
    insert_analyze_paths(&mut payload, &paths)?;
    payload.extend(overrides);

    let cfg = if matches!(
        payload.get("action").and_then(Value::as_str),
        Some("semantic_refs" | "diagnostics" | "lsp_status")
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
        "lsp_status" => {
            crate::lsp_tools::run_analyze_lsp_status(Value::Object(payload), &cwd, cfg, &[]).await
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

    #[test]
    fn analyze_help_uses_action_specific_limits_and_distinguishes_scope_from_target() {
        let (action, min, max, default) = (
            "pack_context",
            MIN_PACK_FILES,
            MAX_PACK_FILES,
            DEFAULT_PACK_FILES,
        );
        let help = help_text(Some(action));
        for usage in [help.as_str(), subcommand_help_text("pack").unwrap()] {
            let synopsis = usage.lines().next().unwrap();
            for input in [
                "<PATHS...>",
                "--path",
                "--include",
                "--diff",
                "--base",
                "--staged",
            ] {
                assert!(synopsis.contains(input), "{synopsis}");
            }
        }
        assert!(
            help.lines()
                .any(|line| line.contains("--include-rdeps") && line.contains("--from-deps"))
        );
        assert!(help.contains("5..=300"));
        let limits = format!("({min}..={max}, default: {default})");
        assert!(
            help.lines()
                .any(|line| line.contains("--max-files <N>") && line.contains(&limits)),
            "{help}"
        );
        for (action, flag, limit) in [
            ("pack_context", "--include <GLOB>", MAX_PACK_GLOBS),
            ("pack_context", "--exclude <GLOB>", MAX_PACK_GLOBS),
        ] {
            let help = help_text(Some(action));
            assert!(
                help.lines()
                    .any(|line| line.contains(flag) && line.contains(&format!("max {limit}"))),
                "{help}"
            );
        }
        for &(action, limit) in ANALYZE_PATH_LIMITS {
            let help = help_text(Some(action));
            assert!(
                help.lines()
                    .any(|line| line.contains("--path ") && line.contains(&limit.to_string())),
                "{help}"
            );
        }
        let diagnostics = help_text(Some("diagnostics"));
        assert!(diagnostics.contains("--path <FILE>") && diagnostics.contains("Git dirty files"));
        assert!(!diagnostics.contains("or directory"));
        let refs = help_text(Some("semantic_refs"));
        let synopsis = refs.lines().next().unwrap();
        assert!(synopsis.contains("--symbol NAME [PATHS...]"));
        assert!(synopsis.contains("FILE --line N"));
        assert!(refs.contains("workspace-wide") && refs.contains("agyrs semantic-refs --scope"));
        assert!(refs.contains("static fallback"));
    }

    #[tokio::test]
    async fn scoped_analyze_help_respects_actions_without_reading_input() {
        assert_eq!(
            agyrs_analyze::arguments::action_names().collect::<Vec<_>>(),
            ANALYZE_ACTIONS.as_slice()
        );
        for (action, included, excluded) in [
            ("dep_graph", "--cycles", "--query"),
            ("symbol_refs", "--imports", "--severity"),
            ("pack_context", "--compress", "--language"),
            ("task_context", "--since-rev", "--path"),
            ("lsp_status", "--language", "--symbol"),
        ] {
            for args in [
                vec_s(&[action, "--help"]),
                vec_s(&["--action", action, "-h", "--json-stdin"]),
            ] {
                let out = run_analyze_cli(&args, Some("bad JSON")).await.unwrap();
                assert_eq!(out.exit_code, 0);
                assert!(
                    out.stdout
                        .starts_with(&format!("Usage: agyrs analyze {action} "))
                );
                assert!(
                    out.stdout.contains(included) && !out.stdout.contains(excluded),
                    "{}",
                    out.stdout
                );
            }
        }
        assert!(
            run_analyze_cli(&vec_s(&["bad_action", "--help"]), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn analyze_status_accepts_one_path_and_reports_cross_action_errors() {
        let root = std::env::temp_dir();
        let cwd = root.to_string_lossy();
        let output = run_analyze_cli(
            &vec_s(&["lsp_status", "--cwd", &cwd, "--path", "file.rs", "--no-ipc"]),
            None,
        )
        .await
        .unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
        assert!(output.stdout.starts_with("LSP proxy:"));
        let invalid = run_analyze_cli(&vec_s(&["lsp_status", "a.rs", "b.rs"]), None)
            .await
            .unwrap_err();
        assert_eq!(invalid.exit_code, 2);
        let wrong = run_analyze_cli(
            &vec_s(&["diagnostics", "--query", "name", "--no-ipc"]),
            None,
        )
        .await
        .unwrap();
        assert!(
            wrong.stderr.contains("allowed: [") && wrong.stderr.contains("task_context"),
            "{}",
            wrong.stderr
        );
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

        let retired = run_analyze_cli(
            &vec_s(&["--cwd", &cwd, "--no-ipc", "--action", "repo_map"]),
            None,
        )
        .await
        .expect_err("retired repo_map should fail");
        assert_eq!(retired.exit_code, 2);
        assert!(
            retired.stderr.contains("repo_map")
                && retired.stderr.contains("retired")
                && retired.stderr.contains("outline")
                && !retired.stderr.contains("quick_outline")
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
