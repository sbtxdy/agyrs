use super::*;
use uuid::Uuid;

#[test]
fn normalizes_windows_cwd_variants() {
    let base = Path::new(r"D:\workspace\project");

    // Bare drive letter
    assert_eq!(
        normalize_windows_cwd("d:", Some(base)).unwrap(),
        PathBuf::from(r"D:\")
    );
    assert_eq!(
        normalize_windows_cwd("  C:  ", Some(base)).unwrap(),
        PathBuf::from(r"C:\")
    );

    // Root-relative against drive root and UNC share root
    assert_eq!(
        normalize_windows_cwd(r"\logs\sub", Some(base)).unwrap(),
        PathBuf::from(r"D:\logs\sub")
    );
    assert_eq!(
        normalize_windows_cwd(r"\logs", Some(Path::new(r"\\server\share\repo\nested"))).unwrap(),
        PathBuf::from(r"\\server\share\logs")
    );

    // `/tmp` and `/tmp/...`
    let expected_tmp = lexical_clean_windows(&std::env::temp_dir().to_string_lossy());
    assert_eq!(
        normalize_windows_cwd("/tmp", Some(base)).unwrap(),
        expected_tmp
    );
    assert_eq!(
        normalize_windows_cwd("/tmp/demo/sub", Some(base)).unwrap(),
        join_relative(&std::env::temp_dir(), "demo/sub")
    );

    // MSYS drive paths
    assert_eq!(
        normalize_windows_cwd("/d/demo-repo/src", Some(base)).unwrap(),
        PathBuf::from(r"D:\demo-repo\src")
    );
    assert_eq!(
        normalize_windows_cwd("/cygdrive/c/Users/dev", Some(base)).unwrap(),
        PathBuf::from(r"C:\Users\dev")
    );
    assert_eq!(
        normalize_windows_cwd("/e", Some(base)).unwrap(),
        PathBuf::from(r"E:\")
    );

    // Relative path with surrounding whitespace when exact spaced dir does not exist
    assert_eq!(
        normalize_windows_cwd("  src/exec  ", Some(base)).unwrap(),
        PathBuf::from(r"D:\workspace\project\src\exec")
    );

    // Rejects NUL byte
    assert!(matches!(
        normalize_windows_cwd("C:\\bad\0dir", Some(base)),
        Err(PreflightError::InvalidCwd { .. })
    ));
}

#[test]
fn rejects_incomplete_unc_path() {
    let base = Path::new(r"D:\workspace\project");
    assert!(matches!(
        normalize_windows_cwd(r"\\server", Some(base)),
        Err(PreflightError::InvalidCwd { .. })
    ));
}

#[tokio::test]
async fn checks_windows_cwd_existence_file_and_cancellation() {
    let dir = std::env::temp_dir().join(format!("gitbash-cwd-check-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("not-a-dir.txt");
    std::fs::write(&file, b"hi").unwrap();

    let cancel = CancellationToken::new();
    assert_eq!(
        check_windows_cwd(&dir, Duration::from_secs(2), cancel.clone())
            .await
            .unwrap(),
        dir
    );

    let file_err = check_windows_cwd(&file, Duration::from_secs(2), cancel.clone())
        .await
        .unwrap_err();
    assert_eq!(file_err.error_code(), ErrorCode::InvalidCwd);

    let missing_err =
        check_windows_cwd(&dir.join("missing"), Duration::from_secs(2), cancel.clone())
            .await
            .unwrap_err();
    assert_eq!(missing_err.error_code(), ErrorCode::InvalidCwd);

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let cancel_err = check_windows_cwd(&dir, Duration::from_secs(2), pre_cancelled)
        .await
        .unwrap_err();
    assert_eq!(cancel_err, PreflightError::Cancelled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn normalizes_non_ascii_msys_and_root_relative_paths_without_utf8_panic() {
    assert_eq!(
        parse_msys_drive_path("/d/项目名"),
        Some(('D', Some("项目名")))
    );
    assert_eq!(
        parse_msys_drive_path("/c/中文目录/测试"),
        Some(('C', Some("中文目录/测试")))
    );
    assert_eq!(
        parse_msys_drive_path("/CYGDRIVE/d/项目名"),
        Some(('D', Some("项目名")))
    );
    assert_eq!(parse_msys_drive_path("/a中文路径"), None);

    assert_eq!(
        normalize_windows_cwd("/d/项目名", None).unwrap(),
        PathBuf::from(r"D:\项目名")
    );
    assert_eq!(
        normalize_windows_cwd("/cygdrive/c/中文目录/测试", None).unwrap(),
        PathBuf::from(r"C:\中文目录\测试")
    );
    assert_eq!(
        normalize_windows_cwd("/a中文路径", Some(Path::new(r"D:\repo"))).unwrap(),
        PathBuf::from(r"D:\a中文路径")
    );
}
