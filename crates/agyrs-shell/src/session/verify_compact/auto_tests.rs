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
        input.stdout.lines().next_back().map(str::to_owned)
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
    let raw = read_job(
        &ReadJobRequest {
            log_id: Some(response["log_id"].as_str().unwrap_or_default().to_string()),
            stream: Some(StreamSelection::Stdout),
            ..Default::default()
        },
        service.jobs(),
        CancellationToken::new(),
        None,
        None,
    )
    .await;
    let batch = service
        .execute_batch(
            serde_json::from_value(json!({
                "options":{"verify_compact":"auto"},
                "commands":[
                    {"id":"build","command":"./cargo test"},
                    {"command":"printf '%s' \"$OUT_build\"","after":["build"]},
                    {"command":"./cargo test","options":{"verify_compact":"off"}},
                    {"command":"./cargo test","options":{"tail_lines":1}}
                ]
            }))
            .unwrap(),
            CancellationToken::new(),
            None,
            None,
        )
        .await
        .unwrap();
    service.close().await;
    std::fs::remove_file(script).unwrap();
    std::fs::remove_dir(dir).unwrap();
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
}
