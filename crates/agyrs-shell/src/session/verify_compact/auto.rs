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
    Script,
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
            // An inherited pipe can be interrupted before the first byte arrives.
            if !stream.reached_eof() || stream.log_truncated() || stream.spill_error().is_some() {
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
            "npm" | "pnpm" | "yarn" | "bun" if matches!(first, Some("test" | "run")) => {
                Self::Script
            }
            "npx" | "pnpx"
                if matches!(first, Some("vitest" | "jest"))
                    || (first == Some("tsx") && second.is_some_and(is_script_path)) =>
            {
                Self::Script
            }
            "vitest" | "jest" | "just" | "make" => Self::Script,
            "cargo-nextest"
                if first == Some("run") || (first == Some("nextest") && second == Some("run")) =>
            {
                Self::Script
            }
            "node" if first == Some("--test") || first.is_some_and(is_script_path) => Self::Script,
            "deno" if matches!(first, Some("test" | "run")) => Self::Script,
            "pwsh" | "powershell" if is_pwsh_script(args) => Self::Script,
            "bash" | "sh" if first.is_some_and(is_script_path) => Self::Script,
            "python" | "python3" | "py" if first.is_some_and(is_script_path) => Self::Script,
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
        // Script wrappers may accept mixed-case options, particularly PowerShell.
        let normalized;
        let flag = if self == Self::Script {
            normalized = flag.to_ascii_lowercase();
            if matches!(
                normalized.as_str(),
                "--listtests" | "--list-tests" | "--coverage" | "--showconfig"
            ) {
                return true;
            }
            normalized.as_str()
        } else {
            flag
        };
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
            let mut node_total = false;
            let mut saw_non_empty = false;
            let mut all_preamble = self == Self::Script;
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                saw_non_empty = true;
                if line.starts_with("diff --git ")
                    || super::is_structured_record(line)
                    || (matches!(self, Self::Go | Self::Script) && is_go_data(line))
                    || (self == Self::Script
                        && (line.starts_with("+++ ")
                            || (line.starts_with('<') && line.contains('>'))))
                {
                    return false;
                }
                let preamble = self == Self::Script && is_script_preamble(line);
                all_preamble &= preamble;
                // A single TAP comment (e.g. "# fail 0") can be ordinary script output.
                if self == Self::Script
                    && let Some((key, count)) = line
                        .strip_prefix("# ")
                        .or_else(|| line.strip_prefix("ℹ "))
                        .and_then(|s| s.split_once(' '))
                    && count.parse::<u64>().is_ok()
                {
                    node_total |= key == "tests";
                    evidence |= node_total && matches!(key, "pass" | "fail");
                }
                if self.is_marker(line) || preamble {
                    if self.is_marker(line) {
                        evidence = true;
                    }
                    separator = None;
                } else {
                    if separator.is_some_and(|sep: char| line.contains(sep)) {
                        return false;
                    }
                    separator = super::table_separator(line);
                }
            }
            // Build chatter on stderr cannot authorize replacing an unrelated stdout,
            // unless stdout consists solely of recognized script-wrapper banners.
            if index == 0 && !evidence && saw_non_empty && !all_preamble {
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
        static SCRIPT_TEST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:(?:Test Files|Test Suites:|Tests:?)\s+",
                r"(?:\d+\s+(?:failed|passed|skipped|todo|pending)(?:\s*[,|]\s*|\s+))+",
                r"(?:\(\d+\)|\d+ total)$",
                r"|(?:no tests ran|\d+ (?:passed|failed|skipped|deselected|xfailed|xpassed|errors?)",
                r"(?:,\s*\d+ \w+)*) in \d+(?:\.\d+)?s\b",
                r"|test result: (?:ok|FAILED)\. \d+ passed\b",
                r"|error\[E\d{4}\]:)"
            ))
            .expect("valid script test summary pattern")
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
            Self::Script => {
                SCRIPT_TEST.is_match(line.trim_matches('=').trim())
                    || (line.starts_with("Summary [") && line.contains(" run:"))
                    || line.starts_with("error: could not compile ")
                    || Self::Go.is_marker(line)
            }
        }
    }
}

// Unambiguous wrapper headers/footers that carry no user payload when the
// underlying test runner (e.g. Jest, cargo-nextest, rustc) writes to stderr.
fn is_script_preamble(line: &str) -> bool {
    line.starts_with("> ")
        || line.starts_with("$ ")
        || line.starts_with("==> ")
        || line.starts_with("yarn run v")
        || (line.starts_with("Done in ") && line.ends_with("s."))
        || line.starts_with("info Visit https://yarnpkg.com/")
        || (line.starts_with("make[")
            && (line.contains("]: Entering directory ") || line.contains("]: Leaving directory ")))
}

// Only admit an unambiguous script position. Avoid reinterpreting shell flags,
// inline code, stdin, or an option value as a script path.
fn is_script_path(arg: &str) -> bool {
    !arg.is_empty() && !arg.starts_with('-')
}

fn is_pwsh_script(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.to_ascii_lowercase().as_str() {
            "-noprofile" | "-noninteractive" | "-nologo" => {}
            "-executionpolicy" | "-ep" => {
                args.next();
            }
            "-file" | "-f" => return args.next().is_some_and(|s| is_script_path(s)),
            _ => return false,
        }
    }
    false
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
