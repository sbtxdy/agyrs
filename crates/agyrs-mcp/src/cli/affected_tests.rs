use super::options::{
    CliOutcome, CommonCliFlags, insert_if_true, insert_opt, parse_inline_bool_flag,
    resolve_cli_cwd, split_flag, take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_analyze::run_affected_tests_request;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, json};
use std::path::PathBuf;
use std::sync::Arc;

struct PreparedAffectedTestsCli {
    paths: Vec<String>,
    base: Option<String>,
    staged: bool,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareAffectedTestsOutcome {
    Ready(PreparedAffectedTestsCli),
    Immediate(CliOutcome),
}

fn prepare_affected_tests_cli(args: &[String]) -> Result<PrepareAffectedTestsOutcome, CliOutcome> {
    let mut common = CommonCliFlags::new();
    let mut base = None;
    let mut staged = false;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            paths.extend_from_slice(&args[i + 1..]);
            break;
        }
        let (flag, val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(PrepareAffectedTestsOutcome::Immediate(CliOutcome::ok(
                    super::subcommand_help_text("affected-tests").unwrap_or_default(),
                )));
            }
            "--base" => base = Some(take_value(args, &mut i, val, flag)?),
            "--staged" | "--cached" => staged = parse_inline_bool_flag(flag, val)?,
            "--cwd" | "--max-bytes" | "--timeout" | "--no-ipc" => {
                common.try_parse_flag(flag, val, args, &mut i, false, true)?;
            }
            opt if opt.starts_with('-') => return Err(unknown_option_error("affected-tests", opt)),
            _ => paths.push(args[i].clone()),
        }
        i += 1;
    }
    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), None)?;
    Ok(PrepareAffectedTestsOutcome::Ready(
        PreparedAffectedTestsCli {
            paths,
            base,
            staged,
            base_cwd,
            runtime_cfg: common.runtime_config(),
            no_ipc: common.no_ipc,
        },
    ))
}

pub(super) async fn run_affected_tests_cli(
    args: &[String],
    _stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_affected_tests_cli(args)? {
        PrepareAffectedTestsOutcome::Immediate(out) => return Ok(out),
        PrepareAffectedTestsOutcome::Ready(p) => p,
    };

    let mut payload = Map::new();
    insert_opt(&mut payload, "base", prepared.base.clone());
    insert_if_true(&mut payload, "staged", prepared.staged);
    if !prepared.paths.is_empty() {
        payload.insert("paths".to_string(), json!(prepared.paths.clone()));
    }
    if let Some(out) = try_forward_cli_ipc(
        "affected_tests",
        &mut payload,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }

    Ok(CliOutcome::from_tool_output(
        run_affected_tests_request(
            prepared.paths,
            prepared.base,
            prepared.staged,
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

    #[test]
    fn affected_tests_cli_parses_staged_and_no_ipc_flags() {
        let dir = std::env::temp_dir().join(format!("agyrs-affected-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareAffectedTestsOutcome::Ready(parsed) = prepare_affected_tests_cli(&[
            "--cwd".into(),
            cwd.clone(),
            "--staged".into(),
            "--no-ipc".into(),
            "src/lib.rs".into(),
        ])
        .expect("parse flags") else {
            panic!("expected Ready");
        };
        assert!(parsed.staged);
        assert!(parsed.no_ipc);
        assert_eq!(parsed.paths, vec!["src/lib.rs".to_string()]);

        let err = prepare_affected_tests_cli(&["--cwd".into(), cwd, "--staged=maybe".into()])
            .err()
            .expect("invalid staged bool must fail");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
