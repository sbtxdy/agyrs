//! Argument parsing, mutual-exclusion validation, and `ExecuteRequest` assembly for `agyrs exec`.

use crate::exec::{ExecOptions, Runtime};
use crate::output::StreamEncoding;
use crate::session::{ExecuteRequest, OneShotExecInput, validate_execute_request};
use crate::shared::limits::{MAX_CLI_REQUEST_BYTES, OUTPUT_CAP_BYTES, RUNTIME_NAMES};
use agyrs_core::encoding::has_utf8_bom;
use clap::Args;
use serde_json::Value;

/// CLI flags and positional input for `agyrs exec` (alias: `run`).
#[derive(Debug, Clone, Default, Args)]
pub struct ExecArgs {
    /// Positional JSON request object, or `-` to read one UTF-8 JSON request from stdin
    #[arg(value_name = "JSON|-")]
    pub input: Option<String>,
    /// Read one UTF-8 JSON request object from stdin until EOF
    #[arg(long)]
    pub stdin_json: bool,
    /// Save complete raw stdout and stderr bytes in a new per-run directory
    #[arg(long, value_name = "DIR")]
    pub log_dir: Option<String>,
    /// Pretty-print JSON output
    #[arg(long)]
    pub pretty: bool,
    /// Command source to execute (named mode)
    #[arg(long, value_name = "CMD")]
    pub command: Option<String>,
    #[arg(
        long,
        value_name = "PROGRAM",
        help = "Local .exe, .cmd or .bat by absolute path or PATH name. Omit --shell and --login."
    )]
    pub program: Option<String>,
    #[arg(
        long = "arg",
        value_name = "VALUE",
        allow_hyphen_values = true,
        help = "Literal program argument (repeat for each value)"
    )]
    pub args: Vec<String>,
    /// Target runtime: bash, pwsh, or python
    #[arg(long, value_name = "SHELL")]
    pub shell: Option<String>,
    /// Working directory path
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
    /// Execution lifetime timeout in milliseconds (1000-3600000)
    #[arg(long, value_name = "MS")]
    pub timeout_ms: Option<u64>,
    /// Start Bash as a login shell (`-lc`)
    #[arg(long)]
    pub login: bool,
    /// UTF-8 stdin text supplied to the child process (<= 1 MiB)
    #[arg(long, value_name = "TEXT")]
    pub stdin: Option<String>,
    /// Merge stderr into stdout
    #[arg(long)]
    pub merge_stderr: bool,
    /// Preserve ANSI escape sequences in decoded output (`strip_ansi: false`)
    #[arg(long)]
    pub no_strip_ansi: bool,
    /// Output decoder: auto, utf-16le, or gb18030
    #[arg(long, value_name = "ENC")]
    pub encoding: Option<String>,
    /// Return only the last N bytes per stream (1-65536)
    #[arg(long, value_name = "N")]
    pub tail_bytes: Option<usize>,
    /// Return only the last N lines per stream (1-1000)
    #[arg(long, value_name = "N")]
    pub tail_lines: Option<usize>,
    /// Filter output lines with a Rust regex (1–4096 UTF-16 code units)
    #[arg(long, value_name = "RE")]
    pub filter_regex: Option<String>,
    /// Surrounding context lines for `--filter-regex` (0-20)
    #[arg(long, value_name = "N")]
    pub context_lines: Option<usize>,
    /// Ignore case in `--filter-regex`
    #[arg(long)]
    pub case_insensitive: bool,
    /// Maximum head preview bytes per stream (1-65536)
    #[arg(long, value_name = "N")]
    pub max_output_bytes: Option<usize>,
    /// Compact noisy build/test logs with first-error source context (excludes --filter-regex/--tail-*)
    #[arg(long)]
    pub verify_compact: bool,
    /// Record verification evidence independently of output compaction.
    #[arg(long)]
    pub verify_record: bool,
    /// Preserve successful stdout and compact only failing build/test logs.
    #[arg(long, conflicts_with = "verify_compact")]
    pub verify_compact_on_fail: bool,
    /// Compact recognized long build/test logs. Use --log-dir to retain raw bytes.
    #[arg(long, conflicts_with_all = ["verify_compact", "verify_compact_on_fail"])]
    pub verify_compact_auto: bool,
    /// Render structural digest for JSON/CSV/markdown/long-text output (excludes --verify-compact/--filter-regex/--tail-*).
    #[arg(long, conflicts_with_all = ["verify_compact", "verify_compact_on_fail"])]
    pub digest: bool,
}

impl ExecArgs {
    /// Returns `true` if any flag belonging exclusively to named execution mode was supplied.
    pub fn has_named_exec_args(&self) -> bool {
        self.command.is_some()
            || self.program.is_some()
            || !self.args.is_empty()
            || self.shell.is_some()
            || self.cwd.is_some()
            || self.timeout_ms.is_some()
            || self.login
            || self.stdin.is_some()
            || self.merge_stderr
            || self.no_strip_ansi
            || self.encoding.is_some()
            || self.tail_bytes.is_some()
            || self.tail_lines.is_some()
            || self.filter_regex.is_some()
            || self.context_lines.is_some()
            || self.case_insensitive
            || self.max_output_bytes.is_some()
            || self.verify_compact
            || self.verify_record
            || self.verify_compact_on_fail
            || self.verify_compact_auto
            || self.digest
    }
}

/// Origin label used for JSON request parsing error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JsonOrigin {
    Stdin,
    PositionalArg,
}

impl JsonOrigin {
    fn expected_object_error(self) -> &'static str {
        match self {
            Self::Stdin => "Expected one UTF-8 JSON object on stdin.",
            Self::PositionalArg => "Expected one UTF-8 JSON object argument.",
        }
    }
}

/// Validated input source for `agyrs exec`.
#[derive(Debug)]
pub(crate) enum ResolvedExecInput {
    /// Caller must read bounded UTF-8 JSON from stdin (`--stdin-json` or positional `-`).
    StdinJson,
    /// Request already parsed and validated from positional JSON or named flags.
    Ready(Box<ExecuteRequest>),
}

fn parse_stream_encoding(flag: &str, raw: &str) -> Result<StreamEncoding, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(StreamEncoding::Auto),
        "utf-16le" => Ok(StreamEncoding::Utf16Le),
        "gb18030" => Ok(StreamEncoding::Gb18030),
        _ => Err(format!(
            "Invalid {flag} `{raw}`. Expected one of: auto, utf-16le, gb18030."
        )),
    }
}

/// Parse and validate one UTF-8 JSON execution request (optional BOM, <= 16 MiB, strict fields).
pub(crate) fn parse_request_bytes(
    bytes: &[u8],
    origin: JsonOrigin,
) -> Result<ExecuteRequest, String> {
    if bytes.len() > MAX_CLI_REQUEST_BYTES {
        return Err("The JSON request exceeds 16 MiB.".to_string());
    }
    let body = if has_utf8_bom(bytes) {
        &bytes[3..]
    } else {
        bytes
    };
    let text = std::str::from_utf8(body).map_err(|_| origin.expected_object_error().to_string())?;
    let raw_val: Value =
        serde_json::from_str(text).map_err(|_| origin.expected_object_error().to_string())?;
    if !raw_val.is_object() {
        return Err(origin.expected_object_error().to_string());
    }
    crate::shared::schemas::reject_v3_legacy_keys("exec", &raw_val)?;
    let parsed: OneShotExecInput = serde_json::from_value(raw_val).map_err(|e| e.to_string())?;
    let req = parsed.into_execute_request()?;
    let _ = validate_execute_request(&req)?;
    Ok(req)
}

fn build_named_request(args: &ExecArgs) -> Result<ExecuteRequest, String> {
    if args.command.is_none() && args.program.is_none() {
        return Err("Named execution mode requires --command <CMD> or --program <PROGRAM>.".into());
    }
    let shell = args
        .shell
        .as_deref()
        .map(|raw| {
            Runtime::parse(raw).ok_or_else(|| {
                format!(
                    "Invalid --shell `{raw}`. Expected one of: {}.",
                    RUNTIME_NAMES.join(", ")
                )
            })
        })
        .transpose()?;
    let encoding = args
        .encoding
        .as_deref()
        .map(|raw| parse_stream_encoding("--encoding", raw))
        .transpose()?;
    if let Some(n) = args.tail_bytes
        && (n == 0 || n > OUTPUT_CAP_BYTES)
    {
        return Err(format!(
            "--tail-bytes must be between 1 and {OUTPUT_CAP_BYTES}."
        ));
    }

    let options = ExecOptions {
        encoding,
        max_output_bytes: args.max_output_bytes,
        tail_bytes: args.tail_bytes,
        tail_lines: args.tail_lines,
        filter_regex: args.filter_regex.clone(),
        context_lines: args.context_lines,
        case_sensitive: args.case_insensitive.then_some(false),
        strip_ansi: args.no_strip_ansi.then_some(false),
        merge_stderr: args.merge_stderr.then_some(true),
        verify_compact: if args.verify_compact_on_fail {
            Some(crate::exec::VerifyCompact::OnFail)
        } else if args.verify_compact_auto {
            Some(crate::exec::VerifyCompact::Auto)
        } else {
            args.verify_compact
                .then_some(crate::exec::VerifyCompact::Always)
        },
        digest: args.digest.then_some(true),
    };

    let req = OneShotExecInput {
        command: args.command.clone(),
        program: args.program.clone(),
        args: (args.program.is_some() || !args.args.is_empty()).then(|| args.args.clone()),
        shell,
        cwd: args.cwd.clone(),
        stdin: args.stdin.clone(),
        login: args.login.then_some(true),
        verify_record: args.verify_record.then_some(true),
        timeout_ms: args.timeout_ms,
        options,
    }
    .into_execute_request()?;
    let _ = validate_execute_request(&req)?;
    Ok(req)
}

/// Validate mutual exclusion across `--stdin-json`, positional JSON/`-`, and named flags,
/// check `--log-dir`, and construct the validated request when stdin is not needed.
pub(crate) fn resolve_exec_input(args: &ExecArgs) -> Result<ResolvedExecInput, String> {
    let has_stdin_flag = args.stdin_json;
    let has_positional = args.input.is_some();
    let has_named = args.has_named_exec_args();

    let mode_count =
        usize::from(has_stdin_flag) + usize::from(has_positional) + usize::from(has_named);
    if mode_count == 0 {
        return Err(
            "Specify one input mode: --stdin-json (or positional '-'), positional JSON, --command <CMD>, or --program <PROGRAM> [--arg <VALUE>]..."
                .to_string(),
        );
    }
    if mode_count > 1 {
        return Err(
            "Cannot combine --stdin-json, positional JSON/'-', and named execution flags (--command / options). Choose exactly one input mode."
                .to_string(),
        );
    }
    if args.log_dir.as_deref().is_some_and(|d| d.trim().is_empty()) {
        return Err("--log-dir requires a non-empty directory path.".to_string());
    }

    if has_stdin_flag {
        return Ok(ResolvedExecInput::StdinJson);
    }
    if let Some(ref positional) = args.input {
        if positional == "-" {
            return Ok(ResolvedExecInput::StdinJson);
        }
        let req = parse_request_bytes(positional.as_bytes(), JsonOrigin::PositionalArg)?;
        return Ok(ResolvedExecInput::Ready(Box::new(req)));
    }
    Ok(ResolvedExecInput::Ready(Box::new(build_named_request(
        args,
    )?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_args_build_exact_equivalent_execute_request_to_json() {
        let named_args = ExecArgs {
            command: Some("echo hi".to_string()),
            shell: Some("pwsh".to_string()),
            cwd: Some(r"D:\agyrs".to_string()),
            timeout_ms: Some(12_000),
            login: false,
            stdin: Some("payload".to_string()),
            merge_stderr: true,
            no_strip_ansi: true,
            encoding: Some("gb18030".to_string()),
            tail_lines: Some(25),
            filter_regex: Some("hi".to_string()),
            context_lines: Some(2),
            case_insensitive: true,
            max_output_bytes: Some(2048),
            ..ExecArgs::default()
        };
        let ResolvedExecInput::Ready(named_req) = resolve_exec_input(&named_args).unwrap() else {
            panic!("expected Ready request");
        };

        let raw_json = json!({
            "command": "echo hi",
            "shell": "pwsh",
            "cwd": r"D:\agyrs",
            "timeout_ms": 12_000,
            "login": false,
            "stdin": "payload",
            "options": {
                "merge_stderr": true,
                "strip_ansi": false,
                "encoding": "gb18030",
                "tail_lines": 25,
                "filter_regex": "hi",
                "context_lines": 2,
                "case_sensitive": false,
                "max_output_bytes": 2048
            }
        })
        .to_string();
        let pos_args = ExecArgs {
            input: Some(raw_json),
            ..ExecArgs::default()
        };
        let ResolvedExecInput::Ready(pos_req) = resolve_exec_input(&pos_args).unwrap() else {
            panic!("expected Ready request");
        };

        assert_eq!(
            serde_json::to_value(&named_req).unwrap(),
            serde_json::to_value(&pos_req).unwrap()
        );
        assert!(named_req.one_shot);
        assert_eq!(named_req.options.strip_ansi, Some(false));
    }

    #[test]
    fn rejects_missing_mode_mutual_exclusion_conflicts_and_invalid_values() {
        // No mode at all -> error without touching stdin.
        let empty = resolve_exec_input(&ExecArgs::default()).unwrap_err();
        assert!(empty.contains("--stdin-json"));
        assert!(empty.contains("--command"));

        // --stdin-json + --command -> conflict.
        assert!(
            resolve_exec_input(&ExecArgs {
                stdin_json: true,
                command: Some("echo hi".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );

        // Positional JSON + --command -> conflict.
        assert!(
            resolve_exec_input(&ExecArgs {
                input: Some(r#"{"command":"echo a"}"#.to_string()),
                command: Some("echo b".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );

        // --stdin-json + positional JSON -> conflict.
        assert!(
            resolve_exec_input(&ExecArgs {
                stdin_json: true,
                input: Some(r#"{"command":"echo a"}"#.to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );

        // --stdin-json + positional '-' -> conflict.
        assert!(
            resolve_exec_input(&ExecArgs {
                stdin_json: true,
                input: Some("-".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );

        // Positional '-' + named flag -> conflict.
        assert!(
            resolve_exec_input(&ExecArgs {
                input: Some("-".to_string()),
                shell: Some("bash".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );

        // Named flag without --command -> error.
        let missing_cmd = resolve_exec_input(&ExecArgs {
            shell: Some("bash".to_string()),
            ..ExecArgs::default()
        })
        .unwrap_err();
        assert!(missing_cmd.contains("--command"));

        // Invalid shell / encoding / tail-bytes -> error with accurate flag name.
        assert!(
            resolve_exec_input(&ExecArgs {
                command: Some("echo hi".to_string()),
                shell: Some("cmd".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );
        let bad_out_enc = resolve_exec_input(&ExecArgs {
            command: Some("echo hi".to_string()),
            encoding: Some("latin1".to_string()),
            ..ExecArgs::default()
        })
        .unwrap_err();
        assert!(bad_out_enc.contains("--encoding"), "{bad_out_enc}");

        let bad_tail = resolve_exec_input(&ExecArgs {
            command: Some("echo hi".to_string()),
            tail_bytes: Some(0),
            ..ExecArgs::default()
        })
        .unwrap_err();
        assert!(bad_tail.contains("--tail-bytes"), "{bad_tail}");

        assert!(
            resolve_exec_input(&ExecArgs {
                stdin_json: true,
                encoding: Some("utf-16le".to_string()),
                ..ExecArgs::default()
            })
            .is_err()
        );
        match resolve_exec_input(&ExecArgs {
            command: Some("echo hi".to_string()),
            encoding: Some("utf-16le".to_string()),
            tail_bytes: Some(512),
            ..ExecArgs::default()
        })
        .unwrap()
        {
            ResolvedExecInput::Ready(req) => {
                assert_eq!(req.options.encoding, Some(StreamEncoding::Utf16Le));
                assert_eq!(req.options.tail_bytes, Some(512));
            }
            ResolvedExecInput::StdinJson => panic!("expected Ready"),
        }

        // Positional '-' alone resolves to StdinJson.
        assert!(matches!(
            resolve_exec_input(&ExecArgs {
                input: Some("-".to_string()),
                ..ExecArgs::default()
            })
            .unwrap(),
            ResolvedExecInput::StdinJson
        ));

        // Positional JSON with BOM succeeds; unknown field & >16 MiB fail.
        let mut with_bom = String::from('\u{feff}');
        with_bom.push_str(r#"{"command":"echo bom"}"#);
        assert!(matches!(
            resolve_exec_input(&ExecArgs {
                input: Some(with_bom),
                ..ExecArgs::default()
            })
            .unwrap(),
            ResolvedExecInput::Ready(_)
        ));
        assert!(
            resolve_exec_input(&ExecArgs {
                input: Some(r#"{"command":"echo ok","bogus":1}"#.to_string()),
                ..ExecArgs::default()
            })
            .unwrap_err()
            .contains("bogus")
        );
        let huge = format!("{{\"command\":\"{}\"}}", "a".repeat(MAX_CLI_REQUEST_BYTES));
        assert!(
            resolve_exec_input(&ExecArgs {
                input: Some(huge),
                ..ExecArgs::default()
            })
            .unwrap_err()
            .contains("16 MiB")
        );
    }

    #[test]
    fn verify_compact_auto_is_opt_in_for_one_shot_exec() {
        let mut args = ExecArgs {
            command: Some("cargo test".into()),
            ..ExecArgs::default()
        };
        assert_eq!(
            build_named_request(&args).unwrap().options.verify_compact,
            None
        );
        args.verify_compact_auto = true;
        let named = build_named_request(&args).unwrap();
        let json = parse_request_bytes(
            br#"{"command":"cargo test","options":{"verify_compact":"auto"}}"#,
            JsonOrigin::Stdin,
        )
        .unwrap();
        assert_eq!(named.options, json.options);
        assert_eq!(
            serde_json::to_value(&json.options).unwrap()["verify_compact"],
            "auto"
        );
    }

    #[test]
    fn verify_compact_flag_sets_option_and_rejects_conflicting_filters() {
        let only_flag = ExecArgs {
            verify_compact: true,
            ..ExecArgs::default()
        };
        assert!(only_flag.has_named_exec_args());
        assert!(
            resolve_exec_input(&only_flag)
                .unwrap_err()
                .contains("--command")
        );
        assert!(
            resolve_exec_input(&ExecArgs {
                stdin_json: true,
                verify_compact: true,
                ..ExecArgs::default()
            })
            .is_err()
        );

        let named_args = ExecArgs {
            command: Some("cargo test".to_string()),
            verify_compact: true,
            ..ExecArgs::default()
        };
        let ResolvedExecInput::Ready(named_req) = resolve_exec_input(&named_args).unwrap() else {
            panic!("expected Ready request");
        };
        assert_eq!(
            named_req.options.verify_compact,
            Some(crate::exec::VerifyCompact::Always)
        );

        let pos_args = ExecArgs {
            input: Some(
                json!({
                    "command": "cargo test",
                    "options": { "verify_compact": true }
                })
                .to_string(),
            ),
            ..ExecArgs::default()
        };
        let ResolvedExecInput::Ready(pos_req) = resolve_exec_input(&pos_args).unwrap() else {
            panic!("expected Ready request");
        };
        assert_eq!(
            serde_json::to_value(&named_req).unwrap(),
            serde_json::to_value(&pos_req).unwrap()
        );

        for conflicting in [
            ExecArgs {
                command: Some("cargo test".to_string()),
                verify_compact: true,
                tail_lines: Some(20),
                ..ExecArgs::default()
            },
            ExecArgs {
                command: Some("cargo test".to_string()),
                verify_compact: true,
                tail_bytes: Some(512),
                ..ExecArgs::default()
            },
            ExecArgs {
                command: Some("cargo test".to_string()),
                verify_compact: true,
                filter_regex: Some("error".to_string()),
                ..ExecArgs::default()
            },
        ] {
            let err = resolve_exec_input(&conflicting).unwrap_err();
            assert!(
                err.contains("verify_compact"),
                "expected verify_compact conflict error, got: {err}"
            );
        }

        let digest_req = match resolve_exec_input(&ExecArgs {
            command: Some("echo {}".to_string()),
            digest: true,
            ..ExecArgs::default()
        })
        .unwrap()
        {
            ResolvedExecInput::Ready(req) => req,
            ResolvedExecInput::StdinJson => panic!("expected Ready"),
        };
        assert_eq!(digest_req.options.digest, Some(true));
        assert!(
            resolve_exec_input(&ExecArgs {
                command: Some("echo {}".to_string()),
                digest: true,
                tail_lines: Some(5),
                ..ExecArgs::default()
            })
            .unwrap_err()
            .contains("digest")
        );
    }
}
