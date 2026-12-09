//! `agyrs repo-map` CLI subcommand adapter (`repo_map`).

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, parse_inline_bool_flag, reject_inline_flag_value, resolve_cli_cwd,
    split_flag, take_int_flag, take_value, try_forward_request, unknown_option_error,
};
use agyrs_analyze::{
    DEFAULT_REPO_MAP_FILES, MAX_REPO_MAP_FILES, MIN_REPO_MAP_FILES, RepoMapMode, RepoMapRequest,
    parse_repo_map_from_json, parse_repo_map_mode, run_repo_map_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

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

async fn prepare_repo_map_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareRepoMapOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut focus: Vec<String> = Vec::new();
    let mut diff: Option<bool> = None;
    let mut base: Option<String> = None;
    let mut staged: Option<bool> = None;
    let mut mode: Option<RepoMapMode> = None;
    let mut max_files: Option<usize> = None;
    let mut exported_only: Option<bool> = None;
    let mut exclude_tests: Option<bool> = None;
    let mut common = CommonCliFlags::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        if after_double_dash {
            paths.push(args[i].clone());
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
                return Ok(PrepareRepoMapOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("repo-map").unwrap_or(""),
                )));
            }
            "-p" | "--path" => paths.push(take_value(args, &mut i, inline_val, flag)?),
            "--focus" => focus.push(take_value(args, &mut i, inline_val, flag)?),
            "--diff" => diff = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--base" => base = Some(take_value(args, &mut i, inline_val, flag)?),
            "--staged" | "--cached" => staged = Some(parse_inline_bool_flag(flag, inline_val)?),
            "-m" | "--mode" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                mode = Some(parse_repo_map_mode(&raw).map_err(CliOutcome::usage_err)?);
            }
            "--max-files" => {
                max_files = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-files",
                    MIN_REPO_MAP_FILES,
                    MAX_REPO_MAP_FILES,
                )?);
            }
            "--exported-only" => exported_only = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--all-symbols" => {
                reject_inline_flag_value(flag, inline_val)?;
                exported_only = Some(false);
            }
            "--exclude-tests" => exclude_tests = Some(parse_inline_bool_flag(flag, inline_val)?),
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("repo-map", other));
            }
            pos => paths.push(pos.to_string()),
        }
        i += 1;
    }

    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "repo-map",
                None,
                None,
                "Error: `repo-map` JSON input must be an object.",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        let req = match parse_repo_map_from_json(&Value::Object(payload)) {
            Ok(req) => req,
            Err(err_out) => {
                return Ok(PrepareRepoMapOutcome::Immediate(
                    CliOutcome::from_tool_output(err_out),
                ));
            }
        };
        (req, json_cwd)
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
    if !focus.is_empty() {
        request.focus = focus;
    }
    if let Some(b) = base {
        request.base = Some(b);
    }
    if let Some(s) = staged {
        request.staged = s;
    }
    if diff == Some(false) && (request.base.is_some() || request.staged) {
        return Err(CliOutcome::usage_err(
            "Error: --base/--staged cannot be combined with --diff=false.",
        ));
    }
    if let Some(d) = diff {
        request.diff = d;
    } else if request.base.is_some() || request.staged {
        request.diff = true;
    }
    if let Some(m) = mode {
        request.mode = m;
    }
    if let Some(mf) = max_files {
        request.max_files = mf;
    }
    if let Some(eo) = exported_only {
        request.exported_only = eo;
    }
    if let Some(et) = exclude_tests {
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
