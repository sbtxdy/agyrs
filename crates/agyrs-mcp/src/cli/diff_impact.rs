//! `agyrs diff-impact` CLI subcommand adapter.

use super::clap_args::{
    CommonClapArgs, GitDiffBaseArgs, JsonRequestLoad, load_json_request, parse_cli_bool,
    parse_ranged_int, parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_request};
use agyrs_analyze::{
    DiffImpactRequest, MAX_CALLERS_PER_SYMBOL, MIN_CALLERS_PER_SYMBOL, parse_diff_impact_from_json,
    run_diff_impact_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn parse_max_callers(raw: &str) -> Result<usize, String> {
    parse_ranged_int(
        raw,
        "--max-callers",
        MIN_CALLERS_PER_SYMBOL,
        MAX_CALLERS_PER_SYMBOL,
    )
}

#[derive(Debug, Default, Args)]
pub(super) struct DiffImpactFlags {
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub with_tests: Option<bool>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub with_callers: Option<bool>,
    #[arg(long, overrides_with = "with_callers")]
    pub no_callers: bool,
    #[arg(long, value_parser = parse_max_callers)]
    pub max_callers: Option<usize>,
}

impl DiffImpactFlags {
    pub(super) fn resolved_with_callers(&self) -> Option<bool> {
        resolve_negatable_bool(self.with_callers, self.no_callers)
    }

    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "with_callers", self.resolved_with_callers());
        insert_opt(payload, "with_tests", self.with_tests);
        insert_opt(payload, "max_callers_per_symbol", self.max_callers);
    }
}

#[derive(Debug, Parser)]
pub(super) struct DiffImpactCliArgs {
    #[command(flatten)]
    git_base: GitDiffBaseArgs,
    #[command(flatten)]
    flags: DiffImpactFlags,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

struct PreparedDiffImpactCli {
    request: DiffImpactRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareDiffImpactOutcome {
    Ready(Box<PreparedDiffImpactCli>),
    Immediate(CliOutcome),
}

async fn prepare_diff_impact_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareDiffImpactOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<DiffImpactCliArgs>("diff-impact", args)? else {
        return Ok(PrepareDiffImpactOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("diff-impact").unwrap_or(""),
        )));
    };

    let mut common = cli.common.into_common_flags();
    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if !cli.paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        match load_json_request(
            &mut common,
            stdin_override,
            "diff-impact",
            None,
            "Error: `diff-impact` JSON input must be an object ({base?,staged?,paths?,...}).",
            parse_diff_impact_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => return Ok(PrepareDiffImpactOutcome::Immediate(out)),
        }
    } else {
        (DiffImpactRequest::default(), None)
    };

    if let Some(b) = cli.git_base.base {
        request.base = Some(b);
    }
    if let Some(s) = cli.git_base.staged {
        request.staged = s;
    }
    if let Some(wt) = cli.flags.with_tests {
        request.with_tests = wt;
    }
    if let Some(wc) = cli.flags.resolved_with_callers() {
        request.with_callers = wc;
    }
    if let Some(mc) = cli.flags.max_callers {
        request.max_callers_per_symbol = mc;
    }
    if !cli.paths.is_empty() {
        request.paths = cli.paths;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareDiffImpactOutcome::Ready(Box::new(
        PreparedDiffImpactCli {
            request,
            base_cwd,
            runtime_cfg,
            no_ipc: common.no_ipc,
        },
    )))
}

pub(crate) async fn run_diff_impact_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_diff_impact_cli(args, stdin_override).await? {
        PrepareDiffImpactOutcome::Immediate(out) => return Ok(out),
        PrepareDiffImpactOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_request(
        "diff_impact",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_diff_impact_request(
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
    async fn diff_impact_cli_supports_bool_false_overrides_and_rejects_invalid_values() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-diff-impact-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareDiffImpactOutcome::Ready(disabled) = prepare_diff_impact_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--staged=false",
                "--with-tests=0",
                "--with-callers=false",
                "--json-stdin",
            ]),
            Some(r#"{"staged":true,"with_tests":true,"with_callers":true}"#),
        )
        .await
        .expect("diff-impact bool=false must override JSON") else {
            panic!("expected Ready");
        };
        assert!(!disabled.request.staged);
        assert!(!disabled.request.with_tests);
        assert!(!disabled.request.with_callers);

        let PrepareDiffImpactOutcome::Ready(cached_false) = prepare_diff_impact_cli(
            &vec_s(&["--cwd", &cwd, "--cached=false", "--json-stdin"]),
            Some(r#"{"staged":true}"#),
        )
        .await
        .expect("--cached=false must override JSON") else {
            panic!("expected Ready");
        };
        assert!(!cached_false.request.staged);

        for bad in [
            "--no-callers=false",
            "--with-callers=maybe",
            "--staged=2",
            "--with-tests=yes",
        ] {
            let err = prepare_diff_impact_cli(&vec_s(&["--cwd", &cwd, bad]), None)
                .await
                .err()
                .unwrap_or_else(|| panic!("expected usage error for {bad}"));
            assert_eq!(err.exit_code, 2, "flag={bad}, stderr={}", err.stderr);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
