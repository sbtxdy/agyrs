//! Validate the arguments only. Dispatch could start processes, write files or use IPC.

use super::*;

#[path = "../../../../tests/readme_cli.rs"]
mod readme;

fn check<T: clap::Parser>(command: &'static str, args: &[String]) -> Result<bool, CliOutcome> {
    Ok(clap_args::parse_subcommand_args::<T>(command, args)?.is_some())
}

async fn parse(command: &str, args: &[String]) -> Result<(), CliOutcome> {
    if !is_cli_subcommand(command) {
        return Err(CliOutcome::usage_err(format!("unknown command {command}")));
    }
    let parsed = match command {
        "snapshot" => check::<snapshot::SnapshotCliArgs>("snapshot", args)?,
        "outline" => check::<outline::OutlineCliArgs>("outline", args)?,
        "read" => check::<read::ReadCliArgs>("read", args)?,
        "checkpoint" => return checkpoint::parse_readme_args(args),
        "changes" => check::<checkpoint::ChangesCliArgs>("changes", args)?,
        "diff-impact" => check::<diff_impact::DiffImpactCliArgs>("diff-impact", args)?,
        "affected-tests" => check::<affected_tests::AffectedTestsCliArgs>("affected-tests", args)?,
        "dep-graph" => check::<dep_graph::DepGraphCliArgs>("dep-graph", args)?,
        "refs" => check::<refs::RefsCliArgs>("refs", args)?,
        "repo-map" => repo_map::parse_repo_map_args(args)?.is_some(),
        "pack" => pack::parse_pack_args(args)?.is_some(),
        "trace" => check::<trace::TraceArgs>("trace", args)?,
        "verify-delta" => check::<verify::DeltaArgs>("verify-delta", args)?,
        "semantic-refs" => check::<semantic_refs::SemanticRefsCliArgs>("semantic-refs", args)?,
        "analyze" => return analyze::parse_readme_args(args),
        "verify" => verify::parse_verify_args(args)?.is_some(),
        "search" => return search::parse_readme_args(args),
        "apply" => return apply::parse_readme_args(args).await,
        _ => {
            return Err(CliOutcome::usage_err(format!(
                "missing README parser for {command}"
            )));
        }
    };
    if !parsed {
        return Err(CliOutcome::usage_err(
            "unexpected help instead of parsed arguments",
        ));
    }
    Ok(())
}

#[tokio::test]
async fn readme_code_examples_parse() {
    for (at, args) in readme::examples(readme::Group::Code) {
        let (command, tail) = args.split_first().expect("command");
        parse(command, tail)
            .await
            .unwrap_or_else(|out| panic!("{at}: {args:?}: {out:?}"));
    }
}

#[tokio::test]
async fn readme_enforces_standalone_file_limits() {
    for (command, limit) in [
        ("repo-map", agyrs_analyze::MAX_REPO_MAP_FILES),
        ("pack", agyrs_analyze::MAX_PACK_FILES),
    ] {
        let args = |n: usize| ["--max-files".into(), n.to_string()];
        parse(command, &args(limit)).await.unwrap();
        assert!(parse(command, &args(limit + 1)).await.is_err(), "{command}");
    }
}

#[tokio::test]
async fn readme_rejects_unknown_commands_and_flags() {
    assert!(parse("unknown-command", &[]).await.is_err());
    assert!(
        parse("checkpoint", &["wrong".into(), "last".into()])
            .await
            .is_err()
    );
    assert!(parse("checkpoint", &["rollback".into()]).await.is_err());
    for args in [
        vec!["--action", "diff_impact", "--focus", "src"],
        vec!["task_context", "--path", "src"],
        vec!["lsp_status", "--path", "a.rs", "--path", "b.rs"],
    ] {
        let args = args.into_iter().map(String::from).collect::<Vec<_>>();
        assert!(parse("analyze", &args).await.is_err(), "{args:?}");
    }
    for command in ["read", "analyze", "verify", "search", "apply"] {
        assert!(
            parse(command, &["--obsolete-flag".into()]).await.is_err(),
            "{command}"
        );
    }
}
