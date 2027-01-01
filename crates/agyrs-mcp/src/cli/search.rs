//! `agyrs search` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, insert_if_true, insert_opt, join_git_tokens, parse_encoding_flag,
    parse_enum_flag, parse_inline_bool_flag, reject_inline_flag_value, resolve_cli_cwd, split_flag,
    take_int_flag, take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use agyrs_search::{
    DEFAULT_MAX_RESULTS, EnclosingRole, FuzzyFileSearch, GlobKind, MAX_CONTEXT_LINES,
    MAX_MAX_DEPTH, MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS,
    MIN_MAX_RESULTS, OutputMode, SearchQueryType, SortBy, run_batch_search,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

#[derive(Default, PartialEq)]
struct QueryFlags {
    query_type: Option<String>,
    path_filter: Option<String>,
    globs: Vec<String>,
    kind: Option<String>,
    file_type: Option<String>,
    language: Option<String>,
    output_mode: Option<String>,
    sort_by: Option<String>,
    case_sensitive: Option<bool>,
    multiline: Option<bool>,
    context_lines: Option<usize>,
    max_results: Option<usize>,
    max_line_chars: Option<usize>,
    max_depth: Option<usize>,
    include_ignored: Option<bool>,
    with_stats: Option<bool>,
    encoding: Option<String>,
    word_boundary: Option<bool>,
    enclosing: Option<bool>,
    enclosing_role: Option<String>,
    exclude_comments: Option<bool>,
    exclude_tests: Option<bool>,
    definition_body: Option<bool>,
    exclude_strings: Option<bool>,
}

#[derive(Default)]
struct ParsedSearchCli {
    query: QueryFlags,
    common: CommonCliFlags,
    positionals: Vec<String>,
    fuzzy: bool,
}

enum SearchCliParseOutcome {
    Ready(Box<ParsedSearchCli>),
    Immediate(CliOutcome),
}

fn is_git_trailing_global_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--cwd" | "--max-chars" | "--max-bytes" | "--timeout" | "--no-ipc"
    )
}

fn parse_search_cli_args(args: &[String]) -> Result<SearchCliParseOutcome, CliOutcome> {
    let mut parsed = ParsedSearchCli::default();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        if after_double_dash {
            parsed.positionals.push(args[i].clone());
            i += 1;
            continue;
        }
        let in_git_tail = parsed
            .query
            .query_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("git"))
            && !parsed.positionals.is_empty();
        if in_git_tail {
            if args[i] == "--" {
                parsed.positionals.push(args[i].clone());
                after_double_dash = true;
                i += 1;
                continue;
            }
            let (flag, inline_val) = split_flag(&args[i]);
            if is_git_trailing_global_flag(flag) {
                parsed
                    .common
                    .try_parse_flag(flag, inline_val, args, &mut i, true, true)?;
                i += 1;
                continue;
            }
            parsed.positionals.push(args[i].clone());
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
                return Ok(SearchCliParseOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("search").unwrap_or(""),
                )));
            }
            "--fuzzy" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.fuzzy = true;
            }
            "-t" | "--type" => {
                parsed.query.query_type = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-p" | "--path" => {
                parsed.query.path_filter = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-g" | "--glob" => parsed
                .query
                .globs
                .push(take_value(args, &mut i, inline_val, flag)?),
            "--kind" => parsed.query.kind = Some(take_value(args, &mut i, inline_val, "--kind")?),
            "--file-type" => {
                parsed.query.file_type = Some(take_value(args, &mut i, inline_val, "--file-type")?);
            }
            "--language" => {
                parsed.query.language = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-m" | "--mode" | "--output-mode" => {
                parsed.query.output_mode = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "--sort" | "--sort-by" => {
                parsed.query.sort_by = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-i" | "--ignore-case" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.query.case_sensitive = Some(false);
            }
            "-s" | "--case-sensitive" => {
                parsed.query.case_sensitive = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "-U" | "--multiline" => {
                parsed.query.multiline = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "-C" | "--context" | "--context-lines" => {
                parsed.query.context_lines = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    0,
                    MAX_CONTEXT_LINES,
                )?);
            }
            "--max-results" => {
                parsed.query.max_results = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-results",
                    MIN_MAX_RESULTS,
                    MAX_MAX_RESULTS,
                )?);
            }
            "--max-line-chars" => {
                parsed.query.max_line_chars = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-line-chars",
                    MIN_MAX_LINE_CHARS,
                    MAX_MAX_LINE_CHARS,
                )?);
            }
            "--max-depth" => {
                parsed.query.max_depth = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-depth",
                    MIN_MAX_DEPTH,
                    MAX_MAX_DEPTH,
                )?);
            }
            "--include-ignored" => {
                parsed.query.include_ignored = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--with-stats" => {
                parsed.query.with_stats = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--encoding" => {
                parsed.query.encoding = Some(take_value(args, &mut i, inline_val, "--encoding")?);
            }
            "-w" | "--word" | "--word-boundary" => {
                parsed.query.word_boundary = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--enclosing" => {
                parsed.query.enclosing = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--role" | "--enclosing-role" => {
                parsed.query.enclosing_role = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "--definition-body" => {
                parsed.query.definition_body = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--exclude-tests" => {
                parsed.query.exclude_tests = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--no-comments" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.query.exclude_comments = Some(true);
            }
            "--exclude-comments" => {
                parsed.query.exclude_comments = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--no-strings" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.query.exclude_strings = Some(true);
            }
            "--exclude-strings" => {
                parsed.query.exclude_strings = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--code-only" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.query.exclude_comments = Some(true);
                parsed.query.exclude_strings = Some(true);
            }
            _ if parsed
                .common
                .try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("search", other));
            }
            pos => parsed.positionals.push(pos.to_string()),
        }
        i += 1;
    }

    Ok(SearchCliParseOutcome::Ready(Box::new(parsed)))
}

fn canonical_option<T: std::str::FromStr>(
    value: Option<&str>,
    default: &str,
    name: &str,
    supported: &str,
) -> Result<String, CliOutcome> {
    let Some(value) = value else {
        return Ok(default.to_owned());
    };
    parse_enum_flag::<T>(value, name, supported)?;
    Ok(value.trim().to_ascii_lowercase())
}

impl QueryFlags {
    fn positional_query(self, positionals: &[String]) -> Result<Value, CliOutcome> {
        let Some(first) = positionals.first() else {
            return Err(CliOutcome::usage_err(
                "Error: missing search <PATTERN> (or pass --json-file / --json-stdin). Run `agyrs search --help`.",
            ));
        };
        let kind = canonical_option::<SearchQueryType>(
            self.query_type.as_deref(),
            "text",
            "query type",
            "text, regex, glob, git, fuzzy, symbol, ast",
        )?;
        let pattern = if kind == "git" {
            join_git_tokens(positionals)
        } else if positionals.len() > 1 {
            return Err(CliOutcome::usage_err(format!(
                "Error: unexpected extra argument '{}'. Use -p/--path to restrict a directory or --json-stdin for batch queries.",
                positionals[1]
            )));
        } else {
            first.clone()
        };
        let glob_kind = canonical_option::<GlobKind>(
            self.kind.as_deref(),
            "file",
            "kind",
            "file, directory, all",
        )?;
        let mode = canonical_option::<OutputMode>(
            self.output_mode.as_deref(),
            "content",
            "output_mode",
            "content, files_with_matches, count, summary, totals",
        )?;
        let sort_by =
            canonical_option::<SortBy>(self.sort_by.as_deref(), "path", "sort_by", "path, mtime")?;
        let role = canonical_option::<EnclosingRole>(
            self.enclosing_role.as_deref(),
            "all",
            "enclosing_role",
            "all, def, ref",
        )?;
        let encoding = self
            .encoding
            .as_deref()
            .map(parse_encoding_flag)
            .transpose()?
            .map(|(_, label)| label);
        let mut query = Map::from_iter([
            ("type".into(), json!(kind)),
            ("pattern".into(), json!(pattern)),
        ]);
        insert_opt(&mut query, "kind", self.kind.map(|_| glob_kind));
        insert_opt(&mut query, "output_mode", self.output_mode.map(|_| mode));
        insert_opt(&mut query, "sort_by", self.sort_by.map(|_| sort_by));
        insert_opt(&mut query, "context_lines", self.context_lines);
        insert_opt(&mut query, "path", self.path_filter);
        if !self.globs.is_empty() {
            query.insert("glob".into(), json!(self.globs.join(",")));
        }
        insert_opt(&mut query, "file_type", self.file_type);
        insert_opt(&mut query, "language", self.language);
        insert_opt(&mut query, "encoding", encoding);
        insert_opt(&mut query, "case_sensitive", self.case_sensitive);
        // Positional -t fuzzy keeps the CLI limit even when forwarded to batch_search.
        let max_results = self
            .max_results
            .or((kind == "fuzzy").then_some(DEFAULT_MAX_RESULTS));
        insert_opt(&mut query, "max_results", max_results);
        insert_opt(&mut query, "max_line_chars", self.max_line_chars);
        insert_opt(&mut query, "max_depth", self.max_depth);
        // Omitted permits automatic short previews. An explicit false disables them.
        insert_opt(&mut query, "definition_body", self.definition_body);
        for (name, flag) in [
            ("multiline", self.multiline),
            ("include_ignored", self.include_ignored),
            ("with_stats", self.with_stats),
            ("word_boundary", self.word_boundary),
            ("exclude_comments", self.exclude_comments),
            ("exclude_tests", self.exclude_tests),
            ("exclude_strings", self.exclude_strings),
        ] {
            insert_if_true(&mut query, name, flag.unwrap_or(false));
        }
        if self.enclosing.unwrap_or(false) || role != "all" {
            query.insert("enclosing".into(), Value::Bool(true));
            query.insert("enclosing_role".into(), json!(role));
        }
        Ok(Value::Object(query))
    }
}

fn run_fuzzy_cli(
    mut query: QueryFlags,
    common: CommonCliFlags,
    positionals: &[String],
) -> Result<CliOutcome, CliOutcome> {
    if common.json_file.is_some() || common.json_stdin {
        return Err(CliOutcome::usage_err(
            "Error: --fuzzy requires positional search terms.",
        ));
    }
    let pattern = positionals.join(" ");
    if pattern.trim().is_empty() {
        return Err(CliOutcome::usage_err(
            "Error: missing fuzzy file name or path fragment.",
        ));
    }
    let path = query.path_filter.take();
    let search = FuzzyFileSearch {
        pattern: &pattern,
        path: path.as_deref(),
        max_results: query.max_results.take().unwrap_or(5),
        max_depth: query.max_depth.take(),
        include_ignored: query.include_ignored.take().unwrap_or(false),
    };
    if query != QueryFlags::default() {
        return Err(CliOutcome::usage_err(
            "Error: --fuzzy supports --path, --max-depth, --include-ignored, --max-results and global options.",
        ));
    }
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), None)?;
    let config = common.runtime_config();
    let paths = search
        .run(&cwd, config.call_timeout_secs)
        .map_err(CliOutcome::tool_err)?;
    // A displayed candidate must still be a usable path, even under a small budget.
    let mut chars_left = common.max_chars.unwrap_or(config.inline_max_bytes);
    let mut end = 0;
    for line in paths.lines() {
        let separator = usize::from(end > 0);
        let next_end = end + separator + line.len();
        let chars = separator + line.chars().count();
        if next_end > config.inline_max_bytes || chars > chars_left {
            let hint = "Increase --max-chars or --max-bytes to see the remaining fuzzy results.";
            if end == 0 {
                return Err(CliOutcome::tool_err(hint));
            }
            let mut outcome = CliOutcome::ok(&paths[..end]);
            outcome.stderr = hint.into();
            return Ok(outcome);
        }
        end = next_end;
        chars_left -= chars;
    }
    Ok(CliOutcome::ok(paths))
}

pub(crate) async fn run_search_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let ParsedSearchCli {
        query,
        mut common,
        positionals,
        fuzzy,
    } = match parse_search_cli_args(args)? {
        SearchCliParseOutcome::Immediate(out) => return Ok(out),
        SearchCliParseOutcome::Ready(parsed) => *parsed,
    };

    if fuzzy {
        return run_fuzzy_cli(query, common, &positionals);
    }

    let (mut payload, json_cwd) = if common.wants_json(!positionals.is_empty(), stdin_override) {
        if !positionals.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional pattern with --json-file / --json-stdin.",
            ));
        }
        if query != QueryFlags::default() {
            return Err(CliOutcome::usage_err(
                "Error: query-level CLI flags (e.g. --type, --mode, --path, --code-only) cannot be mixed with --json-file / --json-stdin. Put per-query options inside the JSON payload. Global options are --cwd, --max-chars, --max-bytes, --timeout and --no-ipc.",
            ));
        }
        let (payload, cwd) = common.load_json_object(
            stdin_override,
            "search",
            Some("queries"),
            Some(("queries", "pattern")),
            "Error: `search` JSON input must be {queries:[...]}, a query array, or a single query object.",
        ).await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        (payload, cwd)
    } else {
        let query = query.positional_query(&positionals)?;
        (
            Map::from_iter([("queries".into(), Value::Array(vec![query]))]),
            None,
        )
    };
    insert_opt(&mut payload, "max_chars", common.max_chars);
    let config = common.runtime_config();
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    if let Some(out) =
        try_forward_cli_ipc("batch_search", &mut payload, &cwd, &config, common.no_ipc).await
    {
        return Ok(out);
    }
    let out = run_batch_search(
        Value::Object(payload),
        &cwd,
        config,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
pub(super) fn parse_readme_args(args: &[String]) -> Result<(), CliOutcome> {
    let parsed = match parse_search_cli_args(args)? {
        SearchCliParseOutcome::Ready(parsed) => *parsed,
        SearchCliParseOutcome::Immediate(out) => return Err(out),
    };
    if !parsed.fuzzy {
        parsed.query.positional_query(&parsed.positionals)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn expect_ready(args: &[&str]) -> ParsedSearchCli {
        match parse_search_cli_args(&vec_s(args)).expect("parse ok") {
            SearchCliParseOutcome::Ready(parsed) => *parsed,
            SearchCliParseOutcome::Immediate(out) => {
                panic!("unexpected immediate outcome: {out:?}")
            }
        }
    }

    #[test]
    fn search_cli_preserves_totals_mode() {
        let parsed = expect_ready(&["--mode=TOTALS", "needle"]);
        let query = parsed.query.positional_query(&parsed.positionals).unwrap();
        assert_eq!(query["output_mode"], "totals");
    }

    #[tokio::test]
    async fn json_conflict_hint_preserves_global_options() {
        let args = vec_s(&["--json-stdin", "--no-ipc", "--type", "text"]);
        let err = run_search_cli(&args, Some("{}")).await.unwrap_err();
        assert_eq!(err.exit_code, 2);
        for flag in [
            "--cwd",
            "--max-chars",
            "--max-bytes",
            "--timeout",
            "--no-ipc",
        ] {
            assert!(err.stderr.contains(flag), "{}", err.stderr);
        }
    }

    #[test]
    fn search_cli_preserves_explicit_preview_opt_out() {
        for (args, expected) in [
            (vec!["--role=def", "needle"], None),
            (
                vec!["--role=def", "--definition-body=false", "needle"],
                Some(false),
            ),
            (
                vec!["--role=def", "--definition-body", "needle"],
                Some(true),
            ),
        ] {
            let parsed = expect_ready(&args);
            let query = parsed.query.positional_query(&parsed.positionals).unwrap();
            assert_eq!(
                query.get("definition_body").map(|v| v.as_bool().unwrap()),
                expected
            );
        }
    }

    #[tokio::test]
    async fn fuzzy_limits_survive_cli_and_batch_dispatch() {
        use agyrs_search::DEFAULT_FUZZY_MAX_RESULTS;

        let dir = std::env::temp_dir().join(format!("agyrs-fuzzy-cli-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("create workspace");
        let cwd = dir.to_str().expect("workspace path");
        for n in 0..=DEFAULT_MAX_RESULTS {
            std::fs::write(dir.join(format!("worker_{n:02}.rs")), "").expect("write candidate");
        }
        let batch = r#"{"type":"fuzzy","pattern":"worker"}"#;
        let explicit = r#"{"type":"fuzzy","pattern":"worker","max_results":12}"#;
        for (args, stdin, expected) in [
            (vec!["-t", "fuzzy", "worker"], None, DEFAULT_MAX_RESULTS),
            (vec!["--type=FUZZY", "--max-results=10", "worker"], None, 10),
            (vec!["--fuzzy", "worker"], None, 5),
            (vec!["--fuzzy", "--max-results", "7", "worker"], None, 7),
            (vec!["--json-stdin"], Some(batch), DEFAULT_FUZZY_MAX_RESULTS),
            (vec!["--json-stdin"], Some(explicit), 12),
        ] {
            let mut flags = vec_s(&["--no-ipc", "--cwd", cwd]);
            flags.extend(vec_s(&args));
            let out = run_search_cli(&flags, stdin).await.expect("search");
            assert_eq!(out.exit_code, 0, "{out:?}");
            assert_eq!(
                out.stdout.matches("worker_").count(),
                expected,
                "{args:?}: {out:?}"
            );
        }
        std::fs::remove_dir_all(dir).expect("remove workspace");
    }

    #[test]
    fn search_cli_git_accepts_trailing_global_flags_before_double_dash() {
        // 1. Trailing `--cwd` after git subcommand is parsed as global option.
        let p1 = expect_ready(&["-t", "git", "status", "--cwd", "/repo/demo"]);
        assert_eq!(p1.common.cwd.as_deref(), Some("/repo/demo"));
        assert_eq!(p1.positionals, vec_s(&["status"]));
        assert_eq!(join_git_tokens(&p1.positionals), "status");
        let implicit = p1.query.positional_query(&p1.positionals).unwrap();
        assert!(implicit.get("max_results").is_none());
        let limited = expect_ready(&["-t", "git", "--max-results", "2", "ls-files"]);
        let explicit = limited
            .query
            .positional_query(&limited.positionals)
            .unwrap();
        assert_eq!(explicit["max_results"], 2);

        // 2. Trailing `--max-chars` + `--cwd` after git flags are parsed while git flags stay intact.
        let p2 = expect_ready(&[
            "-t",
            "git",
            "log",
            "-n",
            "2",
            "--oneline",
            "--max-chars",
            "5000",
            "--cwd",
            "/repo/demo",
        ]);
        assert_eq!(p2.common.max_chars, Some(5_000));
        assert_eq!(p2.common.cwd.as_deref(), Some("/repo/demo"));
        assert_eq!(p2.positionals, vec_s(&["log", "-n", "2", "--oneline"]));
        assert_eq!(join_git_tokens(&p2.positionals), "log -n 2 --oneline");

        // 3. Git pathspec separator `--` is preserved verbatim in positionals.
        let p3 = expect_ready(&["-t", "git", "log", "--", "Cargo.toml"]);
        assert_eq!(p3.common.cwd, None);
        assert_eq!(p3.positionals, vec_s(&["log", "--", "Cargo.toml"]));
        assert_eq!(join_git_tokens(&p3.positionals), "log -- Cargo.toml");

        // 4. Tokens after `--` (even ones resembling global flags) pass straight through to git.
        let p4 = expect_ready(&["-t", "git", "log", "--", "--cwd", "not-a-flag"]);
        assert_eq!(p4.common.cwd, None);
        assert_eq!(p4.positionals, vec_s(&["log", "--", "--cwd", "not-a-flag"]));

        // 5. Explicit `--` before git subcommand is consumed and forwards everything verbatim.
        let p5 = expect_ready(&["-t", "git", "--", "status", "--cwd", "literal"]);
        assert_eq!(p5.common.cwd, None);
        assert_eq!(p5.positionals, vec_s(&["status", "--cwd", "literal"]));

        // 6. All supported trailing global flags (including `=` form) work alongside git short flags.
        let p6 = expect_ready(&[
            "-t",
            "GIT",
            "status",
            "-s",
            "--no-ipc",
            "--max-bytes=12000",
            "--timeout=45",
            "--cwd=/repo/demo",
        ]);
        assert_eq!(p6.positionals, vec_s(&["status", "-s"]));
        assert!(p6.common.no_ipc);
        assert_eq!(p6.common.max_bytes, 12_000);
        assert!(p6.common.max_bytes_explicit);
        assert_eq!(p6.common.timeout_secs, 45);
        assert_eq!(p6.common.cwd.as_deref(), Some("/repo/demo"));

        // 7. Trailing global flag missing its value returns usage error (exit 2).
        let missing_val = parse_search_cli_args(&vec_s(&["-t", "git", "status", "--cwd"]))
            .err()
            .expect("missing --cwd value must fail");
        assert_eq!(missing_val.exit_code, 2);
        assert!(missing_val.stderr.contains("--cwd"));
    }

    #[test]
    fn search_cli_validates_inline_bool_flags_and_rejects_values_on_pure_switches() {
        let p_false = expect_ready(&[
            "--case-sensitive=false",
            "--multiline=0",
            "--include-ignored=false",
            "--with-stats=0",
            "--word=false",
            "--enclosing=false",
            "--exclude-comments=false",
            "--exclude-strings=0",
            "foo",
        ]);
        assert_eq!(p_false.query.case_sensitive, Some(false));
        assert_eq!(p_false.query.multiline, Some(false));
        assert_eq!(p_false.query.include_ignored, Some(false));
        assert_eq!(p_false.query.with_stats, Some(false));
        assert_eq!(p_false.query.word_boundary, Some(false));
        assert_eq!(p_false.query.enclosing, Some(false));
        assert_eq!(p_false.query.exclude_comments, Some(false));
        assert_eq!(p_false.query.exclude_strings, Some(false));
        assert!(p_false.query != QueryFlags::default());

        let p_true = expect_ready(&[
            "-s=true",
            "-U=1",
            "--include-ignored=1",
            "--with-stats=TRUE",
            "-w=1",
            "--enclosing=true",
            "--exclude-comments=1",
            "--exclude-strings=true",
            "foo",
        ]);
        assert_eq!(p_true.query.case_sensitive, Some(true));
        assert_eq!(p_true.query.multiline, Some(true));
        assert_eq!(p_true.query.include_ignored, Some(true));
        assert_eq!(p_true.query.with_stats, Some(true));
        assert_eq!(p_true.query.word_boundary, Some(true));
        assert_eq!(p_true.query.enclosing, Some(true));
        assert_eq!(p_true.query.exclude_comments, Some(true));
        assert_eq!(p_true.query.exclude_strings, Some(true));

        let p_just_multiline_false = expect_ready(&["--multiline=false", "foo"]);
        assert!(
            p_just_multiline_false.query != QueryFlags::default(),
            "explicit --multiline=false must still be rejected if mixed with JSON input"
        );

        for bad in [
            "--case-sensitive=maybe",
            "-s=",
            "-U=2",
            "--include-ignored=yes",
            "--with-stats=nope",
            "--word=on",
            "--enclosing=off",
            "--exclude-comments=bad",
            "--exclude-strings=bad",
            "-i=false",
            "--ignore-case=true",
            "--no-comments=false",
            "--no-strings=false",
            "--code-only=false",
        ] {
            let err = parse_search_cli_args(&vec_s(&[bad, "foo"]))
                .err()
                .unwrap_or_else(|| panic!("expected usage error for {bad}"));
            assert_eq!(err.exit_code, 2, "flag={bad}, stderr={}", err.stderr);
        }
    }
}
