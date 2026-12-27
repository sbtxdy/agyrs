use super::*;

fn temp_audit_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agyrs-audit-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn resolves_audit_dir_fallback_order() {
    let tmp = PathBuf::from(r"C:\Temp");
    for (local, base) in [
        (
            Some(r" C:\Users\demo\AppData\Local "),
            r"C:\Users\demo\AppData\Local",
        ),
        (Some("   "), r"C:\Temp"),
        (None, r"C:\Temp"),
    ] {
        let dir = audit_dir_from(
            |key| {
                assert_eq!(key, "LOCALAPPDATA");
                local
            },
            tmp.clone(),
        );
        assert_eq!(dir, PathBuf::from(base).join("agyrs-shell"));
    }
}

#[test]
fn audit_timestamps_keep_three_utc_fraction_digits_and_preserve_existing_values() {
    let line = format_audit_line(AuditRecord::default()).expect("stamp missing timestamp");
    let stored: AuditRecord = serde_json::from_str(&line).expect("audit record");
    for ts in [AuditRecord::now_utc().ts, stored.ts] {
        let parsed = ts.parse::<Timestamp>().expect("UTC timestamp");
        assert_eq!(ts, format!("{parsed:.3}"));
        assert_eq!(ts.len(), "2026-10-01T00:00:00.000Z".len());
    }
    let record = AuditRecord {
        ts: "2026-10-01T09:00:00.123456789+08:00".to_owned(),
        ..AuditRecord::default()
    };
    let line = format_audit_line(record.clone()).expect("serialize existing timestamp");
    assert_eq!(
        serde_json::from_str::<AuditRecord>(&line).expect("audit record"),
        record
    );
}

#[test]
fn oversized_audit_preserves_only_fixed_lifecycle_reasons() {
    for (phase, reason, keep) in [
        ("handoff", "mcp_cancelled", true),
        ("handoff", "foreground_wait_elapsed", true),
        ("handoff", "stop_failed", true),
        ("finish", "timeout", true),
        ("session-closed", "shutdown", true),
        ("handoff", "timeout", false),
        ("handoff", "private diagnostic", false),
        ("finish", "private diagnostic", false),
    ] {
        let row = AuditRecord {
            phase: Some(phase.into()),
            command: Some("x".repeat(AUDIT_RECORD_MAX_BYTES + 1)),
            reason: Some(reason.into()),
            ..AuditRecord::now_utc()
        };
        let line = format_audit_line(row).unwrap();
        let saved: AuditRecord = serde_json::from_str(&line).unwrap();
        assert!(saved.record_truncated);
        assert_eq!(saved.reason.as_deref(), keep.then_some(reason));
    }
}

#[test]
fn truncates_oversized_records_above_64_kib_to_correlatable_summary() {
    let mut rec = AuditRecord::now_utc();
    rec.audit_id = Some("aud-big".to_string());
    rec.tool = Some("exec".to_string());
    rec.phase = Some("finish".to_string());
    rec.shell = Some("bash".to_string());
    rec.exit_code = Some(7);
    rec.command = Some(format!("echo {}", "x".repeat(AUDIT_RECORD_MAX_BYTES + 128)));

    let line = format_audit_line(rec).unwrap();
    assert!(line.ends_with('\n'));
    assert!(line.len() < 1024);
    let parsed: AuditRecord = serde_json::from_str(line.trim_end()).unwrap();
    assert!(parsed.record_truncated);
    assert_eq!(parsed.audit_id.as_deref(), Some("aud-big"));
    assert_eq!(parsed.exit_code, Some(7));
    assert_eq!(
        parsed.command.as_deref(),
        Some("[command omitted: oversized audit record]")
    );
}

#[tokio::test]
async fn rotates_at_5_mib_boundary_and_preserves_fifo_order() {
    let dir = temp_audit_dir("rotate-5mib");
    let file = dir.join("audit.jsonl");
    let prev = prev_file_path_for(&file);

    // Pre-seed the active file with one valid line padded up to AUDIT_MAX_BYTES (5 MiB).
    let first_rec = AuditRecord {
        ts: "2026-10-01T10:00:00.000Z".to_string(),
        audit_id: Some("old-1".to_string()),
        tool: Some("exec".to_string()),
        phase: Some("finish".to_string()),
        exit_code: Some(0),
        ..AuditRecord::default()
    };
    let mut seed = serde_json::to_string(&first_rec).unwrap();
    seed.push('\n');
    let pad_len = (AUDIT_MAX_BYTES as usize).saturating_sub(seed.len());
    seed.push_str(&" ".repeat(pad_len));
    fs::write(&file, seed.as_bytes()).unwrap();

    // Next append crosses the 5 MiB limit and triggers rotation to `audit.jsonl.1`.
    let second = AuditRecord {
        ts: "2026-10-01T10:01:00.000Z".to_string(),
        audit_id: Some("new-2".to_string()),
        tool: Some("exec".to_string()),
        phase: Some("finish".to_string()),
        shell: Some("bash".to_string()),
        command: Some("TOKEN=secret-val echo ok".to_string()),
        exit_code: Some(0),
        ..AuditRecord::default()
    };
    append_audit_to(&file, second).await.unwrap();
    flush_audit().await;

    assert!(prev.is_file(), "rotated audit.jsonl.1 should exist");
    assert!(file.is_file(), "fresh audit.jsonl should exist");
    let new_content = fs::read_to_string(&file).unwrap();
    assert!(!new_content.contains("secret-val"));
    assert!(new_content.contains("TOKEN=[REDACTED] echo ok"));
    assert!(new_content.contains("\"audit_id\":\"new-2\""));
    let prev_content = fs::read_to_string(&prev).unwrap();
    assert!(prev_content.starts_with("{\"ts\":\"2026-10-01T10:00:00.000Z\""));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn serializes_concurrent_writes_in_submission_order_and_flushes() {
    let dir = temp_audit_dir("fifo");
    let file = dir.join("audit.jsonl");

    let mut futs = Vec::new();
    for i in 0..8 {
        let rec = AuditRecord {
            ts: format!("2026-10-01T12:00:0{i}.000Z"),
            audit_id: Some(format!("seq-{i}")),
            tool: Some("exec".to_string()),
            phase: Some("finish".to_string()),
            exit_code: Some(0),
            ..AuditRecord::default()
        };
        futs.push(append_audit_to(&file, rec));
    }
    for fut in futs {
        fut.await.unwrap();
    }
    flush_audit().await;

    let lines: Vec<AuditRecord> = fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ids: Vec<&str> = lines.iter().filter_map(|r| r.audit_id.as_deref()).collect();
    assert_eq!(
        ids,
        [
            "seq-0", "seq-1", "seq-2", "seq-3", "seq-4", "seq-5", "seq-6", "seq-7"
        ]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checks_audit_directory_writability_for_existing_missing_and_file_targets() {
    let dir = temp_audit_dir("writable");
    let check_existing = check_audit_directory_writable(&dir);
    assert_eq!(check_existing.writable, Some(true));
    assert_eq!(check_existing.error, None);

    let nested_missing = dir.join("not-yet-created").join("child");
    let check_missing = check_audit_directory_writable(&nested_missing);
    assert_eq!(check_missing.writable, None);
    assert_eq!(check_missing.parent_writable, Some(true));
    assert_eq!(
        check_missing.checked_directory.as_deref(),
        Some(dir.as_path())
    );

    let file_target = dir.join("not-a-dir");
    fs::write(&file_target, b"x").unwrap();
    let check_file = check_audit_directory_writable(&file_target);
    assert_eq!(check_file.writable, Some(false));
    assert_eq!(check_file.error.as_deref(), Some("NOT_A_DIRECTORY"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spawn_audit_append_registers_with_flush_barrier_before_spawning() {
    let dir = temp_audit_dir("spawn-flush");
    let file = dir.join("audit.jsonl");

    for i in 0..4 {
        let rec = AuditRecord {
            ts: format!("2026-10-01T13:00:0{i}.000Z"),
            audit_id: Some(format!("bg-{i}")),
            tool: Some("exec".to_string()),
            phase: Some("finish".to_string()),
            exit_code: Some(0),
            ..AuditRecord::default()
        };
        spawn_audit_append(Some(file.clone()), rec);
    }
    flush_audit().await;

    let lines: Vec<AuditRecord> = fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ids: Vec<&str> = lines.iter().filter_map(|r| r.audit_id.as_deref()).collect();
    assert_eq!(ids, ["bg-0", "bg-1", "bg-2", "bg-3"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn audit_append_times_out_while_another_process_holds_the_lock() {
    const CHILD_DIR: &str = "AGYRS_TEST_AUDIT_LOCK_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let file = PathBuf::from(dir).join("audit.jsonl");
        let err = append_line_locked_sync(&file, "blocked\n", AUDIT_MAX_BYTES)
            .expect_err("another process owns this directory's lock");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(!file.exists());
        return;
    }

    let dir = temp_audit_dir("process-lock");
    let key = resolve_audit_dir_lock_key(&dir, false).unwrap();
    let child = with_named_pipe_lock(
        AUDIT_LOCK_PREFIX,
        &key,
        AUDIT_LOCK_WAIT,
        AUDIT_LOCK_RETRY,
        || {
            let test = concat!(
                module_path!(),
                "::audit_append_times_out_while_another_process_holds_the_lock"
            );
            std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", test.split_once("::").unwrap().1])
                .env(CHILD_DIR, &dir)
                .output()
        },
    )
    .expect("run contender under the audit lock");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
    let file = dir.join("audit.jsonl");
    append_line_locked_sync(&file, "acquired\n", AUDIT_MAX_BYTES).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"acquired\n");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn spawn_audit_append_and_flush_audit_wait_for_cross_process_named_pipe_lock() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = temp_audit_dir("flush-blocks-on-lock");
    let file = dir.join("audit.jsonl");
    let physical_dir = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    let lock_key = physical_dir.to_string_lossy().to_ascii_lowercase();

    let released = Arc::new(AtomicBool::new(false));
    let released_clone = Arc::clone(&released);
    let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();

    let holder = std::thread::spawn(move || {
        with_named_pipe_lock::<(), io::Error, _>(
            AUDIT_LOCK_PREFIX,
            &lock_key,
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                let acquired_at = std::time::Instant::now();
                let _ = acquired_tx.send(acquired_at);
                std::thread::sleep(Duration::from_millis(120));
                released_clone.store(true, Ordering::Release);
                Ok(())
            },
        )
        .expect("holder thread should acquire audit named-pipe lock");
    });

    let lock_acquired_at = acquired_rx
        .await
        .expect("holder thread should signal lock acquisition");
    assert!(
        !released.load(Ordering::Acquire),
        "named-pipe lock must still be held before enqueueing audit record"
    );

    let rec = AuditRecord {
        ts: "2026-10-01T14:00:00.000Z".to_string(),
        audit_id: Some("blocked-flush-1".to_string()),
        tool: Some("exec".to_string()),
        phase: Some("finish".to_string()),
        shell: Some("bash".to_string()),
        command: Some("API_KEY=secret-val echo ok".to_string()),
        exit_code: Some(0),
        ..AuditRecord::default()
    };
    // Immediately invoke spawn_audit_append + flush_audit with zero sleep in between.
    spawn_audit_append(Some(file.clone()), rec);
    flush_audit().await;

    assert!(
        released.load(Ordering::Acquire),
        "flush_audit returned before the cross-process named-pipe lock was released"
    );
    assert!(
        lock_acquired_at.elapsed() >= Duration::from_millis(100),
        "flush_audit returned too early while lock was held: {:?}",
        lock_acquired_at.elapsed()
    );

    holder
        .join()
        .expect("lock holder thread should finish cleanly");

    let lines: Vec<AuditRecord> = fs::read_to_string(&file)
        .expect("audit file must be written by the time flush_audit returns")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].audit_id.as_deref(), Some("blocked-flush-1"));
    assert_eq!(
        lines[0].command.as_deref(),
        Some("API_KEY=[REDACTED] echo ok")
    );

    let _ = fs::remove_dir_all(&dir);
}
