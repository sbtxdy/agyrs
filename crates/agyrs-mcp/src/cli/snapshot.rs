//! `agyrs snapshot` CLI subcommand adapter.

use super::CliOutcome;
use super::clap_args::{parse_cli_bool, parse_ranged_int, parse_subcommand_args};
use super::help::subcommand_help_text;
use super::options::resolve_cli_cwd;
use agyrs_core::limits::{DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS, MAX_SNAPSHOT_BYTES};
use agyrs_snapshot::{SnapshotOptions, build_workspace_snapshot_with_options};
use clap::Parser;
use std::path::PathBuf;

fn parse_snapshot_max_bytes(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--max-bytes", 128, 65_536)
}

fn parse_git_timeout_ms(raw: &str) -> Result<u64, String> {
    parse_ranged_int(raw, "--git-timeout-ms", 50, 30_000)
}

#[derive(Debug, Parser)]
pub(super) struct SnapshotCliArgs {
    #[arg(long, allow_hyphen_values = true)]
    cwd: Option<String>,
    #[arg(long, value_parser = parse_snapshot_max_bytes)]
    max_bytes: Option<usize>,
    #[arg(long, value_parser = parse_git_timeout_ms)]
    git_timeout_ms: Option<u64>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    stable_prefix: Option<bool>,
    dirs: Vec<String>,
}

struct PreparedSnapshotCli {
    resolved_cwd: PathBuf,
    max_bytes: usize,
    git_timeout_ms: u64,
    stable_prefix_only: bool,
}

enum PrepareSnapshotOutcome {
    Ready(PreparedSnapshotCli),
    Immediate(CliOutcome),
}

fn prepare_snapshot_cli(args: &[String]) -> Result<PrepareSnapshotOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<SnapshotCliArgs>("snapshot", args)? else {
        return Ok(PrepareSnapshotOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("snapshot").unwrap_or(""),
        )));
    };

    let mut dir_arg = cli.cwd;
    for pos in cli.dirs {
        if dir_arg.is_some() {
            return Err(CliOutcome::usage_err(format!(
                "Error: unexpected extra argument '{pos}' for `snapshot` (accepts at most 1 directory)."
            )));
        }
        dir_arg = Some(pos);
    }

    let resolved_cwd = resolve_cli_cwd(dir_arg.as_deref(), None)?;
    Ok(PrepareSnapshotOutcome::Ready(PreparedSnapshotCli {
        resolved_cwd,
        max_bytes: cli.max_bytes.unwrap_or(MAX_SNAPSHOT_BYTES),
        git_timeout_ms: cli
            .git_timeout_ms
            .unwrap_or(DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS),
        stable_prefix_only: cli.stable_prefix.unwrap_or(false),
    }))
}

pub(crate) async fn run_snapshot_cli(args: &[String]) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_snapshot_cli(args)? {
        PrepareSnapshotOutcome::Immediate(out) => return Ok(out),
        PrepareSnapshotOutcome::Ready(p) => p,
    };
    Ok(
        match build_workspace_snapshot_with_options(
            &prepared.resolved_cwd,
            prepared.max_bytes,
            prepared.git_timeout_ms,
            SnapshotOptions {
                stable_prefix_only: prepared.stable_prefix_only,
            },
        )
        .await
        {
            Some(text) => CliOutcome::ok(text),
            None => CliOutcome::tool_err(format!(
                "Error: could not build workspace snapshot for {} (directory empty or inaccessible).",
                prepared.resolved_cwd.display()
            )),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn snapshot_cli_validates_stable_prefix_inline_bool() {
        let dir = std::env::temp_dir().join(format!("agyrs-snapshot-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareSnapshotOutcome::Ready(off) =
            prepare_snapshot_cli(&vec_s(&["--cwd", &cwd, "--stable-prefix=false"]))
                .expect("--stable-prefix=false must parse")
        else {
            panic!("expected Ready");
        };
        assert!(!off.stable_prefix_only);

        let PrepareSnapshotOutcome::Ready(on) =
            prepare_snapshot_cli(&vec_s(&["--cwd", &cwd, "--stable-prefix=1"]))
                .expect("--stable-prefix=1 must parse")
        else {
            panic!("expected Ready");
        };
        assert!(on.stable_prefix_only);

        let err = prepare_snapshot_cli(&vec_s(&["--cwd", &cwd, "--stable-prefix=maybe"]))
            .err()
            .expect("invalid --stable-prefix value must fail");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
