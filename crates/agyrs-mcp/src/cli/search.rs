//! `agyrs search` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, insert_if_true, insert_opt, join_git_tokens, parse_encoding_flag,
    parse_enum_flag, parse_inline_bool_flag, reject_inline_flag_value, resolve_cli_cwd, split_flag,
    take_int_flag, take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_core::encoding::RequestedEncoding;
use agyrs_outline::TreeSitterAstAnalyzer;
use agyrs_search::{
    BatchSearchRequest, EnclosingRole, GlobKind, MAX_CONTEXT_LINES, MAX_MAX_DEPTH,
    MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS, MIN_MAX_RESULTS,
    OutputMode, SearchQuery, SearchQueryType, SortBy, run_batch_search, run_batch_search_request,
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

#[derive(Default)]
struct ParsedSearchCli {
    query_type: Option<String>,
    path_filter: Option<String>,
    globs: Vec<String>,
    kind: Option<String>,
    file_type: Option<String>,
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
    exclude_strings: Option<bool>,
    common: CommonCliFlags,
    positionals: Vec<String>,
}

impl ParsedSearchCli {
    fn has_query_flags(&self) -> bool {
        self.query_type.is_some()
            || self.path_filter.is_some()
            || !self.globs.is_empty()
            || self.kind.is_some()
            || self.file_type.is_some()
            || self.output_mode.is_some()
            || self.sort_by.is_some()
            || self.case_sensitive.is_some()
            || self.multiline.is_some()
            || self.context_lines.is_some()
            || self.max_results.is_some()
            || self.max_line_chars.is_some()
            || self.max_depth.is_some()
            || self.include_ignored.is_some()
            || self.with_stats.is_some()
            || self.encoding.is_some()
            || self.word_boundary.is_some()
            || self.enclosing.is_some()
            || self.enclosing_role.is_some()
            || self.exclude_comments.is_some()
            || self.exclude_strings.is_some()
    }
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
            "-t" | "--type" => {
                parsed.query_type = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-p" | "--path" => {
                parsed.path_filter = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-g" | "--glob" => parsed
                .globs
                .push(take_value(args, &mut i, inline_val, flag)?),
            "--kind" => parsed.kind = Some(take_value(args, &mut i, inline_val, "--kind")?),
            "--file-type" => {
                parsed.file_type = Some(take_value(args, &mut i, inline_val, "--file-type")?);
            }
            "-m" | "--mode" | "--output-mode" => {
                parsed.output_mode = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "--sort" | "--sort-by" => {
                parsed.sort_by = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "-i" | "--ignore-case" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.case_sensitive = Some(false);
            }
            "-s" | "--case-sensitive" => {
                parsed.case_sensitive = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "-U" | "--multiline" => {
                parsed.multiline = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "-C" | "--context" | "--context-lines" => {
                parsed.context_lines = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    0,
                    MAX_CONTEXT_LINES,
                )?);
            }
            "--max-results" => {
                parsed.max_results = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-results",
                    MIN_MAX_RESULTS,
                    MAX_MAX_RESULTS,
                )?);
            }
            "--max-line-chars" => {
                parsed.max_line_chars = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-line-chars",
                    MIN_MAX_LINE_CHARS,
                    MAX_MAX_LINE_CHARS,
                )?);
            }
            "--max-depth" => {
                parsed.max_depth = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-depth",
                    MIN_MAX_DEPTH,
                    MAX_MAX_DEPTH,
                )?);
            }
            "--include-ignored" => {
                parsed.include_ignored = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--with-stats" => {
                parsed.with_stats = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--encoding" => {
                parsed.encoding = Some(take_value(args, &mut i, inline_val, "--encoding")?);
            }
            "-w" | "--word" | "--word-boundary" => {
                parsed.word_boundary = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--enclosing" => {
                parsed.enclosing = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--role" | "--enclosing-role" => {
                parsed.enclosing_role = Some(take_value(args, &mut i, inline_val, flag)?);
            }
            "--no-comments" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.exclude_comments = Some(true);
            }
            "--exclude-comments" => {
                parsed.exclude_comments = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--no-strings" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.exclude_strings = Some(true);
            }
            "--exclude-strings" => {
                parsed.exclude_strings = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--code-only" => {
                reject_inline_flag_value(flag, inline_val)?;
                parsed.exclude_comments = Some(true);
                parsed.exclude_strings = Some(true);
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

fn search_query_to_ipc_value(query: &SearchQuery, max_line_chars_explicit: bool) -> Value {
    let kind_str = match query.kind {
        GlobKind::File => "file",
        GlobKind::Directory => "directory",
        GlobKind::All => "all",
    };
    let mode_str = match query.output_mode {
        OutputMode::Content => "content",
        OutputMode::FilesWithMatches => "files_with_matches",
        OutputMode::Count => "count",
        OutputMode::Summary => "summary",
    };
    let sort_str = match query.sort_by {
        SortBy::Path => "path",
        SortBy::Mtime => "mtime",
    };
    let role_str = match query.enclosing_role {
        EnclosingRole::All => "all",
        EnclosingRole::Def => "def",
        EnclosingRole::Ref => "ref",
    };
    let mut q_obj = Map::from_iter([
        ("type".to_string(), json!(query.query_type.as_str())),
        ("pattern".to_string(), json!(query.pattern)),
        ("kind".to_string(), json!(kind_str)),
        ("output_mode".to_string(), json!(mode_str)),
        ("sort_by".to_string(), json!(sort_str)),
        ("context_lines".to_string(), json!(query.context_lines)),
    ]);
    let default_case = query.query_type != SearchQueryType::Glob;
    if query.case_sensitive_explicit || query.case_sensitive != default_case {
        q_obj.insert("case_sensitive".to_string(), json!(query.case_sensitive));
    }
    if query.has_explicit_max_results() {
        q_obj.insert("max_results".to_string(), json!(query.max_results));
    }
    if max_line_chars_explicit {
        q_obj.insert("max_line_chars".to_string(), json!(query.max_line_chars));
    }
    insert_opt(&mut q_obj, "path", query.path.as_deref());
    insert_opt(&mut q_obj, "glob", query.glob.as_deref());
    insert_opt(&mut q_obj, "max_depth", query.max_depth);
    insert_opt(&mut q_obj, "file_type", query.file_type.as_deref());
    insert_opt(&mut q_obj, "encoding", query.encoding_label.as_deref());
    insert_if_true(&mut q_obj, "multiline", query.multiline);
    insert_if_true(&mut q_obj, "include_ignored", query.include_ignored);
    insert_if_true(&mut q_obj, "with_stats", query.with_stats);
    insert_if_true(&mut q_obj, "word_boundary", query.word_boundary);
    insert_if_true(&mut q_obj, "enclosing", query.enclosing);
    if query.enclosing || query.enclosing_role != EnclosingRole::All {
        q_obj.insert("enclosing_role".to_string(), json!(role_str));
    }
    insert_if_true(&mut q_obj, "exclude_comments", query.exclude_comments);
    insert_if_true(&mut q_obj, "exclude_strings", query.exclude_strings);
    Value::Object(q_obj)
}

pub(crate) async fn run_search_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let parsed = match parse_search_cli_args(args)? {
        SearchCliParseOutcome::Immediate(out) => return Ok(out),
        SearchCliParseOutcome::Ready(parsed) => *parsed,
    };
    let has_query_flags = parsed.has_query_flags();
    let ParsedSearchCli {
        query_type,
        path_filter,
        globs,
        kind,
        file_type,
        output_mode,
        sort_by,
        case_sensitive,
        multiline,
        context_lines,
        max_results,
        max_line_chars,
        max_depth,
        include_ignored,
        with_stats,
        encoding,
        word_boundary,
        enclosing,
        enclosing_role,
        exclude_comments,
        exclude_strings,
        mut common,
        positionals,
    } = parsed;

    let analyzer = Arc::new(TreeSitterAstAnalyzer);

    if common.wants_json(!positionals.is_empty(), stdin_override) {
        if !positionals.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional pattern with --json-file / --json-stdin.",
            ));
        }
        if has_query_flags {
            return Err(CliOutcome::usage_err(
                "Error: query-level CLI flags (e.g. --type, --mode, --path, --code-only) cannot be mixed with --json-file / --json-stdin; put per-query options inside the JSON payload (only --cwd, --max-chars, --max-bytes, --timeout apply globally).",
            ));
        }
        let (mut payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "search",
                Some("queries"),
                Some(("queries", "pattern")),
                "Error: `search` JSON input must be {queries:[...]}, a query array, or a single query object.",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        insert_opt(&mut payload, "max_chars", common.max_chars);
        let config = common.runtime_config();
        let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
        if let Some(out) = try_forward_cli_ipc(
            "batch_search",
            &mut payload,
            &base_cwd,
            &config,
            common.no_ipc,
        )
        .await
        {
            return Ok(out);
        }
        let out = run_batch_search(Value::Object(payload), &base_cwd, config, analyzer).await;
        return Ok(CliOutcome::from_tool_output(out));
    }

    if positionals.is_empty() {
        return Err(CliOutcome::usage_err(
            "Error: missing search <PATTERN> (or pass --json-file / --json-stdin). Run `agyrs search --help`.",
        ));
    }

    let parsed_type: SearchQueryType = match query_type.as_deref() {
        None => SearchQueryType::Text,
        Some(raw) => parse_enum_flag(raw, "query type", "text, regex, glob, git")?,
    };
    let pattern = if parsed_type == SearchQueryType::Git {
        join_git_tokens(&positionals)
    } else if positionals.len() > 1 {
        return Err(CliOutcome::usage_err(format!(
            "Error: unexpected extra argument '{}'. Use -p/--path to restrict a directory or --json-stdin for batch queries.",
            positionals[1]
        )));
    } else {
        positionals[0].clone()
    };

    let parsed_kind: GlobKind = match kind.as_deref() {
        None => GlobKind::File,
        Some(raw) => parse_enum_flag(raw, "kind", "file, directory, all")?,
    };
    let parsed_mode: OutputMode = match output_mode.as_deref() {
        None => OutputMode::Content,
        Some(raw) => parse_enum_flag(
            raw,
            "output_mode",
            "content, files_with_matches, count, summary",
        )?,
    };
    let parsed_sort: SortBy = match sort_by.as_deref() {
        None => SortBy::Path,
        Some(raw) => parse_enum_flag(raw, "sort_by", "path, mtime")?,
    };
    let parsed_role: EnclosingRole = match enclosing_role.as_deref() {
        None => EnclosingRole::All,
        Some(raw) => parse_enum_flag(raw, "enclosing_role", "all, def, ref")?,
    };
    let (parsed_enc, enc_label) = match encoding.as_deref() {
        None => (RequestedEncoding::Auto, None),
        Some(raw) => {
            let (enc, label) = parse_encoding_flag(raw)?;
            (enc, Some(label))
        }
    };

    let mut query = SearchQuery::new(parsed_type, pattern);
    query.path = path_filter;
    if !globs.is_empty() {
        query.glob = Some(globs.join(","));
    }
    query.kind = parsed_kind;
    query.file_type = file_type;
    query.multiline = multiline.unwrap_or(false);
    query.output_mode = parsed_mode;
    query.sort_by = parsed_sort;
    query.case_sensitive = case_sensitive.unwrap_or(parsed_type != SearchQueryType::Glob);
    query.case_sensitive_explicit = case_sensitive.is_some();
    if let Some(c) = context_lines {
        query.context_lines = c;
    }
    if let Some(mr) = max_results {
        query.max_results = mr;
        query.max_results_explicit = true;
    }
    let max_line_chars_explicit = max_line_chars.is_some();
    if let Some(mlc) = max_line_chars {
        query.max_line_chars = mlc;
    }
    query.max_depth = max_depth;
    query.include_ignored = include_ignored.unwrap_or(false);
    query.with_stats = with_stats.unwrap_or(false);
    query.encoding = parsed_enc;
    query.encoding_label = enc_label;
    query.word_boundary = word_boundary.unwrap_or(false);
    query.enclosing = enclosing.unwrap_or(false) || parsed_role != EnclosingRole::All;
    query.enclosing_role = parsed_role;
    query.exclude_comments = exclude_comments.unwrap_or(false);
    query.exclude_strings = exclude_strings.unwrap_or(false);

    let config = common.runtime_config();
    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), None)?;
    if !common.no_ipc {
        let mut ipc_args = Map::from_iter([(
            "queries".to_string(),
            Value::Array(vec![search_query_to_ipc_value(
                &query,
                max_line_chars_explicit,
            )]),
        )]);
        insert_opt(&mut ipc_args, "max_chars", common.max_chars);
        if let Some(out) = try_forward_cli_ipc(
            "batch_search",
            &mut ipc_args,
            &base_cwd,
            &config,
            common.no_ipc,
        )
        .await
        {
            return Ok(out);
        }
    }
    let req = BatchSearchRequest {
        queries: vec![query],
        max_chars: common.max_chars,
    };
    let out = run_batch_search_request(req, &base_cwd, config, analyzer).await;
    Ok(CliOutcome::from_tool_output(out))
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
    fn search_cli_git_accepts_trailing_global_flags_before_double_dash() {
        // 1. Trailing `--cwd` after git subcommand is parsed as global option.
        let p1 = expect_ready(&["-t", "git", "status", "--cwd", "/repo/demo"]);
        assert_eq!(p1.common.cwd.as_deref(), Some("/repo/demo"));
        assert_eq!(p1.positionals, vec_s(&["status"]));
        assert_eq!(join_git_tokens(&p1.positionals), "status");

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
        assert_eq!(p_false.case_sensitive, Some(false));
        assert_eq!(p_false.multiline, Some(false));
        assert_eq!(p_false.include_ignored, Some(false));
        assert_eq!(p_false.with_stats, Some(false));
        assert_eq!(p_false.word_boundary, Some(false));
        assert_eq!(p_false.enclosing, Some(false));
        assert_eq!(p_false.exclude_comments, Some(false));
        assert_eq!(p_false.exclude_strings, Some(false));
        assert!(p_false.has_query_flags());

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
        assert_eq!(p_true.case_sensitive, Some(true));
        assert_eq!(p_true.multiline, Some(true));
        assert_eq!(p_true.include_ignored, Some(true));
        assert_eq!(p_true.with_stats, Some(true));
        assert_eq!(p_true.word_boundary, Some(true));
        assert_eq!(p_true.enclosing, Some(true));
        assert_eq!(p_true.exclude_comments, Some(true));
        assert_eq!(p_true.exclude_strings, Some(true));

        let p_just_multiline_false = expect_ready(&["--multiline=false", "foo"]);
        assert!(
            p_just_multiline_false.has_query_flags(),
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
