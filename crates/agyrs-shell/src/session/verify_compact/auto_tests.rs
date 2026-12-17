use super::Runner;
use crate::exec::Runtime;
use crate::session::{BuildOutputCompactor, CompactCommandInput, ExecuteRequest};

#[test]
fn auto_requires_a_simple_build_command_and_rejects_format_flags() {
    for (command, expect) in [
        ("cargo test -p parser", Runner::Cargo),
        ("cargo +nightly clippy", Runner::Cargo),
        ("cargo nextest run", Runner::Cargo),
        ("python -m pytest -q", Runner::Pytest),
        ("pytest -k 'with spaces'", Runner::Pytest),
        ("go test ./...", Runner::Go),
        ("go test -v -run TestFast -count=1 ./...", Runner::Go),
        ("npm test", Runner::Npm),
        ("npm run test:unit", Runner::Npm),
        ("pnpm test", Runner::Npm),
        ("yarn test", Runner::Yarn),
        ("make test", Runner::Make),
    ] {
        for shell in [Runtime::Bash, Runtime::Pwsh] {
            let request = ExecuteRequest {
                command: command.into(),
                shell,
                ..Default::default()
            };
            assert_eq!(Runner::for_command(&request), Some(expect), "{command}");
        }
    }
    let mut native = ExecuteRequest {
        shell: Runtime::Native,
        command: r"C:\Tool Chain\CARGO.EXE".into(),
        native_args: Some(vec!["test".into()]),
        ..Default::default()
    };
    assert_eq!(Runner::for_command(&native), Some(Runner::Cargo));
    native
        .native_args
        .as_mut()
        .unwrap()
        .push("--message-format=json".into());
    assert_eq!(Runner::for_command(&native), None);
    for command in [
        "rg 'cargo test'",
        "git diff",
        "cat src/lib.rs",
        "cargo run",
        "cargo test && cat other",
        "pytest | head",
        "cargo test >result",
        "cargo test\npwd",
        "cargo test --message-format json",
        "cargo test -- --format=json",
        "cargo test -- --nocapture",
        "go test -json",
        "go test -json=true",
        "go test -list .",
        "go test -list=.",
        "go test --list=.",
        "go test -bench=. -benchmem",
        "go test --bench .",
        "go test -test.list .",
        "go test --test.bench=.",
        "go test -test.v",
        "go test -args -custom",
        "go test -cover",
        "cargo test -- --bench",
        "py -m pytest --csv=out",
        "pytest --junitxml=out",
        "pytest -s",
        "pytest -vs",
        "python -m pytest -qs",
        "pytest --collect-only",
        "pytest --co",
    ] {
        assert_eq!(
            Runner::for_command(&ExecuteRequest {
                command: command.into(),
                ..Default::default()
            }),
            None,
            "{command}"
        );
    }
}

#[test]
fn auto_requires_log_evidence_and_keeps_data_on_either_stream() {
    let summary = "test result: ok. 17 passed; 0 failed; 3 ignored\n";
    let build = "    Finished 'test' profile in 0.01s\n";
    assert!(Runner::Cargo.matches(summary, build));
    assert!(Runner::Cargo.matches("", " \x1b[31merror[E0425]\x1b[0m: unresolved item"));
    assert!(Runner::Pytest.matches("==== 1 failed, 2 skipped in 0.42s ====", ""));
    assert!(Runner::Pytest.matches("no tests ran in 0.01s", ""));
    assert!(Runner::Go.matches("ok  \tfoo/bar\t0.12s\nok  \tother\t(cached)", ""));
    assert!(Runner::Go.matches("--- FAIL: TestA (0.01s)\nFAIL\tfoo/bar\t0.01s", ""));
    assert!(Runner::Go.matches("?   \texample/no_test\t[no test files]\n", ""));
    assert!(Runner::Go.matches("ok  \texample/empty\t0.15s [no tests to run]\n", ""));
    assert!(!Runner::Go.matches("ok\tcode\tlabel\nok\t1\texample\n", ""));
    assert!(!Runner::Go.matches("FAIL\tcode\tlabel\n", ""));
    for data in [
        "TestMyHandler",
        "ExampleRouter",
        "FuzzInput",
        "BenchmarkMyHandler-8  12345  32.6 ns/op",
        "coverage: 45% of statements",
    ] {
        assert!(
            !Runner::Go.matches(&format!("{data}\nok  \tfoo/bar\t0.12s\n"), ""),
            "{data}"
        );
    }
    assert!(!Runner::Go.matches(summary, ""));
    assert!(Runner::Cargo.matches(summary, "mbx[1/4] A, B\nmbx[2/4] C, D"));
    assert!(!Runner::Cargo.matches("unrecognized stdout", build));
    for data in [
        "{\"result\":\"ok\"}\n",
        "[1, 2]\n",
        "[\n{\"test\":1}\n]\n",
        "name,count\r\nalpha,4\r\n",
        "id\tcount\n1\t42\n",
        "diff --git a/foo b/foo\n",
        "abc\0def",
    ] {
        assert!(!Runner::Cargo.matches(data, build), "{data}");
        assert!(!Runner::Cargo.matches(summary, data), "{data}");
        assert!(
            !Runner::Cargo.matches(&format!("running 1 test\n{data}\n{summary}"), ""),
            "{data}"
        );
        assert!(
            !Runner::Cargo.matches(summary, &format!("starting build\n{data}")),
            "{data}"
        );
        assert!(
            !Runner::Cargo.matches(&format!("{data}\n{summary}"), ""),
            "{data}"
        );
    }
}

struct Compactor;
impl BuildOutputCompactor for Compactor {
    fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
        input
            .stdout
            .lines()
            .chain(input.stderr.lines())
            .next_back()
            .map(str::to_owned)
    }
}

#[tokio::test]
async fn auto_changes_only_the_preview_and_keeps_raw_logs_and_batch_inputs() {
    use crate::env::detect_bash;
    use crate::jobs::{
        AuditTarget, JobRegistry, ReadJobRequest, RegistryLimits, StreamSelection, read_job,
    };
    use crate::session::{ExecutionService, ExecutionServiceConfig, StaticWorkspaceProvider};
    use crate::shared::limits::COMPACT_SCREEN_BYTES;
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio_util::sync::CancellationToken;

    if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
        .await
        .is_err()
    {
        let _ = crate::shared::require_env_test("verify_compact auto: Git Bash unavailable");
        return;
    }
    let dir = std::env::temp_dir().join(format!("agyrs-autocompact-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let script = dir.join("cargo");
    let summary = "test result: ok. 100 passed; 0 failed; 3 ignored";
    let log = format!(
        "{}{summary}\r\n",
        "test x::original ... ok  \r\n".repeat(100)
    );
    // Bash normalizes the script's own line endings. Emit CRLF at runtime.
    let escaped = log.replace("\r\n", r"\r\n");
    std::fs::write(&script, format!("#!/bin/bash\nprintf '%b' '{escaped}'\n")).unwrap();
    let wrapper = dir.join("node");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/bash\nprintf '%b' '{escaped}'\nif [[ $1 = hold ]]; then (cd / && sleep 2) >/dev/null & fi\n"
        ),
    )
    .unwrap();
    let npm = dir.join("npm");
    let jest_summary = "Tests: 100 passed, 100 total";
    let jest_stderr = format!(
        "{}Test Suites: 1 passed, 1 total\n{jest_summary}\n",
        "PASS src/suite.test.js (10 ms)\n".repeat(80)
    );
    std::fs::write(
        &npm,
        format!(
            "#!/bin/bash\nprintf '> app@1.0.0 test\\n> jest\\n'\nprintf '%s' '{jest_stderr}' >&2\n"
        ),
    )
    .unwrap();
    let service = ExecutionService::with_config(ExecutionServiceConfig {
        jobs: Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..Default::default()
        })),
        workspace: Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        output_compactor: Some(Arc::new(Compactor)),
        ..Default::default()
    });
    let request = ExecuteRequest {
        command: "./cargo test".into(),
        ..Default::default()
    };
    let response = service
        .execute(
            request,
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let read_raw = async |result: &serde_json::Value| {
        read_job(
            &ReadJobRequest {
                log_id: Some(result["log_id"].as_str().unwrap_or_default().to_string()),
                stream: Some(StreamSelection::Stdout),
                ..Default::default()
            },
            service.jobs(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
    };
    let raw = read_raw(&response).await;
    let batch = service
        .execute_batch(
            serde_json::from_value(json!({
                "options":{"verify_compact":"auto"},
                "commands":[
                    {"id":"build","command":"./cargo test"},
                    {"command":"printf '%s' \"$OUT_build\"","after":["build"]},
                    {"command":"./cargo test","options":{"verify_compact":"off"}},
                    {"command":"./cargo test","options":{"tail_lines":1}},
                    {"command":"./node test.mjs"},
                    {"command":"./node test.mjs","options":{"verify_compact":"off"}},
                    {"command":"./node -e noop"}
                ]
            }))
            .unwrap(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    let wrapper_raw = read_raw(&batch["results"][4]).await;
    // Only stderr stays open. Its lack of bytes does not imply a complete log.
    let held = service
        .execute(
            ExecuteRequest {
                command: "./node hold".into(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let npm_jest = service
        .execute(
            ExecuteRequest {
                command: "./npm test".into(),
                ..Default::default()
            },
            CancellationToken::new(),
            None,
            Some(COMPACT_SCREEN_BYTES),
        )
        .await
        .unwrap();
    let npm_jest_stderr = read_job(
        &ReadJobRequest {
            log_id: Some(npm_jest["log_id"].as_str().unwrap_or_default().to_string()),
            stream: Some(StreamSelection::Stderr),
            ..Default::default()
        },
        service.jobs(),
        CancellationToken::new(),
        None,
        None,
    )
    .await
    .unwrap();
    service.close().await;
    std::fs::remove_file(script).unwrap();
    std::fs::remove_file(wrapper).unwrap();
    std::fs::remove_file(npm).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert_eq!(npm_jest["verify_summary"], jest_summary, "{npm_jest}");
    assert_eq!(npm_jest_stderr["stderr"], jest_stderr);
    assert_eq!(response["verify_summary"], summary, "{response}");
    assert_eq!(response["truncated"], true);
    assert!(response["read_hint"].as_str().unwrap().contains("log_read"));
    assert_eq!(raw.unwrap()["stdout"], log);
    let items = &batch["results"];
    assert_eq!(items[0]["verify_summary"], summary, "{batch}");
    assert_eq!(items[1]["stdout"], log.trim_end());
    assert_eq!(items[2]["stdout"], log);
    assert!(items[2]["verify_summary"].is_null());
    assert!(items[3]["verify_summary"].is_null());
    assert_eq!(items[3]["stdout"].as_str().unwrap().trim_end(), summary);
    assert_eq!(items[4]["verify_summary"], summary, "{batch}");
    assert!(items[4]["log_id"].is_string());
    assert_eq!(wrapper_raw.unwrap()["stdout"], log);
    assert_eq!(held["spill_truncated"], true, "{held}");
    assert!(held["verify_summary"].is_null(), "{held}");
    assert_eq!(held["stdout"], log);
    for item in [&items[5], &items[6]] {
        assert_eq!(item["stdout"], log);
        assert!(item["verify_summary"].is_null());
    }
}

#[test]
fn auto_script_wrapper_accepts_test_runners_and_rejects_inline_or_structured_data() {
    for command in [
        "node bench_fixtures/big_test_log.mjs",
        "node --test tests/auth.test.mjs",
        "bun test",
        "npx vitest run",
        "vitest run",
        "jest",
        "pwsh -File scripts/check.ps1 l1",
        "pwsh -NoProfile -ExecutionPolicy Bypass -File scripts/check.ps1 l2",
        "powershell -NoLogo -f check.ps1",
        "npx tsx tests/run.ts",
        "just test",
        "cargo-nextest run",
        "cargo-nextest nextest run",
        "python scripts/run_tests.py",
        "bash scripts/test.sh",
    ] {
        assert_eq!(
            Runner::for_command(&ExecuteRequest {
                command: command.into(),
                ..Default::default()
            }),
            Some(Runner::Script),
            "{command}"
        );
    }

    for command in [
        "node -e 'console.log(1)'",
        "node --eval 'console.log(1)'",
        "node -p '1+1'",
        "node -pe '1+1'",
        "yarn node -e noop",
        "npx tsx -e noop",
        "mocha",
        "npx mocha",
        "playwright test",
        "npx playwright test",
        "ava",
        "npx ava",
        "python -m unittest discover",
        "cargo-nextest list",
        "pwsh -File -",
        "pwsh -CommandWithArgs noop -File script.ps1",
        "pwsh -OutputFormat XML -File test.ps1",
        "pwsh -File test.ps1 -OutputFormat XML",
        "pwsh -File test.ps1 -AsJson",
        "bash -s -- test.sh",
        "jest --listTests",
        "npm test -- --coverage",
        "deno eval 'console.log(1)'",
        "node bench.mjs --json",
        "npm test -- --reporter=json",
        "pwsh -Command 'Get-ChildItem'",
        "pwsh -c 'echo hi'",
        "bash -c 'echo hi'",
        "bash -lc 'cat test.log'",
        "sh -ec 'cat test.log'",
        "python -c 'print(1)'",
        "python -uc 'print(1)'",
    ] {
        assert_eq!(
            Runner::for_command(&ExecuteRequest {
                command: command.into(),
                ..Default::default()
            }),
            None,
            "{command}"
        );
    }

    // Strong test runner markers match on Runner::Script.
    assert!(Runner::Script.matches(
        "running 582 tests\ntest result: FAILED. 580 passed; 2 failed; 0 ignored\n",
        ""
    ));
    assert!(Runner::Script.matches(
        "Test Files  1 failed | 4 passed (5)\nTests  2 failed | 18 passed (20)\n",
        ""
    ));
    assert!(Runner::Script.matches(
        "Test Suites: 1 failed, 3 passed, 4 total\nTests:       2 failed, 18 passed, 20 total\n",
        ""
    ));
    assert!(Runner::Script.matches(
        "Test Suites: 1 skipped, 2 passed, 3 total\nTests:       1 skipped, 2 passed, 3 total\n",
        ""
    ));
    assert!(Runner::Script.matches("ℹ tests 12\nℹ pass 10\nℹ fail 2\n", ""));
    assert!(Runner::Script.matches("==== 2 failed, 10 passed in 0.85s ====\n", ""));

    assert!(Runner::Script.matches("# tests 0\n# suites 0\n# pass 0\n# fail 0\n", ""));
    assert!(Runner::Script.matches("", "error[E0425]: unresolved item\n"));
    assert!(Runner::Script.matches("Tests: 1 skipped, 1 total\n", ""));
    assert!(Runner::Script.matches("ok  \tfoo/bar\t0.12s\n", ""));

    // Ordinary non-test output or structured payloads stay untouched.
    assert!(!Runner::Script.matches("Finished building bundle in 1.2s\n", ""));
    assert!(!Runner::Script.matches("{\"passed\": 10}\ntest result: ok. 10 passed\n", ""));
    assert!(!Runner::Script.matches(
        "name,status\nauth,failed\ntest result: FAILED. 1 failed\n",
        ""
    ));
    assert!(!Runner::Script.matches("diff --git a/x b/x\ntest result: ok. 1 passed\n", ""));
}

#[test]
fn auto_keeps_prompt_like_script_reports_when_only_stderr_has_test_results() {
    let summary = "Tests: 1 passed, 1 total\n";
    for command in ["node report.mjs", "npm run report", "yarn run report"] {
        let runner = Runner::for_command(&ExecuteRequest {
            command: command.into(),
            ..Default::default()
        })
        .unwrap();
        for prefix in ["> ", "$ ", "==> "] {
            let report = format!("{prefix}report row 100: 1234567890\n").repeat(100);
            assert!(!runner.matches(&report, summary), "{command}: {prefix}");
        }
    }
}

#[test]
fn auto_script_wrapper_requires_unambiguous_log_evidence() {
    let summary = "test result: ok. 10 passed; 0 failed\n";
    for fragment in [
        "# fail 0",
        "# tests 2",
        "ℹ pass 2",
        "Tests: 3 total",
        "Tests: 3 failed attempts today",
        "error[ENV]: unset variable",
        "2 failed transfers in 5 minutes",
        "2 failed transfers in 1.2s",
    ] {
        assert!(!Runner::Script.matches(fragment, ""), "{fragment}");
    }
    assert!(!Runner::Script.matches("# tests 2\n", "# fail 0\n"));
    assert!(!Runner::Script.matches("ordinary data\n", summary));
    assert!(!Runner::Npm.matches(
        "> app@1.0.0 test\n> node dump.mjs\nordinary data\n",
        "Test Suites: 1 passed, 1 total\nTests: 12 passed, 12 total\n",
    ));
    assert!(!Runner::Npm.matches(
        "> app@1.0.0 test\n> jest\n",
        "Finished building bundle in 1.2s\n",
    ));
    assert!(!Runner::Npm.matches(
        "> app@1.0.0 test\n> jest\n",
        "{\"passed\":10}\nTest Suites: 1 passed, 1 total\n",
    ));

    // A generic progress prefix does not identify the tool that printed it.
    assert!(!Runner::Script.matches(
        "==> cargo clippy --workspace\n==> cargo nextest run\n",
        "error[E0425]: unresolved item\n",
    ));
    assert!(!Runner::Script.matches(
        "==> Step 1, lint\n==> Step 2, test\n",
        "Summary [ 1.20s] 12 tests run: 12 passed, 0 skipped\n",
    ));
    for data in [
        "<results>data</results>",
        "--- a/file\n+++ b/file",
        "id\tname\n1\tfile",
    ] {
        assert!(
            !Runner::Script.matches(&format!("{data}\n{summary}"), ""),
            "{data}"
        );
        assert!(!Runner::Script.matches(summary, data), "{data}");
    }
}

#[test]
fn auto_accepts_only_complete_banners_from_the_invoked_wrapper() {
    for (runner, banner, summary) in [
        (
            Runner::Npm,
            "> app@1.0.0 test\n> jest\n",
            "PASS src/a.test.js\nTest Suites: 1 passed, 1 total\nTests:       12 passed, 12 total\n",
        ),
        (
            Runner::Npm,
            "\x1b[32m> @team/app@1.0.0 test:unit C:\\repo\x1b[0m\r\n> jest\r\n",
            "Tests: 12 passed, 12 total\n",
        ),
        (
            Runner::Yarn,
            "yarn run v1.22.22\n$ jest\nDone in 1.42s.\n",
            "Test Suites: 1 failed, 1 total\nTests: 1 failed, 11 passed, 12 total\n",
        ),
        (
            Runner::Make,
            "make[1]: Entering directory '/work'\nmake[1]: Leaving directory '/work'\n",
            "error: could not compile `demo` (lib)\n",
        ),
    ] {
        assert!(runner.matches(banner, summary), "{banner}");
        assert!(!Runner::Script.matches(banner, summary), "{banner}");
        for data in ["> report", "$ report", "==> report"] {
            assert!(!runner.matches(&format!("{banner}{data}\n"), summary));
        }
    }
}
