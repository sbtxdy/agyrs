use super::clap_args::{CommonClapArgs, parse_cli_bool, parse_ranged_int, parse_subcommand_args};
use super::options::{CliOutcome, insert_opt, parse_encoding_flag, resolve_cli_cwd};
use agyrs_core::ToolOutput;
use agyrs_outline::MAX_SLICE_CONTEXT_LINES;
use clap::Parser;
use serde_json::{Map, Value, json};

fn parse_context_lines(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--context", 0, MAX_SLICE_CONTEXT_LINES)
}

#[derive(Debug, Parser)]
pub(super) struct ReadCliArgs {
    #[arg(long)]
    since_rev: Option<String>,
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true", value_parser = parse_cli_bool)]
    dedup: Option<bool>,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long)]
    kind: Option<String>,
    #[arg(long)]
    encoding: Option<String>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    skeleton_fallback: Option<bool>,
    #[arg(long)]
    preview_lines: Option<std::num::NonZeroUsize>,
    #[arg(short = 'C', long, value_parser = parse_context_lines)]
    context: Option<usize>,
    #[command(flatten)]
    common: CommonClapArgs,
    raw_slices: Vec<String>,
}

fn parse_symbol_locator(raw: &str, path: &str, raw_symbol: &str) -> Result<Value, CliOutcome> {
    if raw_symbol == "::" {
        return Err(CliOutcome::usage_err(format!(
            "Invalid slice '{raw}'. Missing symbol name after '::::'."
        )));
    }
    if let Some((sym, ctx_raw)) = raw_symbol.rsplit_once('~') {
        // Preserve C++ destructor names like `~Foo`, `Foo::~Foo`, or `Foo.~Foo` while treating
        // trailing `~N` after a symbol identifier as surrounding context lines.
        let is_destructor_tilde = sym.is_empty() || sym.ends_with("::") || sym.ends_with('.');
        if !is_destructor_tilde {
            let ctx = if !ctx_raw.is_empty() && ctx_raw.bytes().all(|b| b.is_ascii_digit()) {
                ctx_raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n <= MAX_SLICE_CONTEXT_LINES)
            } else {
                None
            };
            let Some(context_lines) = ctx else {
                return Err(CliOutcome::usage_err(format!(
                    "Invalid symbol context '~{ctx_raw}' in '{raw}'. Expected integer 0..={MAX_SLICE_CONTEXT_LINES}."
                )));
            };
            return Ok(json!({
                "path": path,
                "symbol": sym,
                "context_lines": context_lines,
            }));
        }
        if sym == "::" {
            return Err(CliOutcome::usage_err(format!(
                "Invalid slice '{raw}'. Missing symbol name after '::::'."
            )));
        }
    }
    Ok(json!({"path": path, "symbol": raw_symbol}))
}

fn parse_locator(raw: &str) -> Result<Value, CliOutcome> {
    if let Some((path, symbol)) = raw.split_once("::")
        && !path.is_empty()
        && !symbol.is_empty()
    {
        return parse_symbol_locator(raw, path, symbol);
    }
    if let Some((path, range)) = raw.rsplit_once(':')
        && !path.is_empty()
    {
        if let Some((start, end)) = range.split_once('-')
            && let Ok(start) = start.parse::<usize>()
        {
            if end.is_empty() {
                return Ok(json!({"path":path, "start_line":start}));
            }
            if let Ok(end) = end.parse::<usize>() {
                return Ok(json!({"path":path, "start_line":start, "end_line":end}));
            }
        }
        if let Some((line, radius)) = range.split_once('~')
            && let Ok(line) = line.parse::<usize>()
        {
            if radius.is_empty() {
                return Ok(json!({"path":path,"line":line}));
            }
            if let Ok(radius) = radius.parse::<usize>() {
                return Ok(json!({"path":path, "line":line, "radius":radius}));
            }
        }
        let is_drive_prefix = path.len() == 1 && path.as_bytes()[0].is_ascii_alphabetic();
        if !is_drive_prefix
            && !path.trim().is_empty()
            && !range.is_empty()
            && range.bytes().all(|b| b.is_ascii_digit())
            && let Ok(line) = range.parse::<usize>()
            && line >= 1
        {
            return Ok(json!({"path": path, "line": line}));
        }
    }
    // A drive colon is valid in both absolute and drive-relative Windows paths.
    let drive = raw.as_bytes().get(1) == Some(&b':') && raw.as_bytes()[0].is_ascii_alphabetic();
    let path = if drive { &raw[2..] } else { raw };
    if !raw.trim().is_empty()
        && !path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(path)
            .contains(':')
    {
        return Ok(json!({"path":raw}));
    }
    Err(CliOutcome::usage_err(format!(
        "Invalid slice '{raw}'. Use path, path:42, path:10-, path:10-40, path:42~8, path::Symbol, path::Symbol~N, or path::::TopSymbol."
    )))
}

fn apply_default_symbol_selection(
    slices: &mut [Value],
    context_lines: Option<usize>,
    kind: Option<&str>,
) -> Result<(), CliOutcome> {
    if context_lines.is_none() && kind.is_none() {
        return Ok(());
    }
    let mut applied_any = false;
    for slice in slices.iter_mut() {
        if let Some(obj) = slice.as_object_mut()
            && obj.contains_key("symbol")
        {
            applied_any = true;
            if let Some(ctx) = context_lines {
                obj.entry("context_lines").or_insert_with(|| json!(ctx));
            }
            if let Some(kind) = kind {
                obj.insert("kind".into(), json!(kind));
            }
        }
    }
    if !applied_any {
        return Err(CliOutcome::usage_err(
            "Error: --context (-C) and --kind only apply to symbol slices (path::Symbol). Use path:LINE~RADIUS for line slices.",
        ));
    }
    Ok(())
}

fn read_outcome(mut output: ToolOutput) -> CliOutcome {
    let metadata = output.structured_content.take();
    let mut outcome = CliOutcome::from_tool_output(output);
    if outcome.exit_code == 0
        && let Some(arguments) = metadata
            .as_ref()
            .and_then(|data| data.pointer("/cursor/arguments"))
        && arguments.is_object()
    {
        // Keep stdout within the requested character budget. A compact hint alone
        // cannot be replayed, so allow redirecting stderr straight to --json-stdin.
        let request = arguments.to_string();
        if !outcome
            .stdout
            .contains(&format!("[resume request: {request}]"))
        {
            outcome.stderr = request;
        }
    }
    outcome
}

pub(super) async fn run_read_cli(
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<ReadCliArgs>("read", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("read").unwrap_or_default(),
        ));
    };

    let encoding = match cli.encoding.as_deref() {
        None => None,
        Some(raw) => Some(parse_encoding_flag(raw)?.1),
    };
    let mut slices = Vec::with_capacity(cli.raw_slices.len());
    for raw in &cli.raw_slices {
        slices.push(parse_locator(raw)?);
    }
    let mut common = cli.common.into_common_flags();

    let (mut payload, json_cwd) = if common.wants_json(!slices.is_empty(), stdin) {
        if !slices.is_empty() {
            return Err(CliOutcome::usage_err(
                "Use positional slices or JSON input separately.",
            ));
        }
        if cli.context.is_some() || cli.kind.is_some() {
            return Err(CliOutcome::usage_err(
                "Error: --context (-C) or --kind cannot be combined with JSON input; set context_lines or kind on each symbol slice.",
            ));
        }
        common
            .load_json_object(
                stdin,
                "read",
                Some("slices"),
                None,
                "Expected {slices:[...]} or an array.",
            )
            .await?
    } else {
        if slices.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: read requires at least one slice locator or --json-stdin/--json-file. Run `agyrs read --help`.",
            ));
        }
        apply_default_symbol_selection(&mut slices, cli.context, cli.kind.as_deref())?;
        (Map::from_iter([("slices".into(), json!(slices))]), None)
    };
    common.raise_default_max_bytes_for_json_max_chars(&payload);
    insert_opt(&mut payload, "max_chars", common.max_chars);
    let minimum = agyrs_core::limits::MIN_SLICE_MAX_CHARS;
    if payload
        .get("max_chars")
        .and_then(Value::as_u64)
        .is_some_and(|limit| limit < minimum as u64)
    {
        return Err(CliOutcome::usage_err(format!(
            "Error: max_chars must be at least {minimum}."
        )));
    }
    insert_opt(&mut payload, "encoding", encoding);
    insert_opt(&mut payload, "since_rev", cli.since_rev);
    insert_opt(&mut payload, "dedup", cli.dedup);
    insert_opt(&mut payload, "session_id", cli.session_id);
    insert_opt(&mut payload, "skeleton_fallback", cli.skeleton_fallback);
    insert_opt(&mut payload, "preview_lines", cli.preview_lines);
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
    let output = match crate::ipc::client::try_forward_tool(
        "read_slices",
        &payload,
        &cwd,
        cfg.inline_max_bytes,
        cfg.call_timeout_secs,
        common.no_ipc,
    )
    .await
    {
        Some(output) => output,
        None => {
            crate::hooks::read_slices(Value::Object(payload), &cwd, cfg, Default::default()).await
        }
    };
    Ok(read_outcome(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locators_preserve_drive_and_qualified_member_names() {
        assert_eq!(
            parse_locator(r"C:\foo.rs:3-5").expect("range"),
            json!({"path":r"C:\foo.rs","start_line":3,"end_line":5})
        );
        assert_eq!(
            parse_locator("a.rs::Point::new").expect("symbol")["symbol"],
            "Point::new"
        );
        assert_eq!(parse_locator("a.rs:42~8").expect("hit")["radius"], 8);
        for path in [
            "ordinary.rs",
            r"C:\src\file.rs",
            r"C:relative.rs",
            r"\\?\C:\src\file.rs",
        ] {
            assert_eq!(
                parse_locator(path).expect("bare file"),
                json!({"path":path})
            );
        }
        assert_eq!(
            parse_locator("a:3-5").expect("one-letter filename"),
            json!({"path":"a","start_line":3,"end_line":5})
        );
        assert_eq!(
            parse_locator("a.rs:12-").expect("resume"),
            json!({"path":"a.rs","start_line":12})
        );
        assert!(parse_locator("a.rs:bad~").is_err());
    }

    #[test]
    fn locators_parse_single_line_and_guard_windows_drive_paths() {
        assert_eq!(
            parse_locator("src/main.rs:42").expect("single line"),
            json!({"path": "src/main.rs", "line": 42})
        );
        assert_eq!(
            parse_locator(r"D:\repo\src\main.rs:42").expect("windows abs single line"),
            json!({"path": r"D:\repo\src\main.rs", "line": 42})
        );
        assert_eq!(
            parse_locator("./a.rs:1").expect("dot-relative single line"),
            json!({"path": "./a.rs", "line": 1})
        );
        assert_eq!(
            parse_locator("C:file.rs:7").expect("drive-relative single line"),
            json!({"path": "C:file.rs", "line": 7})
        );
        assert_eq!(
            parse_locator(r"\\?\C:\src\file.rs:12").expect("verbatim single line"),
            json!({"path": r"\\?\C:\src\file.rs", "line": 12})
        );
        for drive_path in [r"C:\foo", "D:foo", "C:", "C:123"] {
            assert_eq!(
                parse_locator(drive_path).expect("drive path preserved"),
                json!({"path": drive_path})
            );
        }
        for invalid in ["a.rs:0", "a.rs:+42", "a.rs:"] {
            let err = parse_locator(invalid).expect_err("invalid single-line locator");
            assert_eq!(err.exit_code, 2, "raw={invalid}");
        }
    }

    #[tokio::test]
    async fn read_since_rev_cli_never_assumes_an_unseen_baseline() {
        let source = std::fs::read_to_string("Cargo.toml").unwrap();
        let rev = agyrs_core::rev::content_rev(&agyrs_core::encoding::normalize_crlf_cow(&source));
        let output = run_read_cli(
            &[
                "--no-ipc".into(),
                "--since-rev".into(),
                rev,
                "--session-id".into(),
                "cli-unseen-history".into(),
                "Cargo.toml".into(),
            ],
            None,
        )
        .await
        .unwrap();
        assert_ne!(output.exit_code, 0);
        assert!(
            output.stderr.contains("baseline unavailable")
                || output.stdout.contains("baseline unavailable")
        );
    }

    #[tokio::test]
    async fn run_read_cli_rejects_empty_args_with_usage_exit_code() {
        let empty = run_read_cli(&[], None)
            .await
            .expect_err("empty read args must fail with usage error");
        assert_eq!(empty.exit_code, 2);
        assert!(empty.stdout.is_empty());
        assert!(
            empty.stderr.contains("at least one slice locator")
                && empty.stderr.contains("agyrs read --help"),
            "stderr: {}",
            empty.stderr
        );

        let flags_only = run_read_cli(&["--no-ipc".to_string()], None)
            .await
            .expect_err("flags-only read args must fail with usage error");
        assert_eq!(flags_only.exit_code, 2);
        assert!(flags_only.stderr.contains("at least one slice locator"));
    }

    #[test]
    fn locators_parse_symbol_context_top_level_and_destructors() {
        assert_eq!(
            parse_locator("a.rs::foo~5").expect("symbol with context"),
            json!({"path": "a.rs", "symbol": "foo", "context_lines": 5})
        );
        assert_eq!(
            parse_locator("a.rs::::foo").expect("top-level symbol"),
            json!({"path": "a.rs", "symbol": "::foo"})
        );
        assert_eq!(
            parse_locator("a.rs::::foo~5").expect("top-level symbol with context"),
            json!({"path": "a.rs", "symbol": "::foo", "context_lines": 5})
        );
        assert_eq!(
            parse_locator("a.rs::Point::new~0").expect("qualified symbol with zero context"),
            json!({"path": "a.rs", "symbol": "Point::new", "context_lines": 0})
        );
        assert_eq!(
            parse_locator(r"C:\src\a.rs::::foo~3").expect("windows abs top-level with context"),
            json!({"path": r"C:\src\a.rs", "symbol": "::foo", "context_lines": 3})
        );
        assert_eq!(
            parse_locator("a.cpp::Foo::~Foo").expect("cpp destructor preserved"),
            json!({"path": "a.cpp", "symbol": "Foo::~Foo"})
        );
        assert_eq!(
            parse_locator("a.cpp::Foo::~Foo~4").expect("cpp destructor with context"),
            json!({"path": "a.cpp", "symbol": "Foo::~Foo", "context_lines": 4})
        );
        assert_eq!(
            parse_locator("a.cpp::~Foo").expect("bare destructor preserved"),
            json!({"path": "a.cpp", "symbol": "~Foo"})
        );

        for invalid in [
            "a.rs::foo~",
            "a.rs::foo~abc",
            "a.rs::foo~-1",
            "a.rs::foo~201",
            "a.rs::::",
            "a.rs::::~5",
        ] {
            let err = parse_locator(invalid).expect_err("invalid symbol context locator");
            assert_eq!(err.exit_code, 2, "raw={invalid}, stderr={}", err.stderr);
        }
    }

    #[tokio::test]
    async fn read_cli_context_flag_applies_to_symbol_slices_and_validates_misuse() {
        let mut mixed = vec![
            parse_locator("a.rs::foo").expect("plain sym"),
            parse_locator("a.rs::::top").expect("top-level sym"),
            parse_locator("a.rs::bar~1").expect("explicit ctx sym"),
            parse_locator("a.rs:10-20").expect("range"),
        ];
        apply_default_symbol_selection(&mut mixed, Some(4), None).expect("apply default context");
        assert_eq!(
            mixed[0],
            json!({"path": "a.rs", "symbol": "foo", "context_lines": 4})
        );
        assert_eq!(
            mixed[1],
            json!({"path": "a.rs", "symbol": "::top", "context_lines": 4})
        );
        assert_eq!(
            mixed[2],
            json!({"path": "a.rs", "symbol": "bar", "context_lines": 1})
        );
        assert_eq!(
            mixed[3],
            json!({"path": "a.rs", "start_line": 10, "end_line": 20})
        );

        let mut non_symbol = vec![parse_locator("a.rs:10-20").expect("range")];
        let err = apply_default_symbol_selection(&mut non_symbol, Some(4), None)
            .expect_err("--context without symbol slice must fail");
        assert_eq!(err.exit_code, 2);
        assert!(err.stderr.contains("--context"));

        let dir = std::env::temp_dir().join(format!("agyrs-read-ctx-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("sample.rs"),
            "// before-line-1\n// before-line-2\nfn target() {\n    let x = 1;\n}\n// after-line-1\n// after-line-2\n",
        )
        .expect("write sample.rs");
        let cwd = dir.to_string_lossy().into_owned();

        let by_flag = run_read_cli(
            &[
                "--no-ipc".into(),
                "--cwd".into(),
                cwd.clone(),
                "--context".into(),
                "1".into(),
                "sample.rs::target".into(),
            ],
            None,
        )
        .await
        .expect("read --context 1");
        assert_eq!(by_flag.exit_code, 0, "stderr: {}", by_flag.stderr);
        assert!(
            by_flag.stdout.contains("before-line-2"),
            "{}",
            by_flag.stdout
        );
        assert!(
            by_flag.stdout.contains("after-line-1"),
            "{}",
            by_flag.stdout
        );
        assert!(
            !by_flag.stdout.contains("before-line-1"),
            "context=1 should not include line 1: {}",
            by_flag.stdout
        );

        let by_short_and_inline = run_read_cli(
            &[
                "--no-ipc".into(),
                "--cwd".into(),
                cwd.clone(),
                "-C".into(),
                "2".into(),
                "sample.rs::target~1".into(),
            ],
            None,
        )
        .await
        .expect("per-slice ~1 overrides -C 2");
        assert_eq!(by_short_and_inline.exit_code, 0);
        assert!(
            !by_short_and_inline.stdout.contains("before-line-1"),
            "explicit ~1 must override -C 2: {}",
            by_short_and_inline.stdout
        );

        let by_eq = run_read_cli(
            &[
                "--no-ipc".into(),
                "--cwd".into(),
                cwd.clone(),
                "--context=2".into(),
                "sample.rs::target".into(),
            ],
            None,
        )
        .await
        .expect("read --context=2");
        assert_eq!(by_eq.exit_code, 0, "stderr: {}", by_eq.stderr);
        assert!(by_eq.stdout.contains("before-line-1"), "{}", by_eq.stdout);
        assert!(by_eq.stdout.contains("after-line-2"), "{}", by_eq.stdout);

        let bad_ctx = run_read_cli(
            &["--context".into(), "201".into(), "sample.rs::target".into()],
            None,
        )
        .await
        .expect_err("out-of-range context must fail");
        assert_eq!(bad_ctx.exit_code, 2);

        let json_mix = run_read_cli(
            &["--context".into(), "2".into(), "--json-stdin".into()],
            Some(r#"{"slices":[{"path":"sample.rs","symbol":"target"}]}"#),
        )
        .await
        .expect_err("--context with JSON must fail");
        assert_eq!(json_mix.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compact_cli_page_replays_mixed_slices_from_stderr() {
        let dir = std::env::temp_dir().join(format!("agyrs-read-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = format!("{}\nlast line\n", "汉字".repeat(100));
        std::fs::write(dir.join("data.txt"), &source).unwrap();
        let flags = [
            "--no-ipc".into(),
            "--json-stdin".into(),
            "--max-bytes=4096".into(),
        ];
        let input = json!({"cwd":dir, "encoding":"utf-8", "session_id":"default", "max_chars":64,
            "slices":[{"path":"data.txt"}, {"path":"missing.txt"}]});
        let first = run_read_cli(&flags, Some(&input.to_string()))
            .await
            .unwrap();
        assert_eq!(first.exit_code, 0, "{first:?}");
        assert!(first.stdout.chars().count() <= 64);
        let args: Value = serde_json::from_str(&first.stderr).expect("replayable CLI request");
        let expected_dir = agyrs_core::paths::strip_windows_verbatim(
            agyrs_core::paths::canonicalize_best_effort(&dir),
        );
        assert_eq!(
            std::path::Path::new(args["cwd"].as_str().unwrap()),
            expected_dir
        );
        assert_eq!(args["session_id"], "default");
        assert_eq!(args["encoding"], "utf-8");
        let shown = first
            .stdout
            .lines()
            .next()
            .unwrap()
            .strip_prefix("1:")
            .unwrap();
        let slices = &args["slices"];
        assert_eq!(
            slices[0]["expected_rev"],
            agyrs_core::rev::content_rev(&source)
        );
        assert_eq!(slices[0]["start_char"], shown.chars().count());
        assert!(
            slices[1]["error_cursor"]
                .as_str()
                .unwrap()
                .starts_with("1:")
        );

        let rest = run_read_cli(&flags, Some(&first.stderr)).await.unwrap();
        assert_eq!(rest.exit_code, 0, "{rest:?}");
        assert!(rest.stderr.is_empty());
        let tail = rest
            .stdout
            .lines()
            .find_map(|s| s.strip_prefix("1:"))
            .unwrap();
        assert_eq!(format!("{shown}{tail}"), source.lines().next().unwrap());
        assert!(rest.stdout.contains("2:last line") && rest.stdout.contains("[slices[1]]"));
        std::fs::remove_file(dir.join("data.txt")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cli_keeps_an_inline_request_once_and_preserves_tool_errors() {
        let args = json!({"cwd":"/work", "slices":[{"path":"test", "start_line":3}]});
        let text = format!("2:abc\n[resume request: {args}]");
        let output = ToolOutput {
            text: text.clone(),
            is_error: false,
            structured_content: Some(agyrs_core::continuation::page("read_slices", args, 1)),
        };
        assert_eq!(read_outcome(output), CliOutcome::ok(text));
        let error = "cursor budget exceeded";
        assert_eq!(
            read_outcome(ToolOutput::err(error)),
            CliOutcome::tool_err(error)
        );
    }

    #[tokio::test]
    async fn run_read_cli_rejects_unsupported_encoding_with_usage_exit_code() {
        let err = run_read_cli(&["--encoding".into(), "latin1".into(), "a.rs".into()], None)
            .await
            .expect_err("unsupported encoding must fail with usage error");
        assert_eq!(err.exit_code, 2);
        assert!(err.stdout.is_empty());
        assert!(
            err.stderr.contains("latin1")
                && err.stderr.contains("utf-8")
                && err.stderr.contains("gb18030"),
            "stderr: {}",
            err.stderr
        );
    }

    #[tokio::test]
    async fn read_preview_lines_is_opt_in_and_rejects_zero() {
        let mut args = vec![
            "--no-ipc".into(),
            "--cwd".into(),
            env!("CARGO_MANIFEST_DIR").into(),
            "--preview-lines".into(),
            "1".into(),
            "src/cli/read.rs".into(),
        ];
        let out = run_read_cli(&args, None)
            .await
            .expect("read --preview-lines");
        assert_eq!(out.exit_code, 0, "{out:?}");
        assert!(out.stdout.contains("showing L1-1 of "), "{out:?}");
        assert!(out.stdout.contains("lines omitted") && out.stdout.contains("read_slices"));
        args[4] = "0".into();
        let err = run_read_cli(&args, None).await.unwrap_err();
        assert_eq!(err.exit_code, 2);
        assert!(err.stderr.contains("--preview-lines"));
    }

    #[tokio::test]
    async fn run_read_cli_accepts_skeleton_fallback_flag() {
        let dir = std::env::temp_dir().join(format!("agyrs-read-skel-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("big.rs");
        let mut src = String::from("pub fn first_fn() -> usize { 1 }\n");
        for i in 0..40 {
            src.push_str(&format!("pub fn pad_{i}() -> usize {{ {i} }}\n"));
        }
        std::fs::write(&file, &src).expect("write");

        let out = run_read_cli(
            &[
                "--cwd".into(),
                dir.to_string_lossy().into_owned(),
                "--skeleton-fallback".into(),
                "--max-chars".into(),
                "260".into(),
                "big.rs".into(),
            ],
            None,
        )
        .await
        .expect("read --skeleton-fallback ok");
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert!(out.stdout.contains("first_fn"), "stdout: {}", out.stdout);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
