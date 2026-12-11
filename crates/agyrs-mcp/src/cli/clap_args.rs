//! Shared `clap` derive argument blocks, value parsers, and error adapters for CLI subcommands.

use super::options::{
    CLI_MAX_BYTES_CEILING, CliOutcome, CommonCliFlags, insert_opt, split_flag, unknown_option_error,
};
pub(crate) use super::options::{parse_cli_bool, parse_ranged_int};
use agyrs_analyze::{
    MAX_PACK_FILES, MAX_REFS_RESULTS, MAX_REPO_MAP_FILES, MIN_PACK_FILES, MIN_REFS_RESULTS,
    MIN_REPO_MAP_FILES,
};
use agyrs_core::ToolOutput;
use agyrs_core::limits::MIN_INLINE_MAX_BYTES;
use clap::{
    Args, ColorChoice, Parser,
    error::{ContextKind, ContextValue, ErrorKind},
};
use serde_json::{Map, Value};

fn parse_max_chars(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--max-chars", 1, CLI_MAX_BYTES_CEILING)
}

fn parse_max_bytes(raw: &str) -> Result<usize, String> {
    parse_ranged_int(
        raw,
        "--max-bytes",
        MIN_INLINE_MAX_BYTES,
        CLI_MAX_BYTES_CEILING,
    )
}

fn parse_timeout(raw: &str) -> Result<u64, String> {
    parse_ranged_int(raw, "--timeout", 1, 600)
}

fn parse_max_results(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--max-results", MIN_REFS_RESULTS, MAX_REFS_RESULTS)
}

fn parse_max_files(raw: &str) -> Result<usize, String> {
    parse_ranged_int(
        raw,
        "--max-files",
        MIN_REPO_MAP_FILES.min(MIN_PACK_FILES),
        MAX_REPO_MAP_FILES.max(MAX_PACK_FILES),
    )
}

fn parse_positive_line(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--line", 1, usize::MAX)
}

fn parse_character_col(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--character", 0, usize::MAX)
}

pub(crate) fn resolve_negatable_bool(positive: Option<bool>, negate: bool) -> Option<bool> {
    if negate { Some(false) } else { positive }
}

/// Normalizes `--from-deps [N]` before `clap` parsing so `--from-deps` only consumes a
/// following token when it is strictly ASCII digits, never stealing a positional file path.
pub(crate) fn normalize_from_deps_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            out.extend_from_slice(&args[i..]);
            break;
        }
        // Preserve the literal value of path/pattern options, even when it
        // spells "--from-deps" or "--".
        if matches!(
            args[i].as_str(),
            "-p" | "--path"
                | "--include"
                | "--exclude"
                | "--focus"
                | "--def-file"
                | "--cwd"
                | "--json-file"
                | "-o"
                | "--out"
        ) && i + 1 < args.len()
        {
            out.extend_from_slice(&args[i..i + 2]);
            i += 2;
            continue;
        }
        if args[i] == "--from-deps" {
            if let Some(next) = args.get(i + 1)
                && !next.is_empty()
                && next.chars().all(|c| c.is_ascii_digit())
            {
                out.push(format!("--from-deps={next}"));
                i += 2;
                continue;
            }
            out.push("--from-deps=1".to_string());
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn map_clap_error<T>(subcmd: &str, err: clap::Error) -> Result<Option<T>, CliOutcome> {
    if err.kind() == ErrorKind::DisplayHelp {
        return Ok(None);
    }
    if err.kind() == ErrorKind::UnknownArgument
        && let Some(ContextValue::String(raw)) = err.get(ContextKind::InvalidArg)
    {
        let (flag, _) = split_flag(raw);
        if flag.starts_with('-') {
            return Err(unknown_option_error(subcmd, flag));
        }
    }
    Err(CliOutcome::usage_err(err.to_string().trim_end()))
}

/// Parses subcommand arguments via `clap` while preserving custom `help.rs` output (`Ok(None)`),
/// exit-code-2 usage errors, and `mcp_camel_flag_hint` suggestions on unknown flags.
pub(crate) fn parse_subcommand_args<T: Parser>(
    subcmd: &'static str,
    args: &[String],
) -> Result<Option<T>, CliOutcome> {
    parse_subcommand_args_with::<T, _>(subcmd, args, T::from_arg_matches_mut)
}

pub(super) fn parse_subcommand_args_with<T: Parser, V>(
    subcmd: &'static str,
    args: &[String],
    parse: impl FnOnce(&mut clap::ArgMatches) -> Result<V, clap::Error>,
) -> Result<Option<V>, CliOutcome> {
    let cmd = T::command()
        .name(subcmd)
        .color(ColorChoice::Never)
        .args_override_self(true)
        .disable_version_flag(true);
    let argv = std::iter::once(subcmd).chain(args.iter().map(String::as_str));
    let mut matches = match cmd.try_get_matches_from(argv) {
        Ok(m) => m,
        Err(err) => return map_clap_error(subcmd, err),
    };
    match parse(&mut matches) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(err) => map_clap_error(subcmd, err),
    }
}

/// Interleave named and positional paths by their clap value indices. The analyze
/// dispatcher can reserve its first positional for the action.
pub(super) fn ordered_paths(
    matches: &clap::ArgMatches,
    positional: &str,
    skip_first: bool,
) -> Vec<String> {
    let indexed = |id: &str| {
        matches
            .indices_of(id)
            .into_iter()
            .flatten()
            .zip(matches.get_many::<String>(id).into_iter().flatten())
    };
    let mut paths: Vec<_> = indexed("path_flags")
        .chain(indexed(positional).skip(usize::from(skip_first)))
        .collect();
    paths.sort_unstable_by_key(|(index, _)| *index);
    paths.into_iter().map(|(_, path)| path.clone()).collect()
}

pub(crate) enum JsonRequestLoad<T> {
    Ready(T, Option<String>),
    ToolError(CliOutcome),
}

pub(crate) async fn load_json_request<T, F>(
    common: &mut CommonCliFlags,
    stdin_override: Option<&str>,
    subcmd: &str,
    array_wrap_key: Option<&str>,
    type_err_msg: &str,
    parser: F,
) -> Result<JsonRequestLoad<T>, CliOutcome>
where
    F: FnOnce(&Value) -> Result<T, ToolOutput>,
{
    let (payload, json_cwd) = common
        .load_json_object(stdin_override, subcmd, array_wrap_key, None, type_err_msg)
        .await?;
    common.raise_default_max_bytes_for_json_max_chars(&payload);
    match parser(&Value::Object(payload)) {
        Ok(req) => Ok(JsonRequestLoad::Ready(req, json_cwd)),
        Err(err_out) => Ok(JsonRequestLoad::ToolError(CliOutcome::from_tool_output(
            err_out,
        ))),
    }
}

/// Base global flags shared by CLI subcommands (`--cwd`, `--max-bytes`, JSON input, `--no-ipc`).
#[derive(Debug, Default, Args)]
pub(crate) struct CommonBaseArgs {
    #[arg(long, allow_hyphen_values = true)]
    pub cwd: Option<String>,
    #[arg(long, value_parser = parse_max_bytes)]
    pub max_bytes: Option<usize>,
    #[arg(long, allow_hyphen_values = true)]
    pub json_file: Option<String>,
    #[arg(long)]
    pub json_stdin: bool,
    #[arg(long)]
    pub no_ipc: bool,
}

impl CommonBaseArgs {
    pub(crate) fn into_common_flags_with(
        self,
        max_chars: Option<usize>,
        timeout_secs: Option<u64>,
    ) -> CommonCliFlags {
        let mut flags = CommonCliFlags::new();
        flags.cwd = self.cwd;
        flags.max_chars = max_chars;
        if let Some(mb) = self.max_bytes {
            flags.max_bytes = mb;
            flags.max_bytes_explicit = true;
        }
        if let Some(ts) = timeout_secs {
            flags.timeout_secs = ts;
        }
        flags.json_file = self.json_file;
        flags.json_stdin = self.json_stdin;
        flags.no_ipc = self.no_ipc;
        flags
    }

    pub(crate) fn into_common_flags(self) -> CommonCliFlags {
        self.into_common_flags_with(None, None)
    }
}

/// Global flags for subcommands that support both `--max-chars` and `--timeout`.
#[derive(Debug, Default, Args)]
pub(crate) struct CommonClapArgs {
    #[command(flatten)]
    pub base: CommonBaseArgs,
    #[arg(long, value_parser = parse_max_chars)]
    pub max_chars: Option<usize>,
    #[arg(long, value_parser = parse_timeout)]
    pub timeout: Option<u64>,
}

impl CommonClapArgs {
    pub(crate) fn into_common_flags(self) -> CommonCliFlags {
        self.base
            .into_common_flags_with(self.max_chars, self.timeout)
    }
}

/// Global flags for subcommands that support `--timeout` without `--max-chars`.
#[derive(Debug, Default, Args)]
pub(crate) struct CommonTimeoutArgs {
    #[command(flatten)]
    pub base: CommonBaseArgs,
    #[arg(long, value_parser = parse_timeout)]
    pub timeout: Option<u64>,
}

impl CommonTimeoutArgs {
    pub(crate) fn into_common_flags(self) -> CommonCliFlags {
        self.base.into_common_flags_with(None, self.timeout)
    }
}

/// Global flags for subcommands that support `--max-chars` without `--timeout`.
#[derive(Debug, Default, Args)]
pub(crate) struct CommonMaxCharsArgs {
    #[command(flatten)]
    pub base: CommonBaseArgs,
    #[arg(long, value_parser = parse_max_chars)]
    pub max_chars: Option<usize>,
}

impl CommonMaxCharsArgs {
    pub(crate) fn into_common_flags(self) -> CommonCliFlags {
        self.base.into_common_flags_with(self.max_chars, None)
    }
}

/// Repeatable `-p` / `--path` scope flags shared by analysis subcommands.
#[derive(Debug, Default, Args)]
pub(crate) struct PathFlagsArgs {
    #[arg(short = 'p', long = "path", allow_hyphen_values = true)]
    pub path_flags: Vec<String>,
}

/// Shared git diff base/staged selector (`--base`, `--staged` / `--cached`).
#[derive(Debug, Default, Args)]
pub(crate) struct GitDiffBaseArgs {
    #[arg(long)]
    pub base: Option<String>,
    #[arg(
        long,
        alias = "cached",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub staged: Option<bool>,
}

impl GitDiffBaseArgs {
    pub(crate) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "base", self.base.as_deref());
        insert_opt(payload, "staged", self.staged);
    }
}

/// Shared git diff seed (`--base`, `--staged`/`--cached`, `--diff`) for `repo-map`, `pack`, and `analyze`.
#[derive(Debug, Default, Args)]
pub(crate) struct GitDiffSeedArgs {
    #[command(flatten)]
    pub git_base: GitDiffBaseArgs,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub diff: Option<bool>,
}

impl GitDiffSeedArgs {
    pub(crate) fn apply_to(
        self,
        req_base: &mut Option<String>,
        req_staged: &mut bool,
        req_diff: &mut bool,
    ) -> Result<(), CliOutcome> {
        if let Some(b) = self.git_base.base {
            *req_base = Some(b);
        }
        if let Some(s) = self.git_base.staged {
            *req_staged = s;
        }
        if self.diff == Some(false) && (req_base.is_some() || *req_staged) {
            return Err(CliOutcome::usage_err(
                "Error: --base/--staged cannot be combined with --diff=false.",
            ));
        }
        if let Some(d) = self.diff {
            *req_diff = d;
        } else if req_base.is_some() || *req_staged {
            *req_diff = true;
        }
        Ok(())
    }

    pub(crate) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        self.git_base.insert_into_payload(payload);
        insert_opt(payload, "diff", self.diff);
    }
}

/// Shared `--exclude-tests[=bool]` flag across analysis subcommands.
#[derive(Debug, Default, Args)]
pub(crate) struct ExcludeTestsArg {
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub exclude_tests: Option<bool>,
}

/// Shared `--max-results <N>` (`1..=200`) flag across `refs`, `diagnostics`, `semantic-refs`, and `analyze`.
#[derive(Debug, Default, Args)]
pub(crate) struct MaxResultsArg {
    #[arg(long, value_parser = parse_max_results)]
    pub max_results: Option<usize>,
}

/// Shared `--def-file <FILE>` flag across `refs`, `semantic-refs`, and `analyze`.
#[derive(Debug, Default, Args)]
pub(crate) struct DefFileArg {
    #[arg(long, allow_hyphen_values = true)]
    pub def_file: Option<String>,
}

/// Shared `--max-files <N>` (`1..=200`) flag across `repo-map`, `pack`, and `analyze`.
#[derive(Debug, Default, Args)]
pub(crate) struct MaxFilesArg {
    #[arg(long, value_parser = parse_max_files)]
    pub max_files: Option<usize>,
}

/// Shared `--line`, `--character`, and `--symbol` flags across `semantic-refs`, `rename-symbol`, and `analyze`.
#[derive(Debug, Default, Args)]
pub(crate) struct SemanticPositionArgs {
    #[arg(long, value_parser = parse_positive_line)]
    pub line: Option<usize>,
    #[arg(long, value_parser = parse_character_col)]
    pub character: Option<usize>,
    #[arg(long)]
    pub symbol: Option<String>,
}

impl SemanticPositionArgs {
    pub(crate) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "line", self.line);
        insert_opt(payload, "character", self.character);
        insert_opt(payload, "symbol", self.symbol.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[derive(Debug, Parser)]
    struct SampleArgs {
        #[arg(
            short = 'e',
            long = "exported",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "true",
            value_parser = parse_cli_bool
        )]
        exported: Option<bool>,
        #[arg(long, overrides_with = "exported")]
        no_exported: bool,
        #[command(flatten)]
        common: CommonClapArgs,
        paths: Vec<String>,
    }

    #[test]
    fn parse_subcommand_args_handles_help_hints_bools_and_overrides() {
        assert!(
            parse_subcommand_args::<SampleArgs>("outline", &vec_s(&["--help"]))
                .expect("help ok")
                .is_none()
        );
        assert!(
            parse_subcommand_args::<SampleArgs>("outline", &vec_s(&["-h"]))
                .expect("short help ok")
                .is_none()
        );

        let parsed =
            parse_subcommand_args::<SampleArgs>("outline", &vec_s(&["--exported", "a.rs"]))
                .expect("parse ok")
                .expect("not help");
        assert_eq!(parsed.exported, Some(true));
        assert_eq!(parsed.paths, vec_s(&["a.rs"]));
        assert!(!parsed.common.into_common_flags().no_ipc);

        let short_eq = parse_subcommand_args::<SampleArgs>("outline", &vec_s(&["-e=1", "a.rs"]))
            .expect("short eq ok")
            .expect("not help");
        assert_eq!(short_eq.exported, Some(true));
        assert_eq!(short_eq.paths, vec_s(&["a.rs"]));

        let neg_wins = parse_subcommand_args::<SampleArgs>(
            "outline",
            &vec_s(&["--exported", "--no-exported", "a.rs"]),
        )
        .expect("neg wins")
        .expect("not help");
        assert_eq!(
            resolve_negatable_bool(neg_wins.exported, neg_wins.no_exported),
            Some(false)
        );

        let pos_wins = parse_subcommand_args::<SampleArgs>(
            "outline",
            &vec_s(&["--no-exported", "--exported", "a.rs"]),
        )
        .expect("pos wins")
        .expect("not help");
        assert_eq!(
            resolve_negatable_bool(pos_wins.exported, pos_wins.no_exported),
            Some(true)
        );

        let bad_pure =
            parse_subcommand_args::<SampleArgs>("outline", &vec_s(&["--no-ipc=false", "a.rs"]))
                .expect_err("pure switch with value must fail");
        assert_eq!(bad_pure.exit_code, 2);

        for (flag, expected) in [("--exportedOnly", "'--exported'"), ("-p", "positional")] {
            let err = parse_subcommand_args::<SampleArgs>("outline", &vec_s(&[flag, "a.rs"]))
                .expect_err("unknown flag must fail");
            assert_eq!(err.exit_code, 2);
            assert!(
                err.stderr.contains("Hint:") && err.stderr.contains(expected),
                "flag={flag}, stderr={}",
                err.stderr
            );
        }
    }

    #[test]
    fn normalize_from_deps_args_preserves_paths_and_double_dash() {
        assert_eq!(
            normalize_from_deps_args(&vec_s(&["--from-deps", "src/lib.rs"])),
            vec_s(&["--from-deps=1", "src/lib.rs"])
        );
        assert_eq!(
            normalize_from_deps_args(&vec_s(&["--from-deps", "3", "src/lib.rs"])),
            vec_s(&["--from-deps=3", "src/lib.rs"])
        );
        assert_eq!(
            normalize_from_deps_args(&vec_s(&["--from-deps=2", "src/lib.rs"])),
            vec_s(&["--from-deps=2", "src/lib.rs"])
        );
        assert_eq!(
            normalize_from_deps_args(&vec_s(&["--", "--from-deps", "3"])),
            vec_s(&["--", "--from-deps", "3"])
        );
    }
}
