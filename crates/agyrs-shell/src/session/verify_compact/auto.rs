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
    Npm,
    Yarn,
    Make,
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
            || opts.selects_partial_output()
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
            "npm" | "pnpm" if matches!(first, Some("test" | "run")) => Self::Npm,
            "yarn" if matches!(first, Some("test" | "run")) => Self::Yarn,
            "bun" if matches!(first, Some("test" | "run")) => Self::Script,
            "npx" | "pnpx"
                if matches!(first, Some("vitest" | "jest"))
                    || (first == Some("tsx") && second.is_some_and(is_script_path)) =>
            {
                Self::Script
            }
            "make" => Self::Make,
            "vitest" | "jest" | "just" => Self::Script,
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

    fn is_script(self) -> bool {
        matches!(self, Self::Script | Self::Npm | Self::Yarn | Self::Make)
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
        let flag = if self.is_script() {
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
        let script = self.is_script();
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
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if line.starts_with("diff --git ")
                    || super::is_structured_record(line)
                    || ((self == Self::Go || script) && is_go_data(line))
                    || (script
                        && (line.starts_with("+++ ")
                            || (line.starts_with('<') && line.contains('>'))))
                {
                    return false;
                }
                // A single TAP comment (e.g. "# fail 0") can be ordinary script output.
                if script
                    && let Some((key, count)) = line
                        .strip_prefix("# ")
                        .or_else(|| line.strip_prefix("ℹ "))
                        .and_then(|s| s.split_once(' '))
                    && count.parse::<u64>().is_ok()
                {
                    node_total |= key == "tests";
                    evidence |= node_total && matches!(key, "pass" | "fail");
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
            // Build chatter on stderr cannot authorize replacing an unrelated stdout,
            // unless stdout consists solely of recognized script-wrapper banners.
            if index == 0 && !evidence {
                let stdout = text.trim();
                if !stdout.is_empty() && !self.is_wrapper_output(stdout) {
                    return false;
                }
            }
        }
        evidence
    }

    // Match the complete banner from the invoked tool. A script can print arbitrary
    // rows beginning with the same prompt, even after a real package header.
    fn is_wrapper_output(self, stdout: &str) -> bool {
        static NPM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^> (?:test|\S+@\d+\.\d+\.\d+(?:[-+]\S+)? [\w.:-]+",
                r"(?: (?:[A-Za-z]:[\\/]|/)[^\r\n]*)?)\r?\n> \S[^\r\n]*$"
            ))
            .expect("valid npm/pnpm script banner")
        });
        static YARN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^yarn (?:run|test) v\d+\.\d+\.\d+\r?\n\$ \S[^\r\n]*",
                r"(?:\r?\n(?:Done in \d+(?:\.\d+)?s\.|info Visit https://yarnpkg\.com/[^\r\n]*))?$"
            ))
            .expect("valid Yarn script banner")
        });
        static MAKE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^make\[\d+\]: (?:Entering|Leaving) directory '.+'$")
                .expect("valid make directory banner")
        });
        match self {
            Self::Npm => NPM.is_match(stdout),
            Self::Yarn => YARN.is_match(stdout),
            Self::Make => stdout.lines().all(|line| MAKE.is_match(line.trim())),
            _ => false,
        }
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
            Self::Script | Self::Npm | Self::Yarn | Self::Make => {
                SCRIPT_TEST.is_match(line.trim_matches('=').trim())
                    || (line.starts_with("Summary [") && line.contains(" run:"))
                    || line.starts_with("error: could not compile ")
                    || Self::Go.is_marker(line)
            }
        }
    }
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
