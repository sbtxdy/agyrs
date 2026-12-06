//! `agyrs snapshot` CLI subcommand adapter.

use super::CliOutcome;
use super::help::subcommand_help_text;
use super::options::{
    parse_inline_bool_flag, resolve_cli_cwd, split_flag, take_int_flag, take_value,
    unknown_option_error,
};
use agyrs_core::limits::{DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS, MAX_SNAPSHOT_BYTES};
use agyrs_snapshot::{SnapshotOptions, build_workspace_snapshot_with_options};
use std::path::PathBuf;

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
    let mut dir_arg: Option<String> = None;
    let mut max_bytes = MAX_SNAPSHOT_BYTES;
    let mut git_timeout_ms = DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS;
    let mut stable_prefix_only = false;
    let mut i = 0;

    while i < args.len() {
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(PrepareSnapshotOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("snapshot").unwrap_or(""),
                )));
            }
            "--cwd" => {
                dir_arg = Some(take_value(args, &mut i, inline_val, "--cwd")?);
            }
            "--max-bytes" => {
                max_bytes = take_int_flag(args, &mut i, inline_val, "--max-bytes", 128, 65_536)?;
            }
            "--git-timeout-ms" => {
                git_timeout_ms =
                    take_int_flag(args, &mut i, inline_val, "--git-timeout-ms", 50, 30_000)?;
            }
            "--stable-prefix" => {
                stable_prefix_only = parse_inline_bool_flag("--stable-prefix", inline_val)?;
            }
            other if other.starts_with('-') => {
                return Err(unknown_option_error("snapshot", other));
            }
            pos => {
                if dir_arg.is_some() {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: unexpected extra argument '{pos}' for `snapshot` (accepts at most 1 directory)."
                    )));
                }
                dir_arg = Some(pos.to_string());
            }
        }
        i += 1;
    }

    let resolved_cwd = resolve_cli_cwd(dir_arg.as_deref(), None)?;
    Ok(PrepareSnapshotOutcome::Ready(PreparedSnapshotCli {
        resolved_cwd,
        max_bytes,
        git_timeout_ms,
        stable_prefix_only,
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
