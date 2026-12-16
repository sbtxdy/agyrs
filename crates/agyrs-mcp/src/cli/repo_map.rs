//! `agyrs repo-map` CLI subcommand adapter (`repo_map`).

use super::clap_args::{
    CommonClapArgs, ExcludeTestsArg, GitDiffSeedArgs, JsonRequestLoad, MaxFilesArg, PathFlagsArgs,
    load_json_request, parse_cli_bool, parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_request};
use agyrs_analyze::{
    DEFAULT_REPO_MAP_FILES, MAX_REPO_MAP_FILES, MIN_REPO_MAP_FILES, RepoMapMode, RepoMapRequest,
    parse_repo_map_from_json, parse_repo_map_mode, run_repo_map_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct RepoMapFlags {
    #[arg(long, allow_hyphen_values = true)]
    pub focus: Vec<String>,
    #[arg(short = 'm', long, value_parser = parse_repo_map_mode)]
    pub mode: Option<RepoMapMode>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub exported_only: Option<bool>,
    #[arg(long, overrides_with = "exported_only")]
    pub all_symbols: bool,
}

impl RepoMapFlags {
    pub(super) fn resolved_exported_only(&self) -> Option<bool> {
        resolve_negatable_bool(self.exported_only, self.all_symbols)
    }

    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        if !self.focus.is_empty() {
            payload.insert("focus".to_string(), json!(self.focus));
        }
        insert_opt(payload, "mode", self.mode.map(RepoMapMode::as_str));
        insert_opt(payload, "exported_only", self.resolved_exported_only());
    }
}

#[derive(Debug, Parser)]
pub(super) struct RepoMapCliArgs {
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    git: GitDiffSeedArgs,
    #[command(flatten)]
    flags: RepoMapFlags,
    #[command(flatten)]
    max_files: MaxFilesArg,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

struct PreparedRepoMapCli {
    request: RepoMapRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareRepoMapOutcome {
    Ready(Box<PreparedRepoMapCli>),
    Immediate(CliOutcome),
}

pub(super) fn parse_repo_map_args(args: &[String]) -> Result<Option<RepoMapCliArgs>, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<RepoMapCliArgs>("repo-map", args)? else {
        return Ok(None);
    };
    if let Some(mf) = cli.max_files.max_files
        && !(MIN_REPO_MAP_FILES..=MAX_REPO_MAP_FILES).contains(&mf)
    {
        return Err(CliOutcome::usage_err(format!(
            "Error: option '--max-files' must be in range {MIN_REPO_MAP_FILES}..={MAX_REPO_MAP_FILES} (got {mf})."
        )));
    }
    Ok(Some(cli))
}

async fn prepare_repo_map_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareRepoMapOutcome, CliOutcome> {
    let Some(cli) = parse_repo_map_args(args)? else {
        return Ok(PrepareRepoMapOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("repo-map").unwrap_or(""),
        )));
    };

    let mut paths = cli.path_flags.path_flags;
    paths.extend(cli.paths);
    let exported_only = cli.flags.resolved_exported_only();
    let mut common = cli.common.into_common_flags();

    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        match load_json_request(
            &mut common,
            stdin_override,
            "repo-map",
            None,
            "Error: `repo-map` JSON input must be an object.",
            parse_repo_map_from_json,
        )
        .await?
        {
            JsonRequestLoad::Ready(req, cwd) => (req, cwd),
            JsonRequestLoad::ToolError(out) => return Ok(PrepareRepoMapOutcome::Immediate(out)),
        }
    } else {
        (
            RepoMapRequest {
                paths: Vec::new(),
                focus: Vec::new(),
                diff: false,
                base: None,
                staged: false,
                mode: RepoMapMode::Auto,
                max_files: DEFAULT_REPO_MAP_FILES,
                exported_only: true,
                exclude_tests: false,
                max_chars: None,
            },
            None,
        )
    };

    if !paths.is_empty() {
        request.paths = paths;
    }
    if !cli.flags.focus.is_empty() {
        request.focus = cli.flags.focus;
    }
    cli.git
        .apply_to(&mut request.base, &mut request.staged, &mut request.diff)?;
    if let Some(m) = cli.flags.mode {
        request.mode = m;
    }
    if let Some(mf) = cli.max_files.max_files {
        request.max_files = mf;
    }
    if let Some(eo) = exported_only {
        request.exported_only = eo;
    }
    if let Some(et) = cli.exclude_tests.exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareRepoMapOutcome::Ready(Box::new(PreparedRepoMapCli {
        request,
        base_cwd,
        runtime_cfg,
        no_ipc: common.no_ipc,
    })))
}

pub(crate) async fn run_repo_map_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_repo_map_cli(args, stdin_override).await? {
        PrepareRepoMapOutcome::Immediate(out) => return Ok(out),
        PrepareRepoMapOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_request(
        "repo_map",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_repo_map_request(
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
    async fn repo_map_cli_parses_flags_and_json_overrides() {
        let dir = std::env::temp_dir().join(format!("agyrs-repomap-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareRepoMapOutcome::Ready(parsed) = prepare_repo_map_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--focus",
                "src/lib.rs",
                "--base",
                "HEAD~1",
                "--mode",
                "names",
                "--max-files",
                "12",
                "--all-symbols",
                "--exclude-tests",
                "crates/core",
            ]),
            None,
        )
        .await
        .expect("parse repo-map flags") else {
            panic!("expected Ready");
        };
        assert_eq!(parsed.request.focus, vec!["src/lib.rs".to_string()]);
        assert_eq!(parsed.request.paths, vec!["crates/core".to_string()]);
        assert!(parsed.request.diff);
        assert_eq!(parsed.request.base.as_deref(), Some("HEAD~1"));
        assert_eq!(parsed.request.mode, RepoMapMode::Names);
        assert_eq!(parsed.request.max_files, 12);
        assert!(!parsed.request.exported_only);
        assert!(parsed.request.exclude_tests);

        let PrepareRepoMapOutcome::Ready(json_override) = prepare_repo_map_cli(
            &vec_s(&["--cwd", &cwd, "--exported-only=false", "--json-stdin"]),
            Some(r#"{"exported_only":true,"mode":"signatures"}"#),
        )
        .await
        .expect("override exported_only") else {
            panic!("expected Ready");
        };
        assert!(!json_override.request.exported_only);
        assert_eq!(json_override.request.mode, RepoMapMode::Signatures);

        let PrepareRepoMapOutcome::Ready(cached_rmap) =
            prepare_repo_map_cli(&vec_s(&["--cwd", &cwd, "--cached"]), None)
                .await
                .expect("parse repo-map --cached")
        else {
            panic!("expected Ready");
        };
        assert!(cached_rmap.request.staged);
        assert!(cached_rmap.request.diff);

        let PrepareRepoMapOutcome::Ready(cached_override) = prepare_repo_map_cli(
            &vec_s(&["--cwd", &cwd, "--cached=false", "--json-stdin"]),
            Some(r#"{"staged":true}"#),
        )
        .await
        .expect("override staged with --cached=false") else {
            panic!("expected Ready");
        };
        assert!(!cached_override.request.staged);

        let diff_conflict = prepare_repo_map_cli(
            &vec_s(&["--cwd", &cwd, "--diff=false", "--base", "HEAD"]),
            None,
        )
        .await
        .err()
        .expect("reject --diff=false with --base");
        assert_eq!(diff_conflict.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
