use super::*;
use crate::tests::TestDir;

#[test]
fn node_uses_one_literal_relative_test_and_fixed_permissions() {
    let file = "checks/one.test.mjs";
    validate_test(file).unwrap();
    assert_eq!(
        argv(file),
        [
            "--permission",
            "--allow-fs-read=.",
            "--test",
            "--test-isolation=none",
            "--test-reporter=tap",
            "--test-reporter-destination=stderr",
            "--",
            file,
        ]
    );
    for invalid in [
        "/t.mjs",
        "../t.mjs",
        "a/./t.mjs",
        "a//t.mjs",
        r"a\t.mjs",
        "x.mjs --watch",
        "test.js",
        "--eval.mjs",
        "*.mjs",
        "a:t.mjs",
        "nul.mjs",
        ".env.mjs",
    ] {
        assert!(validate_test(invalid).is_err(), "{invalid}");
    }
    validate_test(&format!("{}.mjs", "a".repeat(236))).unwrap();
    assert!(
        validate_test(&format!("{}.mjs", "a".repeat(237)))
            .unwrap_err()
            .contains("240 bytes")
    );
    for invalid in ["my test.mjs", "测试/check.mjs"] {
        assert!(validate_test(invalid).unwrap_err().contains("ASCII"));
    }
}

#[test]
fn path_search_rejects_implicit_directories_and_device_names() {
    for path in [
        "",
        ".",
        "bin",
        r"C:bin",
        r"\bin",
        r"\\server\share",
        r"\\.\pipe\name",
        r"C:\bin\..\other",
        r"C:\NUL",
        r"C:\tools:ads",
    ] {
        assert!(!local_directory(Path::new(path)), "{path}");
    }
    assert!(local_directory(Path::new(r"C:\Program Files\nodejs")));
}

#[test]
fn pin_rejects_workspace_copy_and_hard_links_and_blocks_replacement() {
    let fixtures = TestDir::new("preverify-executables");
    let project = fixtures.path().join("project");
    let copy = fixtures.path().join("copy");
    let tools = fixtures.path().join("tools");
    for dir in [&project, &copy, &tools] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("node.exe"), b"fixture").unwrap();
    }
    let resolve = |path: &OsStr| pin_from_path(&project, Some(&copy), "node.exe", path);
    for untrusted in [&project, &copy] {
        let path = env::join_paths([untrusted, &tools]).unwrap();
        assert!(resolve(&path).is_err());
    }

    let exe = tools.join("node.exe");
    let pin = resolve(tools.as_os_str()).unwrap();
    let stamp = pin.tool().to_owned();
    assert!(stamp.contains("node.exe|"));
    assert!(fs::write(&exe, b"replacement").is_err());
    assert!(fs::rename(&exe, tools.join("renamed.exe")).is_err());
    let command = pin.command(&copy, Vec::new(), false).unwrap();
    assert_eq!(
        command.executable,
        agyrs_core::paths::canonicalize_best_effort(&exe)
    );
    assert_eq!(command.cwd, copy);
    assert!(command.use_job && !command.has_stdin && !command.merge_stderr);
    assert_eq!(command.env.len(), 1);
    assert_eq!(command.env[0].0, "SystemRoot");

    drop(pin);
    fs::write(&exe, b"replacement").unwrap();
    assert_ne!(resolve(tools.as_os_str()).unwrap().tool(), stamp);
    fs::hard_link(&exe, project.join("alias.exe")).unwrap();
    assert!(resolve(tools.as_os_str()).is_err());
    for name in ["gofmt.exe", "rustfmt.exe"] {
        let image = tools.join(name);
        fs::write(&image, b"formatter").unwrap();
        assert!(pin_from_path(&project, Some(&copy), name, tools.as_os_str()).is_ok());
        fs::hard_link(&image, project.join(name)).unwrap();
        assert!(pin_from_path(&project, Some(&copy), name, tools.as_os_str()).is_err());
    }
}

#[tokio::test]
async fn output_limit_requires_eof_and_preserves_raw_bytes() {
    let (tx, mut rx) = oneshot::channel();
    let exact = Capture::new(2, tx);
    assert!(exact.append(b"\0\xff"));
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    exact.on_eof();
    assert_eq!(rx.await.unwrap().unwrap(), b"\0\xff");
    let (tx, rx) = oneshot::channel();
    let overflow = Capture::new(2, tx);
    assert!(overflow.append(b"ab"));
    assert!(!overflow.append(b"c"));
    overflow.on_eof();
    assert_eq!(rx.await.unwrap().unwrap_err(), "output_limit");
    let (tx, rx) = oneshot::channel();
    let lost = Capture::new(2, tx);
    assert!(lost.append(b"a"));
    lost.on_interrupted();
    assert_eq!(
        rx.await.unwrap().unwrap_err(),
        "Incomplete preverification output."
    );
}

#[test]
fn managed_formatter_drains_large_pipes_with_one_blocking_worker() {
    let root = env::var("SystemRoot").unwrap();
    let command = SpawnSpec {
        executable: PathBuf::from(&root).join("System32").join("findstr.exe"),
        args: vec!["needle".into()],
        cwd: env::temp_dir(),
        env: vec![("SystemRoot".into(), root)],
        has_stdin: true,
        merge_stderr: false,
        use_job: true,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let input = b"needle\r\n".repeat(32_768);
        let cancel = CancellationToken::new();
        let child = command.spawn_managed().unwrap();
        let (code, stdout, stderr) = collect(child, Some(&input), 10_000, &cancel).await.unwrap();
        assert_eq!(code, 0);
        assert_eq!(stdout.len(), input.len());
        assert!(stdout == input);
        assert!(stderr.is_empty());
    });
}

#[tokio::test]
async fn cancelled_run_never_attempts_path_resolution() {
    let token = CancellationToken::new();
    token.cancel();
    let missing = Path::new("missing");
    let result = run(missing, missing, "one.mjs", 1_000, Some(&token)).await;
    assert!(matches!(result, Err(reason) if reason == "cancelled"));
}
