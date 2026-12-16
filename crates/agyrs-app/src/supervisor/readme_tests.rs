use crate::options::Options;
use crate::registry::Registry;

#[path = "../../../../tests/readme_cli.rs"]
mod readme;

#[test]
fn readme_host_examples_parse() {
    for (at, args) in readme::examples(readme::Group::Host) {
        let opts = Options::parse(args).unwrap_or_else(|error| panic!("{at}: {error}"));
        match opts.command.as_deref() {
            Some("schema") => {
                let registry = Registry::select(
                    opts.profile,
                    opts.tools.as_deref(),
                    opts.eager.as_deref(),
                    opts.read_only,
                )
                .unwrap_or_else(|error| panic!("{at}: {error}"));
                let output = registry.schema_with_skills(
                    &opts.args,
                    opts.schema_host,
                    crate::guides::skill_bundle,
                );
                assert_eq!(output.exit_code, 0, "{at}: {}", output.stderr);
            }
            Some("reload") => {
                let parsed = super::reload_cli::parse_reload_args(&opts.args)
                    .unwrap_or_else(|error| panic!("{at}: {error}"));
                assert!(parsed.is_some(), "{at}: unexpected reload help");
            }
            other => panic!("{at}: unexpected host command {other:?}"),
        }
    }
}
