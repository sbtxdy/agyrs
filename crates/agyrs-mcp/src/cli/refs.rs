//! `agyrs refs` CLI subcommand adapter (`symbol_refs`).

use super::clap_args::{
    CommonClapArgs, DefFileArg, ExcludeTestsArg, JsonRequestLoad, MaxResultsArg, PathFlagsArgs,
    load_json_request, parse_cli_bool, parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_request};
use agyrs_analyze::{
    DEFAULT_REFS_RESULTS, SymbolRefsRequest, parse_symbol_refs_from_json, run_symbol_refs_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct RefsFlags {
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub imports: Option<bool>,
    #[arg(long, overrides_with = "imports")]
    pub no_imports: bool,
}

impl RefsFlags {
    pub(super) fn resolved_include_imports(&self) -> Option<bool> {
        resolve_negatable_bool(self.imports, self.no_imports)
    }

    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "include_imports", self.resolved_include_imports());
    }
}

#[derive(Debug, Parser)]
pub(super) struct RefsCliArgs {
    #[command(flatten)]
    def_file: DefFileArg,
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    flags: RefsFlags,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[command(flatten)]
    common: CommonClapArgs,
    positionals: Vec<String>,
}

struct PreparedRefsCli {
    request: SymbolRefsRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareRefsOutcome {
    Ready(Box<PreparedRefsCli>),
    Immediate(CliOutcome),
}

async fn prepare_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareRefsOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<RefsCliArgs>("refs", args)? else {
        return Ok(PrepareRefsOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("refs").unwrap_or(""),
        )));
    };

    let mut pos_iter = cli.positionals.into_iter();
    let symbol = pos_iter.next();
    let mut paths = cli.path_flags.path_flags;
    paths.extend(pos_iter);
    let mut common = cli.common.into_common_flags();

    let has_pos = symbol.is_some() || !paths.is_empty();
    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if has_pos {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional symbol/paths with --json-file / --json-stdin.",
            ));
        }
        match load_json_request(
            &mut common,
            stdin_override,
            "refs",
            None,
            "Error: `refs` JSON input must be an object ({symbol,...}).",
            parse_symbol_refs_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => return Ok(PrepareRefsOutcome::Immediate(out)),
        }
    } else {
        let Some(sym) = symbol else {
            return Err(CliOutcome::usage_err(
                "Error: provide a <SYMBOL> (or --json-file / --json-stdin). Run `agyrs refs --help`.",
            ));
        };
        (
            SymbolRefsRequest {
                symbol: sym,
                def_file: None,
                paths: Vec::new(),
                exclude_tests: false,
                include_imports: true,
                max_results: DEFAULT_REFS_RESULTS,
                max_chars: None,
            },
            None,
        )
    };

    if let Some(df) = cli.def_file.def_file {
        request.def_file = Some(df);
    }
    if !paths.is_empty() {
        request.paths = paths;
    }
    if let Some(et) = cli.exclude_tests.exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(ii) = cli.flags.resolved_include_imports() {
        request.include_imports = ii;
    }
    if let Some(mr) = cli.max_results.max_results {
        request.max_results = mr;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareRefsOutcome::Ready(Box::new(PreparedRefsCli {
        request,
        base_cwd,
        runtime_cfg,
        no_ipc: common.no_ipc,
    })))
}

pub(crate) async fn run_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_refs_cli(args, stdin_override).await? {
        PrepareRefsOutcome::Immediate(out) => return Ok(out),
        PrepareRefsOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_request(
        "symbol_refs",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_symbol_refs_request(
        prepared.request,
        &prepared.base_cwd,
        prepared.runtime_cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn refs_cli_parses_flags_and_json_overrides() {
        let dir = std::env::temp_dir().join(format!("agyrs-refs-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareRefsOutcome::Ready(parsed) = prepare_refs_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--def-file",
                "src/lib.rs",
                "--exclude-tests",
                "--no-imports",
                "--max-results",
                "25",
                "-p",
                "crates",
                "Client::new",
            ]),
            None,
        )
        .await
        .expect("parse refs flags") else {
            panic!("expected Ready");
        };
        assert_eq!(parsed.request.symbol, "Client::new");
        assert_eq!(parsed.request.def_file.as_deref(), Some("src/lib.rs"));
        assert_eq!(parsed.request.paths, vec!["crates".to_string()]);
        assert!(parsed.request.exclude_tests);
        assert!(!parsed.request.include_imports);
        assert_eq!(parsed.request.max_results, 25);

        let PrepareRefsOutcome::Ready(json_override) = prepare_refs_cli(
            &vec_s(&["--cwd", &cwd, "--imports=false", "--json-stdin"]),
            Some(r#"{"symbol":"foo","include_imports":true}"#),
        )
        .await
        .expect("bool=false override") else {
            panic!("expected Ready");
        };
        assert_eq!(json_override.request.symbol, "foo");
        assert!(!json_override.request.include_imports);

        let err = prepare_refs_cli(&vec_s(&["--cwd", &cwd, "--no-imports=false", "foo"]), None)
            .await
            .err()
            .expect("reject --no-imports=false");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
