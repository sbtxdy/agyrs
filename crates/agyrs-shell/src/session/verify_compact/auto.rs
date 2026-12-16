//! Conservative foreground build detection. Keep structured data, shell expressions
//! and explicit stream selections on the ordinary raw-preview path.

use super::CompletedResultContext;
use crate::exec::{ExitSnapshot, ProcessHandle, VerifyCompact, parse_simple_command};
use crate::output::{has_ansi_introducer, strip_ansi};
use crate::session::validate::ExecuteRequest;
use regex::Regex;
use std::sync::LazyLock;

const MIN_LOG_BYTES: u64 = 2 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Runner {
    Cargo,
    Pytest,
    Go,
}

impl Runner {
    pub(super) fn for_preview(
        ctx: &CompletedResultContext<'_>,
        handle: &ProcessHandle,
        snapshot: &ExitSnapshot,
    ) -> Option<Self> {
        let opts = &ctx.req.options;
        if (ctx.fg_opts.one_shot && opts.verify_compact != Some(VerifyCompact::Auto))
            || (!ctx.fg_opts.one_shot && !ctx.fg_opts.reachable_exits.log_read)
            || ctx.shutdown_cancelled
            || snapshot.timed_out
            || snapshot.killed_by.is_some()
            || snapshot.kill_failed
            || opts.filter_regex.is_some()
            || opts.tail_bytes.is_some()
            || opts.tail_lines.is_some()
            || opts.digest == Some(true)
            || !opts.effective_strip_ansi()
            || handle
                .stdout()
                .total_bytes()
                .saturating_add(handle.stderr().total_bytes())
                < MIN_LOG_BYTES
        {
            return None;
        }
        for stream in [handle.stdout(), handle.stderr()] {
            if stream.total_bytes() > 0
                && (!stream.reached_eof()
                    || stream.log_truncated()
                    || stream.spill_error().is_some())
            {
                return None;
            }
        }
        Self::for_command(ctx.req)
    }

    fn for_command(req: &ExecuteRequest) -> Option<Self> {
        if let Some(args) = &req.native_args {
            return Self::for_argv(&req.command, args);
        }
        let (program, args, _) = parse_simple_command(&req.command, req.shell)?;
        Self::for_argv(&program, &args)
    }

    fn for_argv(program: &str, args: &[String]) -> Option<Self> {
        let name = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        let first = args.first().map(String::as_str);
        let second = args.get(1).map(String::as_str);
        let runner = match name {
            "cargo" => {
                let skip = usize::from(first.is_some_and(|s| s.starts_with('+')));
                match args.get(skip)?.as_str() {
                    "check" | "build" | "test" | "clippy" => Self::Cargo,
                    "nextest" if args.get(skip + 1)?.as_str() == "run" => Self::Cargo,
                    _ => return None,
                }
            }
            "go" if first == Some("test") => Self::Go,
            "pytest" | "py.test" => Self::Pytest,
            "python" | "python3" | "py" if first == Some("-m") && second == Some("pytest") => {
                Self::Pytest
            }
            _ => return None,
        };
        // Leave requested formats and explicit test output untouched even when
        // the other stream contains ordinary build diagnostics.
        (!args.iter().any(|arg| runner.wants_raw_output(arg))).then_some(runner)
    }

    fn wants_raw_output(self, arg: &str) -> bool {
        let flag = arg.split('=').next().unwrap_or_default();
        if !flag.starts_with('-') {
            return false;
        }
        if self == Self::Go {
            // Preserve lists, benchmark/coverage measurements, custom test-binary
            // arguments and unfamiliar flags, including both -flag and --flag.
            return !matches!(
                flag.trim_start_matches('-'),
                "v" | "run"
                    | "skip"
                    | "count"
                    | "timeout"
                    | "race"
                    | "short"
                    | "failfast"
                    | "parallel"
                    | "cpu"
                    | "shuffle"
                    | "p"
                    | "tags"
                    | "mod"
                    | "modfile"
                    | "trimpath"
                    | "vet"
                    | "buildvcs"
            );
        }
        ["format", "json", "xml", "csv", "report", "capture"]
            .iter()
            .any(|s| flag.contains(s))
            || matches!(
                flag,
                "--show-output"
                    | "--list"
                    | "--collect-only"
                    | "--no-run"
                    | "--bench"
                    | "--benches"
                    | "--help"
                    | "-h"
            )
            || (self == Self::Pytest
                && (flag == "--co" || (!flag.starts_with("--") && flag.contains('s'))))
    }

    pub(super) fn matches(self, stdout: &str, stderr: &str) -> bool {
        let mut evidence = false;
        for (index, stream) in [stdout, stderr].into_iter().enumerate() {
            let stripped;
            let text = if has_ansi_introducer(stream) {
                stripped = strip_ansi(stream);
                stripped.as_str()
            } else {
                stream
            };
            // Machine output can follow a runner banner or progress line.
            let mut separator = None;
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if line.starts_with("diff --git ")
                    || super::is_structured_record(line)
                    || (self == Self::Go && is_go_data(line))
                {
                    return false;
                }
                if self.is_marker(line) {
                    evidence = true;
                    separator = None;
                } else {
                    if separator.is_some_and(|sep: char| line.contains(sep)) {
                        return false;
                    }
                    separator = super::table_separator(line);
                }
            }
            // Build chatter on stderr cannot authorize replacing an unrelated stdout.
            if index == 0 && !evidence && !text.trim().is_empty() {
                return false;
            }
        }
        evidence
    }

    pub(super) fn is_marker(self, line: &str) -> bool {
        static GO: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:ok *\t\S+\t(?:\d+(?:\.\d+)?s|\(cached\))(?:[ \t].*)?",
                r"|\? *\t\S+\t\[no test files\]",
                r"|FAIL *\t\S+\t(?:\d+(?:\.\d+)?s|\[(?:build|setup) failed\]))$"
            ))
            .expect("valid Go package result pattern")
        });
        static PYTEST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:no tests ran|\d+ (?:passed|failed|skipped|deselected|xfailed|xpassed|errors?)\b.*) in \d").expect("valid pytest result pattern")
        });
        match self {
            Self::Cargo => {
                line.starts_with("test result: ok.")
                    || line.starts_with("test result: FAILED.")
                    || (line.starts_with("Summary [") && line.contains(" run:"))
                    || (line.starts_with("Finished ") && line.contains(" in "))
                    || line.starts_with("error[E")
                    || line.starts_with("error: could not compile ")
            }
            Self::Pytest => PYTEST.is_match(line.trim_matches('=').trim()),
            Self::Go => line.starts_with("--- FAIL: ") || GO.is_match(line),
        }
    }
}

// GOFLAGS can request a list, measurements or coverage outside the supplied argv.
fn is_go_data(line: &str) -> bool {
    line.starts_with("Benchmark")
        || line.contains("coverage:")
        || (["Test", "Example", "Fuzz"]
            .iter()
            .any(|s| line.starts_with(s))
            && !line.contains(char::is_whitespace))
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
