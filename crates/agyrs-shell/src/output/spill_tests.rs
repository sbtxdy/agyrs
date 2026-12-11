use super::*;

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agyrs-{tag}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn parses_spill_and_script_filenames() {
    let log = parse_spill_filename("12345-1700000000000-a1b2c3d4.log").unwrap();
    assert_eq!(log.owner_pid, Some(12345));
    assert_eq!(log.created_ms, 1_700_000_000_000);
    assert!(!log.is_script);

    let script = parse_spill_filename("999-cmd-1700000000000-deadbeef.sh").unwrap();
    assert_eq!(script.owner_pid, Some(999));
    assert!(script.is_script);

    assert!(parse_spill_filename("123-cmd-1700000000000-deadbeef.log").is_none());
    assert!(parse_spill_filename("123-1700000000000-deadbeef.sh").is_none());
    assert!(parse_spill_filename("0-1700000000000-deadbeef.log").is_none());
    assert!(parse_spill_filename("random.txt").is_none());
}

#[test]
fn spill_sink_enforces_cap_and_reads_back() {
    let dir = temp_test_dir("spill-cap");
    let mut sink = SpillSink::new_in_dir(dir.clone(), 10);
    sink.write(b"012345");
    sink.write(b"6789ABCDEF");
    sink.flush();

    assert!(sink.is_truncated());
    assert_eq!(sink.bytes_written(), 10);
    assert!(sink.error().is_none());
    let path = sink.path().unwrap().to_path_buf();
    assert!(path.exists());

    let mut reader = sink.open_reader().unwrap();
    assert_eq!(reader.len(), 10);
    let mut buf = Vec::new();
    reader.read_at_into(2, 5, &mut buf).unwrap();
    assert_eq!(buf, b"23456");
    reader.read_at_into(0, 4, &mut buf).unwrap();
    assert_eq!(buf, b"0123");
    // Sequential continuation without seek
    reader.read_at_into(4, 6, &mut buf).unwrap();
    assert_eq!(buf, b"456789");
    // Backward seek reuse
    reader.read_at_into(1, 3, &mut buf).unwrap();
    assert_eq!(buf, b"123");
    drop(reader);

    sink.finish();
    sink.remove_file();
    assert!(!path.exists());
    drop(sink);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn clean_spill_dir_respects_live_dead_reused_and_age() {
    let dir = temp_test_dir("spill-gc");
    let now = now_epoch_ms();
    let our_pid = std::process::id();
    let live_foreign = our_pid.saturating_add(100_001);
    let dead_foreign = our_pid.saturating_add(100_002);
    let reused_foreign = our_pid.saturating_add(100_003);

    let own_path = dir.join(format!("{our_pid}-{now}-11111111.log"));
    let live_path = dir.join(format!("{live_foreign}-{now}-22222222.log"));
    let dead_path = dir.join(format!("{dead_foreign}-{now}-33333333.log"));
    let reused_created = now.saturating_sub(10_000);
    let reused_path = dir.join(format!("{reused_foreign}-{reused_created}-44444444.log"));
    let other_path = dir.join("keep-me.txt");

    fs::write(&own_path, b"own").unwrap();
    fs::write(&live_path, b"live-foreign").unwrap();
    fs::write(&dead_path, b"dead-foreign").unwrap();
    fs::write(&reused_path, b"reused-pid").unwrap();
    fs::write(&other_path, b"unrelated").unwrap();

    // Force cleans dead foreign and PID-reused foreign, but skips fresh own and live foreign.
    let report = clean_spill_dir_at_with(
        &dir,
        true,
        now + 60_000,
        SPILL_TOTAL_CAP_BYTES,
        |pid| pid == live_foreign || pid == reused_foreign,
        |pid| {
            if pid == live_foreign {
                Some(now.saturating_sub(50_000))
            } else if pid == reused_foreign {
                // Process started well after file creation and mtime -> PID reused.
                Some(now + 30_000)
            } else {
                None
            }
        },
    );

    assert_eq!(report.removed, 2);
    assert!(own_path.exists());
    assert!(live_path.exists());
    assert!(!dead_path.exists());
    assert!(!reused_path.exists());
    assert!(other_path.exists());

    // Advance virtual clock beyond 24h: expired own file is cleaned while live foreign stays.
    let report_old = clean_spill_dir_at_with(
        &dir,
        false,
        now + SPILL_MAX_AGE_MS + 60_000,
        SPILL_TOTAL_CAP_BYTES,
        |pid| pid == live_foreign,
        |_| Some(now.saturating_sub(50_000)),
    );
    assert_eq!(report_old.removed, 1);
    assert!(!own_path.exists());
    assert!(live_path.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn clean_spill_dir_enforces_multi_session_global_cap_protecting_live_owners() {
    use std::time::Duration;

    assert_eq!(SPILL_TOTAL_CAP_BYTES, 512 * 1024 * 1024);

    let dir = temp_test_dir("spill-global-cap");
    let now = now_epoch_ms();
    let our_pid = std::process::id();
    let live_foreign = our_pid.saturating_add(200_001);
    let dead_foreign = our_pid.saturating_add(200_002);

    let make_file = |name: String, size: usize, age_secs: u64| {
        let p = dir.join(name);
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .unwrap();
        f.set_len(size as u64).unwrap();
        let ts = SystemTime::now()
            .checked_sub(Duration::from_secs(age_secs))
            .unwrap_or(UNIX_EPOCH);
        f.set_modified(ts).unwrap();
        p
    };

    // Total = 4,300 B > cap (2,048 B). Live foreign alone is 1,500 B and must never be touched.
    let live_big = make_file(format!("{live_foreign}-{now}-aaaa0001.log"), 1_500, 120);
    let dead_old = make_file(format!("{dead_foreign}-{now}-bbbb0001.log"), 800, 100);
    let own_old = make_file(format!("{our_pid}-{now}-cccc0001.log"), 700, 80);
    let dead_mid = make_file(format!("{dead_foreign}-{now}-bbbb0002.log"), 800, 60);
    let own_new = make_file(format!("{our_pid}-{now}-cccc0002.log"), 500, 10);

    // Concurrent GC calls across 4 threads must converge cleanly with zero errors.
    let dir_arc = Arc::new(dir.clone());
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let d = Arc::clone(&dir_arc);
            std::thread::spawn(move || {
                clean_spill_dir_at_with(
                    &d,
                    false,
                    now + 1_000,
                    2_048,
                    |pid| pid == live_foreign,
                    |pid| (pid == live_foreign).then_some(now.saturating_sub(60_000)),
                )
            })
        })
        .collect();
    for h in handles {
        let rep = h.join().expect("concurrent GC thread must not panic");
        assert!(
            rep.errors.is_empty(),
            "unexpected concurrent GC errors: {:?}",
            rep.errors
        );
    }

    // Oldest evictable files (dead_old 800, own_old 700, dead_mid 800 -> 2,300 removed) leave
    // live_big (1,500) + own_new (500) = 2,000 <= 2,048.
    assert!(
        live_big.exists(),
        "live foreign owner's spill must never be evicted"
    );
    assert!(!dead_old.exists(), "oldest dead-owner file must be evicted");
    assert!(
        !own_old.exists(),
        "older own file must be evicted under cap pressure"
    );
    assert!(
        !dead_mid.exists(),
        "mid-age dead-owner file must be evicted to drop below cap"
    );
    assert!(
        own_new.exists(),
        "newest file keeping total <= cap must be preserved"
    );

    // Even if live foreign owners alone exceed cap (1,500 > 1,024), all remaining evictable files
    // are reclaimed while live foreign spill remains protected.
    let extreme = clean_spill_dir_at_with(
        &dir,
        false,
        now + 1_000,
        1_024,
        |pid| pid == live_foreign,
        |pid| (pid == live_foreign).then_some(now.saturating_sub(60_000)),
    );
    assert!(extreme.errors.is_empty());
    assert_eq!(extreme.removed, 1);
    assert!(!own_new.exists());
    assert!(live_big.exists());
    assert_eq!(extreme.total_bytes, 1_500);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn background_orphan_spill_gc_skips_current_pid_and_reclaims_dead_owner() {
    let dir = temp_test_dir("orphan-gc");
    let now = now_epoch_ms();
    let cur_pid = std::process::id();
    let dead_pid = cur_pid.saturating_add(900_000);

    let own = dir.join(format!("{cur_pid}-{now}-aaaaaaaa.log"));
    let dead = dir.join(format!("{dead_pid}-{}-bbbbbbbb.log", now - 3 * 3_600_000));
    fs::write(&own, vec![b'a'; 1_200]).unwrap();
    fs::write(&dead, vec![b'b'; 1_200]).unwrap();

    let report =
        clean_spill_dir_at_with_policy(&dir, false, true, now + 1_000, 1_000, |_| false, |_| None);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        own.exists(),
        "background GC must never evict active current-PID spill"
    );
    assert!(
        !dead.exists(),
        "background GC must reclaim dead-owner spill over budget"
    );
    assert_eq!(report.removed, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remove_file_with_retry_recovers_from_transient_windows_sharing_lock() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = temp_test_dir("retry-remove");
    let script = dir.join("cmd-transient.sh");
    fs::write(&script, "echo hi\n").unwrap();

    let lock = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&script)
        .expect("open FILE_SHARE_READ handle");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b2 = std::sync::Arc::clone(&barrier);
    let releaser = std::thread::spawn(move || {
        b2.wait();
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(lock);
    });
    barrier.wait();

    crate::shared::win_path::remove_file_with_retry(&script)
        .expect("transient Windows sharing lock must clear within retry window");
    releaser.join().unwrap();
    assert!(!script.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn clean_spill_dir_refuses_symlink_or_junction_root() {
    let base = temp_test_dir("spill-link-root");
    let target = base.join("real-target");
    let link = base.join("link-spill");
    fs::create_dir_all(&target).unwrap();

    let now = now_epoch_ms();
    let dead_pid = std::process::id().saturating_add(300_000);
    let victim = target.join(format!("{dead_pid}-{now}-feedface.log"));
    fs::write(&victim, b"must-not-be-deleted").unwrap();

    let created = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .is_ok_and(|o| o.status.success());

    if created {
        let report = clean_spill_dir_at_with(
            &link,
            true,
            now + SPILL_MAX_AGE_MS + 60_000,
            0,
            |_| false,
            |_| None,
        );
        assert_eq!(report.removed, 0);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.message.contains("symlinked or reparse")),
            "expected symlink/reparse rejection, got: {:?}",
            report.errors
        );
        assert!(
            victim.exists(),
            "spill GC must never follow a symlinked or junction root directory"
        );
        let _ = fs::remove_dir(&link);
    } else {
        crate::shared::require_env_test("mklink /J failed to create a junction for spill cleanup");
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn background_orphan_spill_gc_reclaims_dead_owner_after_ten_minutes_even_under_cap() {
    let dir = temp_test_dir("orphan-gc-10m");
    let now = now_epoch_ms();
    let cur_pid = std::process::id();
    let dead_pid = cur_pid.saturating_add(900_005);
    let live_pid = cur_pid.saturating_add(900_006);

    let dead_old = dir.join(format!("{dead_pid}-{}-11111111.log", now - 15 * 60_000));
    let dead_fresh = dir.join(format!("{dead_pid}-{}-22222222.log", now - 5 * 60_000));
    let live_old = dir.join(format!("{live_pid}-{}-33333333.log", now - 15 * 60_000));

    let write_with_age = |path: &Path, age_mins: u64| {
        let f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .unwrap();
        f.set_len(256).unwrap();
        let ts = SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(age_mins * 60))
            .unwrap_or(UNIX_EPOCH);
        f.set_modified(ts).unwrap();
    };
    write_with_age(&dead_old, 15);
    write_with_age(&dead_fresh, 5);
    write_with_age(&live_old, 15);

    let report = clean_spill_dir_at_with_policy(
        &dir,
        false,
        true,
        now,
        SPILL_TOTAL_CAP_BYTES,
        |pid| pid == live_pid,
        |pid| (pid == live_pid).then_some(now - 20 * 60_000),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        !dead_old.exists(),
        "dead-owner spill >10m must be reclaimed"
    );
    assert!(dead_fresh.exists(), "dead-owner spill <10m must be kept");
    assert!(live_old.exists(), "live-owner spill must be kept");
    assert_eq!(report.removed, 1);

    let _ = fs::remove_dir_all(&dir);
}
