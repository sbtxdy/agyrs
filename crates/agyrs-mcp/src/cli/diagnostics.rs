use super::clap_args::{
    CommonClapArgs, MaxResultsArg, PathFlagsArgs, ordered_paths, parse_subcommand_args_with,
};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_core::ToolRuntimeConfig;
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, FromArgMatches, Parser};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct DiagnosticsFlags {
    #[arg(long)]
    pub severity: Option<String>,
}

impl DiagnosticsFlags {
    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "severity", self.severity.as_deref());
    }
}

#[derive(Debug, Parser)]
struct DiagnosticsCliArgs {
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    flags: DiagnosticsFlags,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[command(flatten)]
    common: CommonClapArgs,
    paths: Vec<String>,
}

struct PreparedDiagnosticsCli {
    payload: Map<String, Value>,
    cwd: PathBuf,
    cfg: ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareDiagnosticsOutcome {
    Ready(Box<PreparedDiagnosticsCli>),
    Immediate(CliOutcome),
}

async fn prepare_diagnostics_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareDiagnosticsOutcome, CliOutcome> {
    let Some((cli, paths)) =
        parse_subcommand_args_with::<DiagnosticsCliArgs, _>("diagnostics", args, |matches| {
            let paths = ordered_paths(matches, "paths", false);
            Ok((DiagnosticsCliArgs::from_arg_matches_mut(matches)?, paths))
        })?
    else {
        return Ok(PrepareDiagnosticsOutcome::Immediate(CliOutcome::ok(
            super::subcommand_help_text("diagnostics").unwrap_or_default(),
        )));
    };

    let mut common = cli.common.into_common_flags();

    let (mut payload, json_cwd) = if common.wants_json(!paths.is_empty(), stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-stdin / --json-file.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "diagnostics",
                None,
                None,
                "Error: `diagnostics` JSON input must be an object ({path|paths,...}).",
            )
            .await?
    } else {
        (Map::new(), None)
    };

    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    cli.flags.insert_into_payload(&mut payload);
    insert_opt(&mut payload, "max_results", cli.max_results.max_results);
    let cfg = common.lsp_runtime_config(&mut payload)?;

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    Ok(PrepareDiagnosticsOutcome::Ready(Box::new(
        PreparedDiagnosticsCli {
            payload,
            cwd,
            cfg,
            no_ipc: common.no_ipc,
        },
    )))
}

pub(super) async fn run_diagnostics_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut prepared = match prepare_diagnostics_cli(args, stdin_override).await? {
        PrepareDiagnosticsOutcome::Immediate(out) => return Ok(out),
        PrepareDiagnosticsOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_cli_ipc(
        "diagnostics",
        &mut prepared.payload,
        &prepared.cwd,
        &prepared.cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_diagnostics_tool(
        Value::Object(prepared.payload),
        &prepared.cwd,
        prepared.cfg,
        Arc::new(TreeSitterAstAnalyzer),
        None,
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::limits::resolve_inline_max_bytes;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn diagnostics_cli_forwards_max_chars_to_payload_and_runtime_config() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-diag-cli-maxchars-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareDiagnosticsOutcome::Ready(parsed) = prepare_diagnostics_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--max-chars",
                "16000",
                "--severity",
                "error",
                "src/lib.rs",
            ]),
            None,
        )
        .await
        .expect("parse diagnostics --max-chars") else {
            panic!("expected Ready");
        };
        assert_eq!(parsed.payload.get("max_chars"), Some(&json!(16000)));
        assert_eq!(
            parsed.cfg.inline_max_bytes,
            resolve_inline_max_bytes(None).max(16_000)
        );
        assert_eq!(parsed.payload.get("severity"), Some(&json!("error")));

        let PrepareDiagnosticsOutcome::Ready(explicit_bytes) = prepare_diagnostics_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--max-chars",
                "12000",
                "--max-bytes",
                "12000",
                "src/lib.rs",
            ]),
            None,
        )
        .await
        .expect("explicit --max-bytes respected") else {
            panic!("expected Ready");
        };
        assert_eq!(explicit_bytes.payload.get("max_chars"), Some(&json!(12000)));
        assert_eq!(explicit_bytes.cfg.inline_max_bytes, 12_000);

        let error = prepare_diagnostics_cli(
            &vec_s(&["--max-chars", "16000", "--max-bytes", "12000", "src/lib.rs"]),
            None,
        )
        .await
        .err()
        .expect("explicit --max-bytes caps --max-chars");
        assert_eq!(error.exit_code, 2);
        assert!(error.stderr.contains("between 64 and 12000"));

        let PrepareDiagnosticsOutcome::Ready(from_json) = prepare_diagnostics_cli(
            &vec_s(&["--cwd", &cwd, "--json-stdin"]),
            Some(r#"{"path":"src/lib.rs","max_chars":18000}"#),
        )
        .await
        .expect("json max_chars raises default max_bytes") else {
            panic!("expected Ready");
        };
        assert_eq!(from_json.payload.get("max_chars"), Some(&json!(18000)));
        assert_eq!(
            from_json.cfg.inline_max_bytes,
            resolve_inline_max_bytes(None).max(18_000)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
