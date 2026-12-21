//! Shell command execution, watch-mode hint detection, status badges, and standalone `verify`.

use crate::compactor::{
    PreparedCommandOutput, format_exit_failure_label, prepare_compact_command_output,
    render_prepared_to_bytes,
};
use agyrs_core::ToolOutput;
use agyrs_core::budget::{clamp_output_to_bytes, slice_safe_chars, slice_utf8_bytes};
use agyrs_core::limits::MIN_VERIFY_MAX_CHARS;
use agyrs_core::process::{
    ExecOutput, exec_binary_async, find_windows_git_bash, windows_git_bash_path_env,
    windows_refreshed_path_env,
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Capture up to 8 MiB per stream so 2+ MB noisy build/test logs are preserved in full
/// before smart failure-line extraction compacts them into the caller's char/byte budget.
pub const VERIFY_MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

fn cap_verify_command_display(cmd: &str, max_chars: usize, max_bytes: usize) -> String {
    if cmd.chars().count() <= max_chars && cmd.len() <= max_bytes {
        return cmd.to_string();
    }
    let char_cap = max_chars.saturating_sub(3).max(8);
    let byte_cap = max_bytes.saturating_sub(3).max(8);
    let clipped = slice_utf8_bytes(slice_safe_chars(cmd, char_cap), byte_cap);
    format!("{clipped}...")
}

fn format_status_badge(res: &ExecOutput) -> String {
    if res.error.is_some() {
        "ERROR".to_string()
    } else if res.timed_out {
        "TIMEOUT".to_string()
    } else if res.exit_code == Some(0) {
        "PASS".to_string()
    } else {
        format!("FAIL ({})", format_exit_failure_label(res.exit_code))
    }
}

fn detect_watch_mode_hint(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    if tokens.contains(&"--watch") || tokens.contains(&"--watchall") {
        return Some(
            "Hint: command uses watch flag; disable watch mode for one-shot verification.",
        );
    }
    if tokens.windows(2).any(|w| w == ["cargo", "watch"]) {
        return Some(
            "Hint: `cargo watch` runs in continuous watch mode; run `cargo test` or `cargo check` directly instead.",
        );
    }
    if tokens.contains(&"vitest")
        && !tokens
            .iter()
            .any(|&t| matches!(t, "run" | "--run" | "--no-watch" | "--watch=false"))
    {
        return Some(
            "Hint: `vitest` defaults to watch mode; use `vitest run` or pass `--run` for one-shot verification.",
        );
    }
    tokens
        .contains(&"nodemon")
        .then_some("Hint: `nodemon` runs in continuous watch mode; use a one-shot command instead.")
}

fn build_verify_shell_invocation(
    command: &str,
    has_env: impl Fn(&str) -> bool,
    windows_bash: Option<&Path>,
    path_env: impl FnOnce(Option<&Path>) -> Option<String>,
) -> (String, Vec<String>, Vec<(&'static str, String)>) {
    let mut env_pairs: Vec<(&'static str, String)> = [("CI", "1"), ("NO_COLOR", "1")]
        .into_iter()
        .filter(|(k, _)| !has_env(k))
        .map(|(k, v)| (k, v.to_string()))
        .collect();
    if !has_env("PYTHONUTF8") {
        env_pairs.push(("PYTHONUTF8", "1".to_string()));
    }
    let (program, args) = if let Some(bash_path) = windows_bash {
        env_pairs.push(("MSYS_NO_PATHCONV", "1".to_string()));
        (
            bash_path.to_string_lossy().into_owned(),
            Vec::from(["-c", "--", command].map(str::to_owned)),
        )
    } else {
        (
            "cmd.exe".to_string(),
            Vec::from(["/d", "/s", "/c", command].map(str::to_owned)),
        )
    };
    if let Some(path_val) = path_env(windows_bash) {
        env_pairs.push(("PATH", path_val));
    }
    (program, args, env_pairs)
}

fn cached_windows_git_bash() -> Option<&'static Path> {
    static WINDOWS_GIT_BASH: OnceLock<Option<PathBuf>> = OnceLock::new();
    WINDOWS_GIT_BASH
        .get_or_init(find_windows_git_bash)
        .as_deref()
}

async fn execute_verify_shell(command: &str, cwd: &Path, timeout_ms: u64) -> (ExecOutput, u128) {
    let started = Instant::now();
    let windows_bash = cached_windows_git_bash();
    let (program, args, owned_env) = build_verify_shell_invocation(
        command,
        |key| std::env::var_os(key).is_some(),
        windows_bash,
        |bash| bash.map_or_else(windows_refreshed_path_env, windows_git_bash_path_env),
    );
    let env_pairs: Vec<(&str, &str)> = owned_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let res = exec_binary_async(
        &program,
        &args,
        cwd,
        timeout_ms,
        VERIFY_MAX_CAPTURE_BYTES,
        &env_pairs,
    )
    .await;
    (res, started.elapsed().as_millis())
}

/// Combined result of running a verify command and preparing compacted output + watch hints.
pub struct ExecutedVerify {
    pub output: ExecOutput,
    pub duration_ms: u128,
    pub status: String,
    pub passed: bool,
    pub capture_truncated: bool,
    pub display_cmd: String,
    pub prepared: PreparedCommandOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyStatus {
    NotRun,
    Skipped,
    Running,
    Passed,
    Failed,
    TimedOut,
}

impl VerifyStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Skipped => "skipped",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn with_receipt(self, mut output: ToolOutput, write: &str) -> ToolOutput {
        let data = output.structured_content.get_or_insert_default();
        data["write"] = write.into();
        data["syntax"] = "not_run".into();
        data["verify"] = self.as_str().into();
        data["rollback"] = "not_run".into();
        data["tests"] = match self {
            Self::NotRun | Self::Skipped => "not_run",
            _ => "unknown",
        }
        .into();
        output
    }
}

/// A Go list with no matches can consist of nothing but a successful package
/// row. Preserve just the listing flag for pending execs, never their raw argv.
pub fn go_test_listing(command: &str, args: Option<&[String]>) -> bool {
    fn strip_go_flag(key: &str) -> Option<&str> {
        let rest = key.strip_prefix("--").or_else(|| key.strip_prefix('-'))?;
        Some(rest.strip_prefix("test.").unwrap_or(rest))
    }

    fn takes_value(key: &str) -> bool {
        matches!(
            strip_go_flag(key),
            Some(
                "run"
                    | "skip"
                    | "bench"
                    | "fuzz"
                    | "fuzztime"
                    | "fuzzminimizetime"
                    | "count"
                    | "cpu"
                    | "parallel"
                    | "timeout"
                    | "shuffle"
                    | "tags"
                    | "ldflags"
                    | "gcflags"
                    | "asmflags"
                    | "gccgoflags"
                    | "mod"
                    | "modfile"
                    | "overlay"
                    | "pkgdir"
                    | "toolexec"
                    | "exec"
                    | "o"
                    | "covermode"
                    | "coverpkg"
                    | "coverprofile"
                    | "cpuprofile"
                    | "memprofile"
                    | "blockprofile"
                    | "mutexprofile"
                    | "trace"
                    | "outputdir"
                    | "vet"
                    | "p"
                    | "C"
                    | "benchtime"
                    | "blockprofilerate"
                    | "memprofilerate"
                    | "mutexprofilefraction"
                    | "buildmode"
                    | "compiler"
                    | "installsuffix"
                    | "pgo"
            )
        )
    }

    fn matches<'a>(program: &str, mut args: impl Iterator<Item = &'a str>) -> bool {
        let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
        if !(name.eq_ignore_ascii_case("go") || name.eq_ignore_ascii_case("go.exe")) {
            return false;
        }
        let Some(first) = args.next() else {
            return false;
        };
        let subcommand = if matches!(first, "-C" | "--C") {
            if args.next().is_none() {
                return false;
            }
            args.next()
        } else if first
            .strip_prefix("-C=")
            .or_else(|| first.strip_prefix("--C="))
            .is_some_and(|v| !v.is_empty())
        {
            args.next()
        } else {
            Some(first)
        };
        if subcommand != Some("test") {
            return false;
        }
        while let Some(arg) = args.next() {
            if matches!(arg, "-args" | "--args" | "--") {
                return false;
            }
            let (key, value) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            if matches!(key, "-list" | "--list" | "-test.list" | "--test.list") {
                return value.or_else(|| args.next()).is_some_and(|v| !v.is_empty());
            }
            if value.is_none() && takes_value(key) {
                let _ = args.next();
            }
        }
        false
    }
    if let Some(args) = args {
        return matches(command, args.iter().map(String::as_str));
    }
    // A quoted test regexp may contain '|'. Reject unquoted control
    // operators before reusing the core literal argument tokenizer.
    static SIMPLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^(?:[^'";&|\r\n$`]|'[^']+'|"[^"$`]+")*$"#).expect("simple listing")
    });
    if !command.contains("list") || !SIMPLE.is_match(command) {
        return false;
    }
    agyrs_core::git::tokenize_args(command).is_ok_and(|words| {
        words
            .split_first()
            .is_some_and(|(program, args)| matches(program, args.iter().map(String::as_str)))
    })
}

impl ExecutedVerify {
    pub fn mark_test_listing(&mut self) {
        if self.passed {
            self.prepared.tests.ran = Some(false);
            self.prepared.tests.count = Some(0);
        }
    }

    pub fn verify_status(&self) -> VerifyStatus {
        if self.output.timed_out {
            VerifyStatus::TimedOut
        } else if self.passed {
            VerifyStatus::Passed
        } else {
            VerifyStatus::Failed
        }
    }

    pub fn tests_status(&self, capture_truncated: bool) -> &'static str {
        match self.prepared.tests.ran {
            Some(true) => "ran",
            Some(false) if !capture_truncated => "zero",
            _ => "unknown",
        }
    }
}

/// Runs a shell verify command, formats its status badge and display command, compacts raw
/// stdout/stderr into a `PreparedCommandOutput`, and appends watch-mode hints on timeout.
pub async fn execute_and_prepare_verify(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
    max_bytes: usize,
) -> ExecutedVerify {
    let (output, duration_ms) = execute_verify_shell(command, cwd, timeout_ms).await;
    prepare_executed_verify_in_dir(command, Some(cwd), output, duration_ms, max_bytes)
}

/// Prepare a capture supplied by a caller's executor using the same status and log rules as
/// the standalone verification command.
pub fn prepare_executed_verify(
    command: &str,
    output: ExecOutput,
    duration_ms: u128,
    max_bytes: usize,
) -> ExecutedVerify {
    prepare_executed_verify_in_dir(command, None, output, duration_ms, max_bytes)
}

/// Prepare a capture supplied by a caller's executor and optionally attach workspace-bounded
/// diagnostic source contexts when `cwd` is provided.
pub fn prepare_executed_verify_in_dir(
    command: &str,
    cwd: Option<&Path>,
    output: ExecOutput,
    duration_ms: u128,
    max_bytes: usize,
) -> ExecutedVerify {
    let status = format_status_badge(&output);
    let passed = output.error.is_none() && !output.timed_out && output.exit_code == Some(0);

    let max_cmd_bytes = ((max_bytes * 2) / 10).clamp(48, 240);
    let display_cmd = cap_verify_command_display(command, 200, max_cmd_bytes);

    let mut prepared = prepare_compact_command_output(
        &output.stdout,
        &output.stderr,
        output.exit_code,
        output.timed_out,
        output.error.as_deref(),
    );
    if let Some(dir) = cwd {
        prepared.attach_source_context_with_budget(dir, max_bytes);
    }
    if output.timed_out
        && let Some(hint) = detect_watch_mode_hint(command)
    {
        prepared.body_text.push('\n');
        prepared.body_text.push_str(hint);
    }

    let mut execution = ExecutedVerify {
        output,
        duration_ms,
        status,
        passed,
        capture_truncated: false,
        display_cmd,
        prepared,
    };
    if go_test_listing(command, None) {
        execution.mark_test_listing();
    }
    execution
}

/// Configuration for standalone command verification (`agyrs verify`).
#[derive(Debug, Clone, Copy)]
pub struct StandaloneVerifyConfig {
    pub timeout_sec: u64,
    pub max_chars: usize,
    pub max_bytes: usize,
}

impl Default for StandaloneVerifyConfig {
    fn default() -> Self {
        Self {
            timeout_sec: agyrs_core::limits::DEFAULT_VERIFY_TIMEOUT_SEC,
            max_chars: agyrs_core::limits::DEFAULT_VERIFY_MAX_CHARS,
            max_bytes: agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES,
        }
    }
}

/// Executes a standalone shell command and compacts noisy build/test logs into a bounded summary.
/// Returns `is_error = false` only on `PASS` (exit code 0 without timeout/spawn error).
pub async fn run_standalone_verify(
    command: &str,
    cwd: &Path,
    config: StandaloneVerifyConfig,
) -> ToolOutput {
    run_standalone_verify_with(command, cwd, config, execute_and_prepare_verify).await
}

/// Validate and render a standalone check using the platform's selected executor.
pub async fn run_standalone_verify_with(
    command: &str,
    cwd: &Path,
    config: StandaloneVerifyConfig,
    execute: impl AsyncFnOnce(&str, &Path, u64, usize) -> ExecutedVerify,
) -> ToolOutput {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return VerifyStatus::Skipped.with_receipt(
            ToolOutput::err("Error: verify command must be a non-empty string."),
            "none",
        );
    }

    let validated_cwd = match agyrs_core::paths::validate_existing_dir(cwd, "cwd") {
        Ok(dir) => dir,
        Err(err) => return VerifyStatus::Skipped.with_receipt(ToolOutput::err(err), "none"),
    };

    let max_bytes = config.max_bytes.max(256);
    let min_chars = MIN_VERIFY_MAX_CHARS.min(max_bytes);
    let max_chars = config.max_chars.clamp(min_chars, max_bytes);
    let timeout_ms = config.timeout_sec.clamp(1, 3_600).saturating_mul(1_000);

    let executed = execute(trimmed, &validated_cwd, timeout_ms, max_bytes).await;
    let verify = executed.verify_status();
    let tests = executed.tests_status(executed.capture_truncated);
    let header = format!(
        "Verify [{} in {}ms] `{}` [write:none syntax:not_run verify:{} rollback:not_run tests:{tests}]:\n",
        executed.status,
        executed.duration_ms,
        executed.display_cmd,
        verify.as_str()
    );

    let avail_body_bytes = max_bytes.saturating_sub(header.len()).max(128);
    let formatted = render_prepared_to_bytes(&executed.prepared, max_chars, avail_body_bytes);
    let combined = format!("{header}{formatted}");
    let out = if executed.passed {
        ToolOutput::ok(combined)
    } else {
        ToolOutput::err(combined)
    };
    let mut out = verify.with_receipt(out, "none");
    out.structured_content.get_or_insert_default()["tests"] = tests.into();
    clamp_output_to_bytes(out, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_hints_and_compactor_preserve_root_cause_in_noisy_log() {
        assert!(detect_watch_mode_hint("vitest").is_some());
        assert!(detect_watch_mode_hint("vitest run").is_none());
        assert!(detect_watch_mode_hint("cargo watch -x test").is_some());

        let mut noisy = String::new();
        for i in 0..400 {
            noisy.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
        }
        noisy.push_str("error[E0425]: cannot find value `missing_sym` in this scope\n");
        noisy.push_str(" --> src/main.rs:12:5\n");
        for i in 0..40 {
            noisy.push_str(&format!("   Compiling tail-crate-{i} v0.1.0\n"));
        }
        let prepared = prepare_compact_command_output(&noisy, "", Some(1), false, None);
        let compact = render_prepared_to_bytes(&prepared, 800, 800);
        assert!(compact.len() <= 800);
        assert!(compact.contains("missing_sym"), "{compact}");
    }

    #[tokio::test]
    async fn standalone_verify_reports_pass_fail_and_validation_errors() {
        let cwd = std::env::temp_dir();

        let empty = run_standalone_verify("   ", &cwd, StandaloneVerifyConfig::default()).await;
        assert!(empty.is_error);

        let missing_dir = cwd.join("agyrs-nonexistent-verify-dir-99999");
        let bad_cwd =
            run_standalone_verify("echo ok", &missing_dir, StandaloneVerifyConfig::default()).await;
        assert!(bad_cwd.is_error);

        let pass = run_standalone_verify(
            "echo standalone-ok",
            &cwd,
            StandaloneVerifyConfig::default(),
        )
        .await;
        assert!(!pass.is_error, "expected pass: {}", pass.text);
        assert!(pass.text.contains("Verify [PASS in "), "{}", pass.text);
        let receipt = pass.structured_content.expect("receipt");
        assert_eq!(receipt["verify"], "passed");
        assert_eq!(receipt["tests"], "unknown");

        let fail = run_standalone_verify(
            "echo standalone-boom >&2; exit 1",
            &cwd,
            StandaloneVerifyConfig::default(),
        )
        .await;
        assert!(fail.is_error, "expected fail: {}", fail.text);
        assert!(fail.text.contains("Verify [FAIL"), "{}", fail.text);
        assert!(fail.text.contains("standalone-boom"), "{}", fail.text);
        assert_eq!(
            fail.structured_content.expect("receipt")["verify"],
            "failed"
        );
    }

    #[test]
    fn node_only_skipped_cases_do_not_clear_recorded_failures() {
        for (marker, items, suites) in [
            ("#", "# Subtest: broken\nok 1 - broken # SKIP", "suites 0"),
            ("ℹ", "﹣ broken (0.2ms) # SKIP", "suites 0"),
            ("#", "ok 1 - broken # SKIP\n1..1\nok 1 - suite", "suites 1"),
            ("ℹ", "﹣ broken (0.2ms) # SKIP\n✔ suite (1ms)", "suites 1"),
        ] {
            let mut stdout = format!("{items}\n");
            for line in [
                "tests 1",
                suites,
                "pass 0",
                "fail 0",
                "cancelled 0",
                "skipped 1",
                "todo 0",
            ] {
                stdout.push_str(&format!("{marker} {line}\n"));
            }
            let run = prepare_executed_verify(
                "node --test",
                ExecOutput {
                    stdout,
                    stderr: String::new(),
                    exit_code: Some(0),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            let observed = crate::delta::observe(&run, false);
            assert_eq!(observed.tests, "zero", "{marker}");
            assert_eq!(observed.test_count, Some(0));
            assert_eq!(run.tests_status(true), "unknown");
        }
    }

    #[test]
    fn go_list_is_discovery_even_with_successful_package_rows() {
        assert!(go_test_listing(
            r"C:\Go\bin\go.exe",
            Some(&["test".into(), "-list=x".into()])
        ));
        assert!(!go_test_listing("go test -list . && go test .", None));
        assert!(!go_test_listing("go test -list .|head", None));
        let row = "ok  \texample.org/pkg\t0.012s";
        for (command, prefix, expected) in [
            ("go test -list .", "TestFirst\nTestSecond\n", "zero"),
            ("go test -list=Missing", "", "zero"),
            ("go test --list Missing", "", "zero"),
            ("go test -list 'Missing|Another' errors", "", "zero"),
            (
                r#""C:\Program Files\Go\bin\go.exe" test "-list=A|B""#,
                "",
                "zero",
            ),
            ("exec", "TestOnly\n", "zero"),
            ("go test -v", "--- SKIP: TestX (0.02s)\nPASS\n", "zero"),
            (
                "go test -run none",
                "testing: warning: no tests to run\nPASS\n",
                "zero",
            ),
            ("go test", "PASS\n", "ran"),
            (
                "go test -v",
                "=== RUN   TestX\n--- PASS: TestX (0.01s)\nPASS\n",
                "ran",
            ),
            ("go test ./...", "", "ran"),
        ] {
            let run = prepare_executed_verify(
                command,
                ExecOutput {
                    stdout: format!("{prefix}{row}"),
                    stderr: String::new(),
                    exit_code: Some(0),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            let observed = crate::delta::observe(&run, false);
            assert_eq!(observed.tests, expected, "{command} {prefix}");
            if expected == "zero" {
                assert_eq!(observed.test_count, Some(0));
            }
        }
    }

    #[test]
    fn go_test_listing_handles_dash_c_value_flags_and_stop_markers() {
        for cmd in [
            "go -C ./sub test -list .",
            "go -C=./sub test -list=.",
            r#"go -C "dir with space" test -list 'A|B'"#,
            "go test -C ./sub -list .",
            "go test -v -skip -list -list . ./pkg1",
        ] {
            assert!(go_test_listing(cmd, None), "expected listing: {cmd}");
        }
        for cmd in [
            "go test -- -list=foo",
            "go test -args -list .",
            "go test --args -list=.",
            "go test -v -skip -list ./pkg1",
            "go test -v --skip -list ./pkg1",
            "go test -v -run -list ./pkg1",
            "go test -v -tags -list ./pkg1",
            "go test -C -list ./pkg1",
            "go -C ./sub build -list .",
            "go -C= test -list .",
        ] {
            assert!(!go_test_listing(cmd, None), "unexpected listing: {cmd}");
        }
        assert!(go_test_listing(
            "go",
            Some(&[
                "-C".into(),
                "./sub".into(),
                "test".into(),
                "-list=TestA".into(),
            ])
        ));
        assert!(!go_test_listing(
            "go",
            Some(&["test".into(), "--".into(), "-list=foo".into()])
        ));
        assert!(!go_test_listing(
            "go",
            Some(&[
                "test".into(),
                "-skip".into(),
                "-list".into(),
                "./pkg1".into()
            ])
        ));
        assert!(!go_test_listing("go test -pgo -list ./pkg1", None));
        assert!(!go_test_listing("go test -list $(go test ./pkg1)", None));

        for stdout in [
            "ok  \texample.org/pkg1\t0.002s\nTestFoo\nok  \texample.org/pkg2\t0.003s\n",
            "TestFoo\nok  \texample.org/pkg1\t0.002s\nok  \texample.org/pkg2\t0.003s\n",
        ] {
            let run = prepare_executed_verify(
                "exec",
                ExecOutput {
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            let observed = crate::delta::observe(&run, false);
            assert_eq!(observed.tests, "unknown", "{stdout}");
            assert_eq!(observed.test_count, None, "{stdout}");
        }
    }

    #[test]
    fn node_empty_file_plans_do_not_count_as_tests() {
        let empty = "1..0\n# Subtest: tests\\empty.mjs\nok 1 - tests\\empty.mjs";
        let actual = "# Subtest: real\nok 2 - real";
        for (items, tests, passed, failed, expected) in [
            (empty.to_owned(), 1, 1, 0, "zero"),
            (format!("{empty}\n{empty}"), 2, 2, 0, "zero"),
            (format!("{empty}\n{actual}"), 2, 2, 0, "ran"),
            (
                format!("{empty}\n# Subtest: real\nnot ok 2 - real"),
                2,
                1,
                1,
                "ran",
            ),
            (
                "# Subtest: named.mjs\nok 1 - named.mjs".into(),
                1,
                1,
                0,
                "ran",
            ),
            ("✔ tests\\empty.mjs (1.2ms)".into(), 1, 1, 0, "unknown"),
            (
                concat!(
                    "TAP version 13\n# Subtest: scripts\\\\child-env.mjs\nok 1 - scripts\\\\child-env.mjs\n",
                    "  ---\n  duration_ms: 92.3261\n  type: 'test'\n  ...",
                ).into(),
                1, 1, 0, "unknown",
            ),
        ] {
            let marker = if items.starts_with('✔') { "ℹ" } else { "#" };
            let stdout = format!(
                "{items}\n1..{tests}\n{marker} tests {tests}\n{marker} pass {passed}\n{marker} fail {failed}"
            );
            let executed = prepare_executed_verify(
                "node --test",
                ExecOutput {
                    stdout: stdout.clone(),
                    stderr: String::new(),
                    exit_code: Some(failed),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            assert_eq!(executed.tests_status(false), expected, "{stdout}");
            assert_eq!(executed.passed, failed == 0);
        }
    }

    #[test]
    fn empty_tap_files_preserve_other_runner_evidence() {
        let empty =
            "1..0\n# Subtest: empty.mjs\nok 1 - empty.mjs\n1..1\n# tests 1\n# pass 1\n# fail 0";
        for (other, expected, count) in [
            ("", "zero", Some(0)),
            ("test result: ok. 0 passed; 0 failed", "zero", Some(0)),
            (
                "test result: ok. 2 passed; 0 failed\nTests: 1 passed, 1 total",
                "ran",
                Some(3),
            ),
            ("test module::smoke ... ok", "ran", None),
            ("# Subtest: empty.mjs\nok 2 - empty.mjs", "ran", None),
            ("collected 2 items", "unknown", None),
        ] {
            let executed = prepare_executed_verify(
                "check",
                ExecOutput {
                    stdout: empty.into(),
                    stderr: other.into(),
                    exit_code: Some(0),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            let observation = crate::delta::observe(&executed, false);
            assert_eq!(observation.tests, expected, "{other}");
            assert_eq!(observation.test_count, count, "{other}");
        }
    }

    #[test]
    fn receipt_node_discovery_and_skips_are_not_executed_tests() {
        for prefix in ["ℹ", "#"] {
            let skipped =
                format!("{prefix} tests 1\n{prefix} pass 0\n{prefix} fail 0\n{prefix} skipped 1");
            let zero = format!("{prefix} tests 0\n{prefix} pass 0\n{prefix} fail 0");
            let passed =
                format!("{prefix} tests 2\n{prefix} pass 1\n{prefix} fail 0\n{prefix} skipped 1");
            let failed = format!("{prefix} tests 1\n{prefix} pass 0\n{prefix} fail 1");
            for (stdout, code, expected) in [
                (format!("{prefix} tests 1"), 0, "unknown"),
                (format!("{prefix} pass 1"), 0, "unknown"),
                (skipped.clone(), 0, "unknown"),
                (zero.clone(), 0, "zero"),
                (format!("{zero}\n{skipped}"), 0, "unknown"),
                (format!("{skipped}\n{passed}\n{zero}"), 0, "ran"),
                (
                    format!("{skipped}\ntest result: ok. 1 passed; 0 failed"),
                    0,
                    "ran",
                ),
                (failed, 1, "ran"),
            ] {
                let executed = prepare_executed_verify(
                    "check",
                    ExecOutput {
                        stdout: stdout.clone(),
                        stderr: String::new(),
                        exit_code: Some(code),
                        error: None,
                        timed_out: false,
                    },
                    0,
                    1024,
                );
                assert_eq!(executed.tests_status(false), expected, "{stdout}");
            }
        }
    }

    #[test]
    fn receipt_distinguishes_zero_tests_and_unconfirmed_builds() {
        for (stdout, tests, truncated) in [
            ("# tests 0", "zero", "unknown"),
            (
                "test result: ok. 0 passed; 0 failed; 3 ignored",
                "zero",
                "unknown",
            ),
            (
                "test result: ok. 4 passed; 0 failed\n# tests 0",
                "ran",
                "ran",
            ),
            ("collected 3 items", "unknown", "unknown"),
            ("compiled successfully", "unknown", "unknown"),
        ] {
            let executed = prepare_executed_verify(
                "check",
                ExecOutput {
                    stdout: stdout.into(),
                    stderr: String::new(),
                    exit_code: Some(0),
                    error: None,
                    timed_out: false,
                },
                0,
                1024,
            );
            assert_eq!(executed.tests_status(false), tests, "{stdout}");
            assert_eq!(executed.tests_status(true), truncated, "{stdout}");
        }
    }

    #[tokio::test]
    async fn standalone_verify_propagates_capture_truncated_into_tests_status() {
        let cwd = std::env::temp_dir();
        let out = run_standalone_verify_with(
            "cargo test",
            &cwd,
            StandaloneVerifyConfig::default(),
            async |cmd, _, _, max_bytes| {
                let mut executed = prepare_executed_verify(
                    cmd,
                    ExecOutput {
                        stdout: "running 0 tests\ntest result: ok. 0 passed; 0 failed".to_owned(),
                        stderr: String::new(),
                        exit_code: Some(0),
                        error: None,
                        timed_out: false,
                    },
                    1,
                    max_bytes,
                );
                executed.capture_truncated = true;
                executed
            },
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("tests:unknown"), "{}", out.text);
        assert_eq!(
            out.structured_content
                .as_ref()
                .and_then(|v| v.get("tests"))
                .and_then(serde_json::Value::as_str),
            Some("unknown")
        );
    }

    #[tokio::test]
    async fn execute_verify_shell_uses_dash_dash_separator_so_leading_dash_is_not_option() {
        let cwd = std::env::temp_dir();
        let (out, _) = execute_verify_shell("-definitely-not-a-valid-command", &cwd, 5_000).await;
        assert!(out.exit_code != Some(0));
        let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
        assert!(
            !combined.contains("invalid option") && !combined.contains("illegal option"),
            "shell must pass `--` before command so leading `-` is never parsed as shell option: {combined}"
        );
    }

    #[test]
    fn verify_shell_invocation_sets_pythonutf8_and_refreshed_path_on_windows_branches() {
        // 1. Windows Git Bash branch injects CI, NO_COLOR, PYTHONUTF8, MSYS_NO_PATHCONV, and PATH.
        let (prog_bash, args_bash, env_bash) = build_verify_shell_invocation(
            "pytest -q",
            |_| false,
            Some(Path::new(r"C:\Program Files\Git\usr\bin\bash.exe")),
            |bash| {
                assert!(bash.is_some());
                Some(r"C:\proc;C:\reg;C:\Program Files\Git\usr\bin".to_string())
            },
        );
        assert_eq!(prog_bash, r"C:\Program Files\Git\usr\bin\bash.exe");
        assert_eq!(args_bash, vec!["-c", "--", "pytest -q"]);
        assert!(env_bash.contains(&("CI", "1".to_string())));
        assert!(env_bash.contains(&("NO_COLOR", "1".to_string())));
        assert!(env_bash.contains(&("PYTHONUTF8", "1".to_string())));
        assert!(env_bash.contains(&("MSYS_NO_PATHCONV", "1".to_string())));
        assert!(env_bash.contains(&(
            "PATH",
            r"C:\proc;C:\reg;C:\Program Files\Git\usr\bin".to_string()
        )));

        // 2. Windows cmd.exe fallback injects PYTHONUTF8 and refreshed registry PATH (no MSYS_NO_PATHCONV).
        let (prog_cmd, args_cmd, env_cmd) = build_verify_shell_invocation(
            "python -c \"print(1)\"",
            |k| k.eq_ignore_ascii_case("CI"),
            None,
            |bash| {
                assert!(bash.is_none());
                Some(r"C:\proc;C:\reg".to_string())
            },
        );
        assert_eq!(prog_cmd, "cmd.exe");
        assert_eq!(args_cmd, vec!["/d", "/s", "/c", "python -c \"print(1)\""]);
        assert!(!env_cmd.iter().any(|(k, _)| *k == "CI"));
        assert!(env_cmd.contains(&("NO_COLOR", "1".to_string())));
        assert!(env_cmd.contains(&("PYTHONUTF8", "1".to_string())));
        assert!(!env_cmd.iter().any(|(k, _)| *k == "MSYS_NO_PATHCONV"));
        assert!(env_cmd.contains(&("PATH", r"C:\proc;C:\reg".to_string())));

        // 3. Respects existing PYTHONUTF8 env var on Windows.
        let (_, _, env_keep_py) = build_verify_shell_invocation(
            "echo hi",
            |k| k.eq_ignore_ascii_case("PYTHONUTF8"),
            None,
            |_| None,
        );
        assert!(!env_keep_py.iter().any(|(k, _)| *k == "PYTHONUTF8"));
    }
}
