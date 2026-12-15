use super::*;

#[test]
fn validates_program_names_and_includes_field_in_errors() {
    assert_eq!(
        check_program_name("whoami.exe", "doctor.which").unwrap(),
        "whoami.exe"
    );
    assert_eq!(check_program_name("git", "doctor --which").unwrap(), "git");
    let max_len = "a".repeat(255);
    assert_eq!(
        check_program_name(&max_len, "doctor.which").unwrap(),
        max_len
    );

    let too_long = "a".repeat(256);
    for bad in [
        "",
        "   ",
        "\t\r\n",
        "-v",
        "--version",
        "usr/bin/git",
        r"C:\git.exe",
        "git:exe",
        "git\0.exe",
        "git\x07.exe",
        "git\n.exe",
        "git\t.exe",
        &too_long,
    ] {
        let err = check_program_name(bad, "doctor.which").unwrap_err();
        assert!(
            err.contains("doctor.which"),
            "expected field name in error for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn validates_file_lock_paths_and_rejects_control_chars() {
    assert_eq!(
        check_file_lock_path(r"C:\temp\demo.txt", "file_locks.path").unwrap(),
        PathBuf::from(r"C:\temp\demo.txt")
    );
    assert_eq!(
        check_file_lock_path("D:/work/sub/../lock.log", "file_locks.path").unwrap(),
        PathBuf::from(r"D:\work\lock.log")
    );
    assert_eq!(
        check_file_lock_path(r"\\server\share\dir\file.bin", "file_locks.path").unwrap(),
        PathBuf::from(r"\\server\share\dir\file.bin")
    );

    for bad in [
        "",
        "   ",
        "relative\\file.txt",
        "/tmp/linux.txt",
        "C:relative.txt",
        r"\\server",
        "C:\\temp\\file\0.txt",
        "C:\\temp\\file.txt:ads\0stream",
        "C:\\temp\\file.txt:ads\x07stream",
        "C:\\temp\\file\x07.txt",
        "C:\\temp\\file.txt\n",
        "C:\\te\x01mp\\file.txt",
        "\\\\ser\x07ver\\share\\file.txt",
        "\\\\server\\sh\x07are",
    ] {
        let err = check_file_lock_path(bad, "file_locks.path").unwrap_err();
        assert!(
            err.contains("file_locks.path"),
            "expected field name in error for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn parses_netsh_excluded_ranges_in_english_and_chinese() {
    let english = "\
Protocol tcp Port Exclusion Ranges\r\n\
\r\n\
Start Port    End Port\r\n\
----------    --------\r\n\
      5357        5357\r\n\
     49670       49769\r\n\
     50000       50059     *\r\n\
\r\n\
* - Administered port exclusions.\r\n";

    assert_eq!(
        parse_netsh_excluded_ranges(english, 50025),
        Some(vec![ExcludedPortRange {
            start: 50000,
            end: 50059,
            administered: true,
        }])
    );
    assert_eq!(
        parse_netsh_excluded_ranges(english, 5357),
        Some(vec![ExcludedPortRange {
            start: 5357,
            end: 5357,
            administered: false,
        }])
    );
    assert_eq!(parse_netsh_excluded_ranges(english, 8080), Some(vec![]));

    let chinese = "\
协议 tcp 端口排除范围\r\n\
\r\n\
开始端口    结束端口\r\n\
----------    --------\r\n\
      5357        5357\r\n\
     50000       50059     *\r\n\
     50050       50100\r\n\
\r\n\
* - 管理的端口排除。\r\n";

    assert_eq!(
        parse_netsh_excluded_ranges(chinese, 50055),
        Some(vec![
            ExcludedPortRange {
                start: 50000,
                end: 50059,
                administered: true,
            },
            ExcludedPortRange {
                start: 50050,
                end: 50100,
                administered: false,
            },
        ])
    );

    let empty_table = "Start Port    End Port\n----------    --------\n";
    assert_eq!(parse_netsh_excluded_ranges(empty_table, 80), Some(vec![]));

    let error_output = "未找到以下命令: interface ipv6 show excludedportrange protocol=tcp。";
    assert_eq!(parse_netsh_excluded_ranges(error_output, 80), None);
    assert_eq!(parse_netsh_excluded_ranges("", 80), None);
}

#[test]
fn sanitizes_and_redacts_command_lines() {
    assert_eq!(sanitize_command_line("", 256), None);
    let raw = "node server.js --api-key=sk-proj-1234567890abcdefghij";
    let sanitized = sanitize_command_line(raw, 256).unwrap();
    assert!(!sanitized.contains("sk-proj-1234567890abcdefghij"));
    assert!(sanitized.contains("[REDACTED]"));

    let long = "x".repeat(500);
    let clipped = sanitize_command_line(&long, 32).unwrap();
    assert!(clipped.ends_with("..."));
    assert!(clipped.encode_utf16().count() <= 32);
}

#[tokio::test]
async fn filters_all_listeners_by_pid_and_address_without_changing_legacy_shape() {
    use std::net::TcpListener;

    let first = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = TcpListener::bind("127.0.0.1:0").unwrap();
    let pid = std::process::id();
    let diag = diagnose_filtered_port_listeners(
        None,
        ListenerFilter {
            pid: Some(pid),
            address: Some("127.0.0.1".parse().unwrap()),
            process: None,
        },
        false,
        CancellationToken::new(),
    )
    .await;
    assert!(diag.ok, "{diag:?}");
    assert_eq!(diag.port, None);
    assert_eq!(diag.port_listeners.port, None);
    let rows = &diag.port_listeners.listeners;
    for listener in [&first, &second] {
        let port = listener.local_addr().unwrap().port();
        assert_eq!(rows.iter().filter(|row| row.port == port).count(), 1);
    }
    assert!(
        rows.iter()
            .all(|row| row.pid == pid && row.address == "127.0.0.1")
    );
    let encoded = serde_json::to_value(&diag).unwrap();
    assert!(encoded.get("port").unwrap().is_null());
    let old_shape: PortListenersDiagnosis<u16> = serde_json::from_value(serde_json::json!({
        "ok": true, "port": 80, "excluded": null, "excluded_ranges": null,
        "port_listeners": {"port":80,"available":true,"listeners":[]},
        "server": serde_json::to_value(server_identity()).unwrap(), "error_code":null,"hint":null
    }))
    .unwrap();
    assert_eq!(old_shape.port, 80);
}

#[tokio::test]
async fn diagnoses_real_local_tcp_listener_with_current_pid() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    let port = listener.local_addr().unwrap().port();
    let self_pid = std::process::id();

    let diag = diagnose_port_listeners(port, true, CancellationToken::new()).await;
    drop(listener);

    assert!(diag.ok, "expected ok port diagnosis: {diag:?}");
    assert_eq!(diag.port, port);
    assert!(diag.port_listeners.available);
    assert!(diag.excluded.is_some());
    let families = diag
        .excluded_ranges
        .as_ref()
        .expect("expected ipv4 and ipv6 excluded ranges");
    assert_eq!(families.len(), 2);
    assert_eq!(families[0].family, "ipv4");
    assert_eq!(families[1].family, "ipv6");
    assert!(families.iter().all(|f| f.available));
    let hit = diag.port_listeners.listeners.iter().find(|entry| {
        entry.pid == self_pid && entry.protocol == "tcp4" && entry.address == "127.0.0.1"
    });
    assert!(
        hit.is_some(),
        "expected current PID {self_pid} in listeners: {:?}",
        diag.port_listeners.listeners
    );
    assert!(hit.unwrap().process_name.is_some());
}

#[tokio::test]
async fn diagnoses_real_file_locks_for_open_and_missing_files() {
    use std::fs::OpenOptions;
    use std::io::Write;

    let directory_path =
        std::env::temp_dir().join(format!("agyrs-diag-lock-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory_path).unwrap();
    let path = directory_path.join("locked.tmp");
    let mut file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .expect("create temp file");
    file.write_all(b"lock-check").unwrap();
    file.flush().unwrap();

    let diag = diagnose_file_locks(&path, CancellationToken::new()).await;
    let directory = diagnose_path_locks(&directory_path, Some(1), CancellationToken::new()).await;
    drop(file);
    let _ = std::fs::remove_dir_all(&directory_path);

    assert!(diag.ok, "expected ok file lock diagnosis: {diag:?}");
    assert!(diag.error_code.is_none());
    assert!(diag.total.is_some());
    assert!(diag.owners.is_some());
    assert!(directory.ok, "directory scan failed: {directory:?}");
    let scan = directory.scan.as_ref().expect("directory scan coverage");
    assert_eq!(scan.files, 1);
    assert_eq!(scan.max_depth, 1);
    assert!(!directory.truncated.unwrap());
    assert!(
        directory
            .owners
            .as_ref()
            .unwrap()
            .iter()
            .any(|owner| owner.pid == std::process::id())
    );
    let mut old_json = serde_json::to_value(FileLocksDiagnosis::default()).unwrap();
    old_json.as_object_mut().unwrap().remove("scan");
    let old_result: FileLocksDiagnosis = serde_json::from_value(old_json).unwrap();
    assert!(old_result.scan.is_none());

    let missing =
        std::env::temp_dir().join(format!("agyrs-diag-missing-{}.tmp", uuid::Uuid::new_v4()));
    let missing_diag = diagnose_file_locks(&missing, CancellationToken::new()).await;
    assert!(!missing_diag.ok);
    assert_eq!(
        missing_diag.error_code,
        Some(ErrorCode::FileLockQueryFailed)
    );
    assert!(missing_diag.hint.is_some());
}

#[tokio::test]
async fn honors_pre_cancelled_tokens_for_port_and_file_lock_checks() {
    let cancel = CancellationToken::new();
    cancel.cancel();

    let port_diag = diagnose_port_listeners(80, true, cancel.clone()).await;
    assert!(!port_diag.ok);
    assert_eq!(port_diag.error_code, Some(ErrorCode::Cancelled));

    let file_diag = diagnose_file_locks(Path::new(r"C:\Windows\win.ini"), cancel).await;
    assert!(!file_diag.ok);
    assert_eq!(file_diag.error_code, Some(ErrorCode::Cancelled));
}

#[test]
fn host_error_hint_covers_pwsh_detection_timeout_and_host_codes() {
    for code in [
        ErrorCode::InvalidCwd,
        ErrorCode::BashDetectionTimeout,
        ErrorCode::BashNotFound,
        ErrorCode::BashProbeFailed,
        ErrorCode::PwshNotFound,
        ErrorCode::PwshDetectionTimeout,
        ErrorCode::PwshProbeFailed,
        ErrorCode::ProgramNotFound,
        ErrorCode::FileLockQueryFailed,
    ] {
        assert!(
            host_error_hint(code).is_some_and(|h| !h.is_empty()),
            "expected non-empty host_error_hint for {code:?}"
        );
    }
    let pwsh_to = host_error_hint(ErrorCode::PwshDetectionTimeout).unwrap();
    assert!(pwsh_to.contains("PowerShell 7") && pwsh_to.contains("timed out"));
    assert_eq!(host_error_hint(ErrorCode::Cancelled), None);
}
