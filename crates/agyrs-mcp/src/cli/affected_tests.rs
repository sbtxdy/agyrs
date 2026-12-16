use super::clap_args::{
    CommonClapArgs, GitDiffBaseArgs, JsonRequestLoad, load_json_request, parse_subcommand_args,
};
use super::options::{CliOutcome, resolve_cli_cwd, try_forward_request};
use agyrs_analyze::{
    AffectedTestsRequest, parse_affected_tests_from_json, run_affected_tests_request_with_budget,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Parser)]
pub(super) struct AffectedTestsCliArgs {
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = super::options::parse_cli_bool)]
    history_impact: Option<bool>,
    #[command(flatten)]
    git_base: GitDiffBaseArgs,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

struct PreparedAffectedTestsCli {
    request: AffectedTestsRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareAffectedTestsOutcome {
    Ready(PreparedAffectedTestsCli),
    Immediate(CliOutcome),
}

async fn prepare_affected_tests_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareAffectedTestsOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<AffectedTestsCliArgs>("affected-tests", args)? else {
        return Ok(PrepareAffectedTestsOutcome::Immediate(CliOutcome::ok(
            super::subcommand_help_text("affected-tests").unwrap_or_default(),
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
            "affected-tests",
            None,
            "Error: `affected-tests` JSON input must be an object ({base?,staged?,paths?,history_impact?,max_chars?}).",
            parse_affected_tests_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => {
                return Ok(PrepareAffectedTestsOutcome::Immediate(out));
            }
        }
    } else {
        (AffectedTestsRequest::default(), None)
    };

    if let Some(b) = cli.git_base.base {
        request.base = Some(b);
    }
    if let Some(s) = cli.git_base.staged {
        request.staged = s;
    }
    if let Some(history) = cli.history_impact {
        request.history_impact = history;
    }
    if !cli.paths.is_empty() {
        request.paths = cli.paths;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    Ok(PrepareAffectedTestsOutcome::Ready(
        PreparedAffectedTestsCli {
            request,
            base_cwd,
            runtime_cfg: common.runtime_config(),
            no_ipc: common.no_ipc,
        },
    ))
}

pub(super) async fn run_affected_tests_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_affected_tests_cli(args, stdin_override).await? {
        PrepareAffectedTestsOutcome::Immediate(out) => return Ok(out),
        PrepareAffectedTestsOutcome::Ready(p) => p,
    };

    if let Some(out) = try_forward_request(
        "affected_tests",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }

    Ok(CliOutcome::from_tool_output(
        run_affected_tests_request_with_budget(
            prepared.request,
            &prepared.base_cwd,
            prepared.runtime_cfg,
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn affected_tests_cli_parses_staged_max_chars_json_and_rejects_mixed_inputs() {
        let dir = std::env::temp_dir().join(format!("agyrs-affected-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareAffectedTestsOutcome::Ready(parsed) = prepare_affected_tests_cli(
            &[
                "--cwd".into(),
                cwd.clone(),
                "--cached".into(),
                "--max-chars".into(),
                "2048".into(),
                "--no-ipc".into(),
                "src/lib.rs".into(),
            ],
            None,
        )
        .await
        .expect("parse flags") else {
            panic!("expected Ready");
        };
        assert!(parsed.request.staged);
        assert_eq!(parsed.request.max_chars, Some(2048));
        assert!(parsed.no_ipc);
        assert_eq!(parsed.request.paths, vec!["src/lib.rs".to_string()]);

        let PrepareAffectedTestsOutcome::Ready(from_json) = prepare_affected_tests_cli(
            &[
                "--cwd".into(),
                cwd.clone(),
                "--staged=false".into(),
                "--json-stdin".into(),
            ],
            Some(r#"{"staged":true,"paths":["src/main.rs"],"max_chars":1500}"#),
        )
        .await
        .expect("parse json stdin") else {
            panic!("expected Ready");
        };
        assert!(!from_json.request.staged);
        assert_eq!(from_json.request.paths, vec!["src/main.rs".to_string()]);
        assert_eq!(from_json.request.max_chars, Some(1500));

        let mixed = prepare_affected_tests_cli(
            &[
                "--cwd".into(),
                cwd.clone(),
                "--json-stdin".into(),
                "src/lib.rs".into(),
            ],
            Some(r#"{"paths":["src/main.rs"]}"#),
        )
        .await
        .err()
        .expect("mixing positionals with --json-stdin must fail");
        assert_eq!(mixed.exit_code, 2);

        let err = prepare_affected_tests_cli(&["--cwd".into(), cwd, "--staged=maybe".into()], None)
            .await
            .err()
            .expect("invalid staged bool must fail");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
