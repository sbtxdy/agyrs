use super::{Cli, CliCommand, audit_cmd, exec_args};
use clap::Parser;

#[path = "../../../../tests/readme_cli.rs"]
mod readme;

fn parse(args: &[String]) -> Result<(), String> {
    let argv = std::iter::once("agyrs").chain(args.iter().map(String::as_str));
    let cli = Cli::try_parse_from(argv).map_err(|error| error.to_string())?;
    match cli.command {
        Some(CliCommand::Exec(request)) => exec_args::resolve_exec_input(&request).map(|_| ()),
        Some(CliCommand::Audit(args)) if args.subcommand.is_none() => {
            audit_cmd::build_audit_filter(&args.query).map(|_| ())
        }
        Some(_) => Ok(()),
        None => Err("expected a shell command".into()),
    }
}

#[test]
fn readme_shell_examples_parse() {
    for (at, args) in readme::examples(readme::Group::Shell) {
        parse(&args).unwrap_or_else(|error| panic!("{at}: {args:?}: {error}"));
    }
}

#[test]
fn readme_rejects_obsolete_audit_options() {
    let doc = "`agyrs audit --failures`\n```bash\nprintf '%s' '{}' | agyrs audit --last 10\nagyrs audit --id a --errors\nagyrs exec --stdin-json --command whoami\n```";
    let examples = readme::extract(readme::Group::Shell, "example.md", doc);
    assert_eq!(examples.len(), 4);
    for (at, args) in examples {
        assert!(parse(&args).is_err(), "{at}: {args:?}");
    }
}
