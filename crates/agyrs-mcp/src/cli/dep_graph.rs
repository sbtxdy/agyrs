//! `agyrs dep-graph` CLI subcommand adapter.

use super::clap_args::{
    CommonClapArgs, ExcludeTestsArg, JsonRequestLoad, load_json_request, parse_cli_bool,
    parse_ranged_int, parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_request};
use agyrs_analyze::{
    DEFAULT_DEP_GRAPH_DEPTH, DepDirection, DepGraphRequest, MAX_DEP_GRAPH_DEPTH,
    MIN_DEP_GRAPH_DEPTH, parse_dep_graph_from_json, run_dep_graph_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn parse_dep_direction(raw: &str) -> Result<DepDirection, String> {
    raw.parse::<DepDirection>()
        .map_err(|()| format!("invalid direction '{raw}' (supported: both, deps, rdeps)"))
}

fn parse_dep_depth(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--depth", MIN_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_DEPTH)
}

#[derive(Debug, Default, Args)]
pub(super) struct DepGraphFlags {
    #[arg(short = 'd', long, value_parser = parse_dep_direction)]
    pub direction: Option<DepDirection>,
    #[arg(long, value_parser = parse_dep_depth)]
    pub depth: Option<usize>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub cycles: Option<bool>,
    #[arg(long, overrides_with = "cycles")]
    pub no_cycles: bool,
    #[arg(
        long,
        alias = "include-external",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub external: Option<bool>,
}

impl DepGraphFlags {
    pub(super) fn resolved_detect_cycles(&self) -> Option<bool> {
        resolve_negatable_bool(self.cycles, self.no_cycles)
    }

    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(
            payload,
            "direction",
            self.direction.map(|dir| match dir {
                DepDirection::Both => "both",
                DepDirection::Deps => "deps",
                DepDirection::Rdeps => "rdeps",
            }),
        );
        insert_opt(payload, "depth", self.depth);
        insert_opt(payload, "detect_cycles", self.resolved_detect_cycles());
        insert_opt(payload, "include_external", self.external);
    }
}

#[derive(Debug, Parser)]
pub(super) struct DepGraphCliArgs {
    #[command(flatten)]
    flags: DepGraphFlags,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

struct PreparedDepGraphCli {
    request: DepGraphRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareDepGraphOutcome {
    Ready(Box<PreparedDepGraphCli>),
    Immediate(CliOutcome),
}

async fn prepare_dep_graph_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareDepGraphOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<DepGraphCliArgs>("dep-graph", args)? else {
        return Ok(PrepareDepGraphOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("dep-graph").unwrap_or(""),
        )));
    };

    let mut common = cli.common.into_common_flags();
    let (mut request, json_cwd) = if common.wants_json(!cli.paths.is_empty(), stdin_override) {
        if !cli.paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional file paths with --json-file / --json-stdin.",
            ));
        }
        match load_json_request(
            &mut common,
            stdin_override,
            "dep-graph",
            Some("paths"),
            "Error: `dep-graph` JSON input must be an object ({paths,...}) or array of paths.",
            parse_dep_graph_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => return Ok(PrepareDepGraphOutcome::Immediate(out)),
        }
    } else {
        if cli.paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: provide at least one file or directory path (or --json-file / --json-stdin). Run `agyrs dep-graph --help`.",
            ));
        }
        (
            DepGraphRequest {
                paths: cli.paths,
                direction: DepDirection::Both,
                depth: DEFAULT_DEP_GRAPH_DEPTH,
                detect_cycles: true,
                include_external: false,
                exclude_tests: false,
                max_chars: None,
            },
            None,
        )
    };

    if let Some(dir) = cli.flags.direction {
        request.direction = dir;
    }
    if let Some(d) = cli.flags.depth {
        request.depth = d;
    }
    if let Some(dc) = cli.flags.resolved_detect_cycles() {
        request.detect_cycles = dc;
    }
    if let Some(ext) = cli.flags.external {
        request.include_external = ext;
    }
    if let Some(et) = cli.exclude_tests.exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareDepGraphOutcome::Ready(Box::new(
        PreparedDepGraphCli {
            request,
            base_cwd,
            runtime_cfg,
            no_ipc: common.no_ipc,
        },
    )))
}

pub(crate) async fn run_dep_graph_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_dep_graph_cli(args, stdin_override).await? {
        PrepareDepGraphOutcome::Immediate(out) => return Ok(out),
        PrepareDepGraphOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_request(
        "dep_graph",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_dep_graph_request(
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
    async fn dep_graph_cli_supports_bool_false_overrides_and_rejects_invalid_values() {
        let dir = std::env::temp_dir().join(format!("agyrs-dep-graph-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareDepGraphOutcome::Ready(disabled) = prepare_dep_graph_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--cycles=false",
                "--external=0",
                "--exclude-tests=false",
                "--json-stdin",
            ]),
            Some(r#"{"paths":["src"],"detect_cycles":true,"include_external":true,"exclude_tests":true}"#),
        )
        .await
        .expect("dep-graph bool=false must override JSON") else {
            panic!("expected Ready");
        };
        assert!(!disabled.request.detect_cycles);
        assert!(!disabled.request.include_external);
        assert!(!disabled.request.exclude_tests);

        let PrepareDepGraphOutcome::Ready(enabled) = prepare_dep_graph_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--cycles=1",
                "--include-external=true",
                "--exclude-tests",
                "src",
            ]),
            None,
        )
        .await
        .expect("dep-graph bool=true must enable flags") else {
            panic!("expected Ready");
        };
        assert!(enabled.request.detect_cycles);
        assert!(enabled.request.include_external);
        assert!(enabled.request.exclude_tests);

        for bad in [
            "--no-cycles=false",
            "--cycles=maybe",
            "--external=yes",
            "--exclude-tests=maybe",
        ] {
            let err = prepare_dep_graph_cli(&vec_s(&["--cwd", &cwd, bad, "src"]), None)
                .await
                .err()
                .unwrap_or_else(|| panic!("expected usage error for {bad}"));
            assert_eq!(err.exit_code, 2, "flag={bad}, stderr={}", err.stderr);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
