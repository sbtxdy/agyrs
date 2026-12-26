use super::*;

fn snapshot_with(cwd: &Path, pairs: &[(&str, &str)]) -> EnvSnapshot {
    let mut vars = HashMap::new();
    for (k, v) in pairs {
        vars.insert(k.to_ascii_uppercase(), (*v).to_string());
    }
    EnvSnapshot {
        cwd: cwd.to_path_buf(),
        vars,
    }
}

#[test]
fn recognizes_windowsapps_directories_and_wsl_shims() {
    assert!(is_windowsapps_dir(Path::new(
        r"C:\Users\demo\AppData\Local\Microsoft\WindowsApps"
    )));
    assert!(is_windowsapps_dir(Path::new(
        r"C:/Users/demo/AppData/Local/Microsoft/WindowsApps/"
    )));
    assert!(is_windowsapps_dir(Path::new(
        r#""C:\Users\demo\AppData\Local\Microsoft\WindowsApps""#
    )));
    assert!(is_windowsapps_dir(Path::new(
        r"C:\Users\demo\AppData\Local\Microsoft\WindowsApps\python.exe"
    )));
    assert!(!is_windowsapps_dir(Path::new(
        r"C:\Users\demo\AppData\Local\Microsoft\WindowsAppsBackup"
    )));
    assert!(!is_windowsapps_dir(Path::new(r"C:\Python312")));

    assert!(is_wsl_bash_path(Path::new(r"C:\Windows\System32\bash.exe")));
    assert!(is_wsl_bash_path(Path::new(
        r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\MicrosoftCorporationII.WindowsSubsystemForLinux_2.0_x64__8wekyb3d8bbwe\bash.exe"
    )));
    assert!(!is_wsl_bash_path(Path::new(
        r"C:\Program Files\Git\usr\bin\bash.exe"
    )));
}

#[test]
fn find_in_path_handles_quotes_pathext_and_deduplication() {
    let root = std::env::temp_dir().join(format!("agyrs-find-path-{}", uuid::Uuid::new_v4()));
    let dir_a = root.join("quoted dir");
    let dir_b = root.join("second");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_a.join("demo"), b"").unwrap();
    std::fs::write(dir_a.join("demo.exe"), b"exe").unwrap();
    std::fs::write(dir_b.join("helper.cmd"), b"cmd").unwrap();

    let path_env = format!(
        "\"{}\";{};{}",
        dir_a.display(),
        dir_a.display(),
        dir_b.display()
    );
    let demos = find_in_path("demo", &path_env, ".COM;.EXE;.BAT;.CMD");
    assert!(demos.len() >= 2);
    assert!(
        demos[0]
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("demo.exe")
    );

    let helpers = find_in_path("helper", &path_env, ".COM;.EXE;.BAT;.CMD");
    assert_eq!(helpers.len(), 1);
    assert!(
        helpers[0]
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with("helper.cmd")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_bash_respects_priority_companion_dirs_and_scoop() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-bash-{}", uuid::Uuid::new_v4()));
    let git_usr = root
        .join("ProgramFiles")
        .join("Git")
        .join("usr")
        .join("bin");
    let git_bin = root.join("ProgramFiles").join("Git").join("bin");
    let git_ucrt = root
        .join("ProgramFiles")
        .join("Git")
        .join("ucrt64")
        .join("bin");
    let scoop_usr = root
        .join("Scoop")
        .join("apps")
        .join("git")
        .join("current")
        .join("usr")
        .join("bin");
    std::fs::create_dir_all(&git_usr).unwrap();
    std::fs::create_dir_all(&git_bin).unwrap();
    std::fs::create_dir_all(&git_ucrt).unwrap();
    std::fs::create_dir_all(&scoop_usr).unwrap();
    std::fs::write(
        root.join("ProgramFiles").join("Git").join("git-bash.exe"),
        b"",
    )
    .unwrap();
    std::fs::write(git_usr.join("bash.exe"), b"usr").unwrap();
    std::fs::write(git_bin.join("bash.exe"), b"bin").unwrap();
    std::fs::write(scoop_usr.join("bash.exe"), b"scoop").unwrap();

    // Standard Git for Windows prefers usr\bin\bash.exe over bin\bash.exe and discovers ucrt64\bin.
    let pf = root.join("ProgramFiles").to_string_lossy().into_owned();
    let snap = snapshot_with(&root, &[("ProgramFiles", &pf), ("SystemDrive", "Z:")]);
    let found = detect_bash_with_snapshot(
        &snap,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found.path, git_usr.join("bash.exe"));
    assert!(found.is_git_install);
    assert_eq!(
        found.companion_dirs,
        vec![git_usr.clone(), git_ucrt.clone()]
    );

    // Explicit quoted AGYRS_SHELL_BASH overrides standard installs.
    let quoted_override = format!(" \"{}\" ", scoop_usr.join("bash.exe").display());
    let snap_override = snapshot_with(
        &root,
        &[
            ("AGYRS_SHELL_BASH", &quoted_override),
            ("ProgramFiles", &pf),
            ("SystemDrive", "Z:"),
        ],
    );
    let found_override = detect_bash_with_snapshot(
        &snap_override,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_override.path, scoop_usr.join("bash.exe"));
    assert!(found_override.env_valid);

    // Missing AGYRS_SHELL_BASH pointing to a directory sets env_directory and falls back to Scoop.
    let scoop_root = root.join("Scoop").to_string_lossy().into_owned();
    let snap_scoop = snapshot_with(
        &root,
        &[
            ("AGYRS_SHELL_BASH", &root.to_string_lossy()),
            ("SCOOP", &scoop_root),
            ("SystemDrive", "Z:"),
        ],
    );
    let found_scoop = detect_bash_with_snapshot(
        &snap_scoop,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_scoop.path, scoop_usr.join("bash.exe"));
    assert!(found_scoop.env_directory);
    assert!(!found_scoop.env_valid);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_python_skips_windowsapps_stub_and_finds_real_install() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-py-{}", uuid::Uuid::new_v4()));
    let store = root.join("Microsoft").join("WindowsApps");
    let real = root.join("Python312");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(store.join("python.exe"), b"stub").unwrap();
    std::fs::write(real.join("python.exe"), b"real-python").unwrap();

    let only_store = snapshot_with(&root, &[("PATH", &store.to_string_lossy())]);
    let err = detect_native_with_snapshot(
        RuntimeKind::Python,
        &only_store,
        true,
        Duration::from_secs(2),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::PythonNotFound);

    let both = format!("\"{}\";{}", store.display(), real.display());
    let snap = snapshot_with(&root, &[("PATH", &both)]);
    let found = detect_native_with_snapshot(
        RuntimeKind::Python,
        &snap,
        true,
        Duration::from_secs(2),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found, real.join("python.exe"));

    // PowerShell 7 lookup and cache invalidation smoke check
    std::fs::write(real.join("pwsh.exe"), b"pwsh").unwrap();
    let pwsh = detect_native_with_snapshot(
        RuntimeKind::Pwsh,
        &snap,
        true,
        Duration::from_secs(2),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(pwsh, real.join("pwsh.exe"));
    invalidate_runtime_path(RuntimeKind::Pwsh);
    invalidate_runtime_path(RuntimeKind::Python);
    invalidate_runtime_path(RuntimeKind::Bash);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_bash_infers_install_root_from_subsequent_git_on_path() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-git-{}", uuid::Uuid::new_v4()));
    let git_only = root.join("git-only").join("cmd");
    let git_full_cmd = root.join("git-full").join("cmd");
    let git_full_bin = root.join("git-full").join("bin");
    std::fs::create_dir_all(&git_only).unwrap();
    std::fs::create_dir_all(&git_full_cmd).unwrap();
    std::fs::create_dir_all(&git_full_bin).unwrap();
    std::fs::write(git_only.join("git.exe"), b"").unwrap();
    std::fs::write(git_full_cmd.join("git.exe"), b"").unwrap();
    std::fs::write(git_full_bin.join("bash.exe"), b"").unwrap();

    let path_env = format!("{};{}", git_only.display(), git_full_cmd.display());
    let snap = snapshot_with(
        &root,
        &[
            ("PATH", &path_env),
            ("PATHEXT", ".EXE"),
            ("SystemDrive", "Z:"),
        ],
    );
    let found = detect_bash_with_snapshot(
        &snap,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found.path, git_full_bin.join("bash.exe"));
    assert_eq!(found.git_path, Some(git_only.join("git.exe")));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn env_snapshot_merges_mixed_case_path_variants() {
    let snap = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("PATH".to_string(), r"C:\First".to_string()),
            ("Path".to_string(), r"C:\Second".to_string()),
        ],
    );
    assert_eq!(snap.get("PATH"), Some(r"C:\First;C:\Second"));
}

#[test]
fn env_snapshot_appends_missing_registry_paths_without_reordering() {
    let mut snap = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![(
            "PATH".to_string(),
            r"C:\First;C:\Windows\System32".to_string(),
        )],
    );
    let before_bash_key = snap.bash_cache_key();
    let before_native_key = snap.native_cache_key();

    snap.append_registry_paths(&RegistryPathSnapshot {
        system_path: Some(r"c:\windows\system32\;C:\Program Files\LLVM\bin".to_string()),
        user_path: Some(r"C:\Program Files\LLVM\bin;C:\Users\dev\.local\bin".to_string()),
    });

    assert_eq!(
        snap.get("PATH"),
        Some(r"C:\First;C:\Windows\System32;C:\Program Files\LLVM\bin;C:\Users\dev\.local\bin")
    );
    assert_ne!(snap.bash_cache_key(), before_bash_key);
    assert_ne!(snap.native_cache_key(), before_native_key);

    let mut empty_snap = EnvSnapshot::from_pairs(PathBuf::from(r"C:\work"), Vec::new());
    empty_snap.append_registry_paths(&RegistryPathSnapshot {
        system_path: Some(r"C:\Windows\System32".to_string()),
        user_path: Some(r"C:\Users\dev\bin".to_string()),
    });
    assert_eq!(
        empty_snap.get("PATH"),
        Some(r"C:\Windows\System32;C:\Users\dev\bin")
    );
}

#[tokio::test]
async fn detect_bash_includes_companion_dirs_for_non_msys_layouts() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-niubash-{}", uuid::Uuid::new_v4()));
    let flat_dir = root.join("niubash");
    let bin_root = root.join("custom");
    let bin_dir = bin_root.join("bin");
    let sibling_usr_bin = bin_root.join("usr").join("bin");
    std::fs::create_dir_all(&flat_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&sibling_usr_bin).unwrap();
    let flat_exe = flat_dir.join("rubash.exe");
    let bin_exe = bin_dir.join("bash.exe");
    std::fs::write(&flat_exe, b"").unwrap();
    std::fs::write(&bin_exe, b"").unwrap();

    // Flat portable layout (e.g. Niubash rubash.exe): includes executable parent dir.
    let snap_flat = snapshot_with(
        &root,
        &[
            ("AGYRS_SHELL_BASH", &flat_exe.to_string_lossy()),
            ("SystemDrive", "Z:"),
        ],
    );
    let found_flat = detect_bash_with_snapshot(
        &snap_flat,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_flat.path, flat_exe);
    assert_eq!(found_flat.companion_dirs, vec![flat_dir.clone()]);

    // Non-MSYS `bin/bash.exe` with sibling `usr/bin`: includes both verified directories.
    let snap_bin = snapshot_with(
        &root,
        &[
            ("AGYRS_SHELL_BASH", &bin_exe.to_string_lossy()),
            ("SystemDrive", "Z:"),
        ],
    );
    let found_bin = detect_bash_with_snapshot(
        &snap_bin,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_bin.path, bin_exe);
    assert_eq!(found_bin.companion_dirs, vec![bin_dir, sibling_usr_bin]);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_bash_prefers_git_owning_subsystem_over_compat_shim() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-subsys-{}", uuid::Uuid::new_v4()));

    // Git for Windows v2.56+ layout: ucrt64\bin owns git.exe while mingw64\bin only holds a compat shim.
    let modern_git = root.join("Modern").join("Git");
    let modern_usr = modern_git.join("usr").join("bin");
    let modern_ucrt = modern_git.join("ucrt64").join("bin");
    let modern_mingw = modern_git.join("mingw64").join("bin");
    std::fs::create_dir_all(&modern_usr).unwrap();
    std::fs::create_dir_all(&modern_ucrt).unwrap();
    std::fs::create_dir_all(&modern_mingw).unwrap();
    std::fs::write(modern_git.join("git-bash.exe"), b"").unwrap();
    std::fs::write(modern_usr.join("bash.exe"), b"bash").unwrap();
    std::fs::write(modern_ucrt.join("git.exe"), b"git").unwrap();
    std::fs::write(modern_mingw.join("git-credential-manager.exe"), b"shim").unwrap();

    let modern_pf = root.join("Modern").to_string_lossy().into_owned();
    let snap_modern = snapshot_with(
        &root,
        &[("ProgramFiles", &modern_pf), ("SystemDrive", "Z:")],
    );
    let found_modern = detect_bash_with_snapshot(
        &snap_modern,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert!(found_modern.is_git_install);
    assert_eq!(
        found_modern.companion_dirs,
        vec![modern_usr, modern_ucrt, modern_mingw]
    );

    // If both subsystems ship git.exe, prefer native tools for PATH and MSYSTEM.
    let modern_arm = modern_git.join("clangarm64").join("bin");
    std::fs::create_dir_all(&modern_arm).unwrap();
    std::fs::write(modern_arm.join("git.exe"), b"git").unwrap();
    let dual = detect_bash_with_snapshot(
        &snap_modern,
        true,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    let native = if cfg!(target_arch = "aarch64") {
        "clangarm64"
    } else {
        "ucrt64"
    };
    assert_eq!(dual.companion_dirs[1], modern_git.join(native).join("bin"));

    // Legacy Git for Windows layout where mingw64\bin owns git.exe even if an empty ucrt64\bin exists.
    let legacy_git = root.join("Legacy").join("Git");
    let legacy_usr = legacy_git.join("usr").join("bin");
    let legacy_ucrt = legacy_git.join("ucrt64").join("bin");
    let legacy_mingw = legacy_git.join("mingw64").join("bin");
    std::fs::create_dir_all(&legacy_usr).unwrap();
    std::fs::create_dir_all(&legacy_ucrt).unwrap();
    std::fs::create_dir_all(&legacy_mingw).unwrap();
    std::fs::write(legacy_git.join("git-bash.exe"), b"").unwrap();
    std::fs::write(legacy_usr.join("bash.exe"), b"bash").unwrap();
    std::fs::write(legacy_mingw.join("git.exe"), b"git").unwrap();

    let legacy_pf = root.join("Legacy").to_string_lossy().into_owned();
    let snap_legacy = snapshot_with(
        &root,
        &[("ProgramFiles", &legacy_pf), ("SystemDrive", "Z:")],
    );
    let found_legacy = detect_bash_with_snapshot(
        &snap_legacy,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert!(found_legacy.is_git_install);
    assert_eq!(
        found_legacy.companion_dirs,
        vec![legacy_usr, legacy_mingw, legacy_ucrt]
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn probe_candidates_isolates_slow_local_dir_records_skipped_and_finds_later_hit() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = std::env::temp_dir().join(format!("agyrs-slow-local-{}", uuid::Uuid::new_v4()));
    let good_dir = root.join("Python312");
    std::fs::create_dir_all(&good_dir).unwrap();
    let good_py = good_dir.join("python.exe");
    std::fs::write(&good_py, b"real-python").unwrap();

    let slow_dir = PathBuf::from(r"Z:\offline-tools");
    let slow_exe = slow_dir.join("python.exe");
    let slow_com = slow_dir.join("python.com");
    let slow_later = slow_dir.join("python3.exe");
    assert!(!is_network_path(&slow_exe.to_string_lossy()));

    let slow_calls = Arc::new(AtomicUsize::new(0));
    let later_calls = Arc::new(AtomicUsize::new(0));
    let slow_dir_key = parent_dir_key(&slow_exe);
    let slow_key_for_cb = slow_dir_key.clone();
    let slow_later_for_cb = slow_later.clone();
    let calls_for_cb = Arc::clone(&slow_calls);
    let later_for_cb = Arc::clone(&later_calls);
    let stat_fn = move |p: &Path| {
        if p == slow_later_for_cb {
            later_for_cb.fetch_add(1, Ordering::SeqCst);
        }
        if parent_dir_key(p) == slow_key_for_cb {
            calls_for_cb.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
        }
        stat_local_sync(p)
    };

    let mut skipped_dirs = HashSet::new();
    let candidates = vec![slow_exe, slow_com, good_py.clone()];
    let results = probe_ordered_with(
        &candidates,
        Instant::now() + Duration::from_millis(1_500),
        &CancellationToken::new(),
        &mut skipped_dirs,
        Some(1),
        stat_fn.clone(),
    )
    .await
    .unwrap();

    assert_eq!(results.len(), 3);
    assert!(matches!(results[0], ProbeResult::Unchecked));
    assert!(matches!(results[1], ProbeResult::Unchecked));
    assert!(matches!(results[2], ProbeResult::Present(info) if info.is_file && info.len > 0));
    assert!(skipped_dirs.contains(&slow_dir_key));
    assert!(slow_calls.load(Ordering::SeqCst) >= 1);

    // Subsequent probe targeting the already-skipped local directory must bypass stat immediately.
    let second = probe_ordered_with(
        &[slow_later, good_py],
        Instant::now() + Duration::from_millis(1_500),
        &CancellationToken::new(),
        &mut skipped_dirs,
        Some(1),
        stat_fn,
    )
    .await
    .unwrap();
    assert_eq!(second.len(), 2);
    assert!(matches!(second[0], ProbeResult::Unchecked));
    assert!(matches!(second[1], ProbeResult::Present(info) if info.is_file && info.len > 0));
    assert_eq!(later_calls.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_bash_upgrades_scoop_shim_on_path_to_real_git_install() {
    let root =
        std::env::temp_dir().join(format!("agyrs-detect-scoop-shim-{}", uuid::Uuid::new_v4()));
    let scoop_root = root.join("Scoop");
    let scoop_shims = scoop_root.join("shims");
    let scoop_git = scoop_root.join("apps").join("git").join("current");
    let scoop_usr = scoop_git.join("usr").join("bin");
    let scoop_ucrt = scoop_git.join("ucrt64").join("bin");
    std::fs::create_dir_all(&scoop_shims).unwrap();
    std::fs::create_dir_all(&scoop_usr).unwrap();
    std::fs::create_dir_all(&scoop_ucrt).unwrap();
    std::fs::write(scoop_shims.join("bash.exe"), b"shim").unwrap();
    std::fs::write(scoop_git.join("git-bash.exe"), b"").unwrap();
    std::fs::write(scoop_usr.join("bash.exe"), b"real-usr").unwrap();
    std::fs::write(scoop_ucrt.join("git.exe"), b"git").unwrap();

    // Pure Scoop install: PATH has `scoop\shims\bash.exe`, upgraded to `apps\git\current\usr\bin\bash.exe`.
    let shims_str = scoop_shims.to_string_lossy().into_owned();
    let scoop_str = scoop_root.to_string_lossy().into_owned();
    let snap = snapshot_with(
        &root,
        &[
            ("PATH", &shims_str),
            ("SCOOP", &scoop_str),
            ("SystemDrive", "Z:"),
        ],
    );
    let found = detect_bash_with_snapshot(
        &snap,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found.path, scoop_usr.join("bash.exe"));
    assert!(found.is_git_install);
    assert_eq!(
        found.companion_dirs,
        vec![scoop_usr.clone(), scoop_ucrt.clone()]
    );

    // Even without SCOOP env var, `...\shims\bash.exe` on PATH upgrades via sibling `apps\git\current`.
    let snap_path_only = snapshot_with(&root, &[("PATH", &shims_str), ("SystemDrive", "Z:")]);
    let found_path_only = detect_bash_with_snapshot(
        &snap_path_only,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_path_only.path, scoop_usr.join("bash.exe"));
    assert!(found_path_only.is_git_install);
    assert_eq!(
        found_path_only.companion_dirs,
        vec![scoop_usr.clone(), scoop_ucrt.clone()]
    );

    // With force_refresh = true, the real Scoop install still wins while PATH (bash) stays visible in candidates.
    let found_refresh = detect_bash_with_snapshot(
        &snap,
        true,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_refresh.path, scoop_usr.join("bash.exe"));
    assert!(found_refresh.is_git_install);
    let shim_exe = scoop_shims.join("bash.exe");
    assert!(
        found_refresh
            .candidates
            .iter()
            .any(|c| c.label == "PATH (bash)" && c.resolved.as_deref() == Some(shim_exe.as_path()))
    );

    // A non-Scoop `shims\bash.exe` on PATH must NOT be preempted by a separate `%USERPROFILE%\scoop` install.
    let other_shims = root.join("third_party").join("shims");
    std::fs::create_dir_all(&other_shims).unwrap();
    let other_shim_bash = other_shims.join("bash.exe");
    std::fs::write(&other_shim_bash, b"third-party-shim").unwrap();
    let snap_third_party = snapshot_with(
        &root,
        &[
            ("PATH", &other_shims.to_string_lossy()),
            ("SCOOP", &scoop_str),
            ("USERPROFILE", &root.to_string_lossy()),
            ("SystemDrive", "Z:"),
        ],
    );
    let found_third_party = detect_bash_with_snapshot(
        &snap_third_party,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(found_third_party.path, other_shim_bash);
    assert_eq!(found_third_party.source.as_deref(), Some("PATH (bash)"));

    // When no `apps\git\current` exists, a standalone `shims\bash.exe` still serves as fallback.
    std::fs::remove_dir_all(scoop_root.join("apps")).unwrap();
    let fallback = detect_bash_with_snapshot(
        &snap_path_only,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(fallback.path, scoop_shims.join("bash.exe"));
    assert!(!fallback.is_git_install);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn env_snapshot_from_pairs_merges_three_path_variants_and_skips_empty_segments() {
    let three_variants = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("path".to_string(), r"C:\A".to_string()),
            ("Path".to_string(), r"C:\B".to_string()),
            ("PATH".to_string(), r"C:\C".to_string()),
        ],
    );
    assert_eq!(three_variants.get("PATH"), Some(r"C:\A;C:\B;C:\C"));

    let empty_first = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("path".to_string(), String::new()),
            ("PATH".to_string(), r"C:\Second".to_string()),
        ],
    );
    assert_eq!(empty_first.get("PATH"), Some(r"C:\Second"));

    let empty_second = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("PATH".to_string(), r"C:\First".to_string()),
            ("Path".to_string(), String::new()),
        ],
    );
    assert_eq!(empty_second.get("PATH"), Some(r"C:\First"));

    let empty_middle = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("PATH".to_string(), r"C:\First".to_string()),
            ("Path".to_string(), String::new()),
            ("path".to_string(), r"C:\Third".to_string()),
        ],
    );
    assert_eq!(empty_middle.get("PATH"), Some(r"C:\First;C:\Third"));

    let all_empty = EnvSnapshot::from_pairs(
        PathBuf::from(r"C:\work"),
        vec![
            ("path".to_string(), String::new()),
            ("Path".to_string(), String::new()),
        ],
    );
    assert_eq!(all_empty.get("PATH"), Some(""));
}

#[tokio::test]
async fn detect_python_windowsapps_only_returns_timeout_when_budget_expired() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-py-to-{}", uuid::Uuid::new_v4()));
    let store = root.join("Microsoft").join("WindowsApps");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("python.exe"), b"stub").unwrap();

    let only_store = snapshot_with(&root, &[("PATH", &store.to_string_lossy())]);
    let err = detect_native_with_snapshot(
        RuntimeKind::Python,
        &only_store,
        true,
        Duration::ZERO,
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            DetectError::Timeout {
                kind: RuntimeKind::Python,
                ..
            }
        ),
        "expected Python Timeout when WindowsApps alias budget expired, got: {err:?}"
    );
    assert_eq!(err.error_code(), ErrorCode::PythonDetectionTimeout);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn detect_bash_force_refresh_candidate_scan_and_network_cache_policy() {
    let root = std::env::temp_dir().join(format!("agyrs-detect-cache-{}", uuid::Uuid::new_v4()));
    let override_dir = root.join("Override");
    let pf_git_usr = root
        .join("ProgramFiles")
        .join("Git")
        .join("usr")
        .join("bin");
    let path_bin = root.join("PathBin");
    std::fs::create_dir_all(&override_dir).unwrap();
    std::fs::create_dir_all(&pf_git_usr).unwrap();
    std::fs::create_dir_all(&path_bin).unwrap();
    let override_bash = override_dir.join("bash.exe");
    let pf_bash = pf_git_usr.join("bash.exe");
    let path_bash = path_bin.join("bash.exe");
    std::fs::write(&override_bash, b"override").unwrap();
    std::fs::write(&pf_bash, b"pf").unwrap();
    std::fs::write(&path_bash, b"path").unwrap();

    let override_str = override_bash.to_string_lossy().into_owned();
    let pf_str = root.join("ProgramFiles").to_string_lossy().into_owned();
    let path_str = path_bin.to_string_lossy().into_owned();
    let snap = snapshot_with(
        &root,
        &[
            ("AGYRS_SHELL_BASH", &override_str),
            ("ProgramFiles", &pf_str),
            ("PATH", &path_str),
            ("SystemDrive", "Z:"),
        ],
    );

    // 1. force_refresh = false short-circuits after Step 1 hit; force_refresh = true enumerates all tiers.
    let fast = detect_bash_with_snapshot(
        &snap,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(fast.path, override_bash);
    assert_eq!(fast.candidates.len(), 1);
    assert_eq!(fast.candidates[0].label, "AGYRS_SHELL_BASH env");

    let full = detect_bash_with_snapshot(
        &snap,
        true,
        Duration::from_secs(3),
        CancellationToken::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(full.path, override_bash);
    assert!(full.candidates.len() > fast.candidates.len());
    assert!(
        full.candidates
            .iter()
            .any(|c| c.resolved.as_deref() == Some(pf_bash.as_path()))
    );
    assert!(
        full.candidates
            .iter()
            .any(|c| c.label == "PATH (bash)" && c.resolved.as_deref() == Some(path_bash.as_path()))
    );

    // 2. Local paths (including `\\?\C:\...`) reuse a fresh cache entry without re-probing until force_refresh.
    let local_cache: RuntimeCache<BashDetection> = RuntimeCache::new();
    let only_env_snap = snapshot_with(
        &root,
        &[("AGYRS_SHELL_BASH", &override_str), ("SystemDrive", "Z:")],
    );
    let initial = bash::detect_bash_with_cache(
        &only_env_snap,
        false,
        Duration::from_secs(3),
        CancellationToken::new(),
        Some(&local_cache),
    )
    .await
    .unwrap();
    assert_eq!(initial.path, override_bash);

    std::fs::remove_file(&override_bash).unwrap();
    let from_cache = bash::detect_bash_with_cache(
        &only_env_snap,
        false,
        Duration::ZERO,
        CancellationToken::new(),
        Some(&local_cache),
    )
    .await
    .unwrap();
    assert_eq!(from_cache.path, override_bash);

    let refreshed_err = bash::detect_bash_with_cache(
        &only_env_snap,
        true,
        Duration::from_secs(3),
        CancellationToken::new(),
        Some(&local_cache),
    )
    .await
    .unwrap_err();
    assert_eq!(refreshed_err.error_code(), ErrorCode::BashNotFound);

    // 3. Extended local `\\?\` path is treated as local and fast-returned from cache,
    // whereas UNC / `\\?\UNC\` network paths bypass fast-return, re-probe, and evict on failure.
    let empty_snap = snapshot_with(&root, &[("SystemDrive", "Z:")]);
    let cache_key = empty_snap.bash_cache_key();

    let extended_local = BashDetection {
        path: PathBuf::from(r"\\?\C:\FakeGit\usr\bin\bash.exe"),
        companion_dirs: Vec::new(),
        candidates: Vec::new(),
        incomplete: false,
        source: Some("AGYRS_SHELL_BASH env".to_string()),
        git_path: None,
        is_git_install: false,
        env_value: None,
        env_valid: true,
        env_directory: false,
    };
    assert!(!is_network_path(&extended_local.path.to_string_lossy()));
    local_cache.set(cache_key.clone(), extended_local.clone());
    let local_hit = bash::detect_bash_with_cache(
        &empty_snap,
        false,
        Duration::ZERO,
        CancellationToken::new(),
        Some(&local_cache),
    )
    .await
    .unwrap();
    assert_eq!(local_hit.path, extended_local.path);

    for net_path in [
        r"\\server\share\git\usr\bin\bash.exe",
        r"\\?\UNC\server\share\git\usr\bin\bash.exe",
    ] {
        assert!(is_network_path(net_path));
        let net_cache: RuntimeCache<BashDetection> = RuntimeCache::new();
        let net_det = BashDetection {
            path: PathBuf::from(net_path),
            ..extended_local.clone()
        };
        net_cache.set(cache_key.clone(), net_det);
        let res = bash::detect_bash_with_cache(
            &empty_snap,
            false,
            Duration::ZERO,
            CancellationToken::new(),
            Some(&net_cache),
        )
        .await;
        assert!(
            res.is_err(),
            "network cached path {net_path} must re-probe instead of trusting fresh cache"
        );
        assert!(
            net_cache.get(&cache_key).is_none(),
            "failed re-probe must evict stale network cache entry for {net_path}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn configured_bash_prefers_canonical_name_and_falls_back_to_legacy_alias() {
    let make = |canonical: &str| {
        EnvSnapshot::from_pairs(
            PathBuf::new(),
            [
                ("AGYRS_BASH".into(), canonical.into()),
                ("AGYRS_SHELL_BASH".into(), "legacy".into()),
            ],
        )
    };
    let configured = make("canonical");
    assert_eq!(
        configured.bash_override(),
        Some(("AGYRS_BASH", "canonical"))
    );
    let blank = make("");
    assert_eq!(blank.bash_override(), Some(("AGYRS_SHELL_BASH", "legacy")));
    assert_ne!(configured.bash_cache_key(), blank.bash_cache_key());
}

#[tokio::test]
async fn detect_retries_transiently_slow_local_dir_within_remaining_budget() {
    let root =
        std::env::temp_dir().join(format!("agyrs-retry-slow-local-{}", uuid::Uuid::new_v4()));
    let slow_ok_dir = root.join("SlowOkGit").join("usr").join("bin");
    std::fs::create_dir_all(&slow_ok_dir).unwrap();
    let slow_ok_exe = slow_ok_dir.join("bash.exe");
    std::fs::write(&slow_ok_exe, b"real-bash").unwrap();

    let hung_dir = PathBuf::from(r"Z:\offline-hung");
    let hung_exe = hung_dir.join("bash.exe");
    assert!(!is_network_path(&hung_exe.to_string_lossy()));

    let hung_key = parent_dir_key(&hung_exe);
    let slow_ok_key = parent_dir_key(&slow_ok_exe);
    let hung_key_cb = hung_key.clone();
    let slow_ok_key_cb = slow_ok_key.clone();
    let stat_fn = move |p: &Path| {
        let key = parent_dir_key(p);
        if key == hung_key_cb {
            std::thread::sleep(Duration::from_millis(3_000));
            return ProbeResult::Absent;
        }
        if key == slow_ok_key_cb {
            std::thread::sleep(Duration::from_millis(320));
        }
        stat_local_sync(p)
    };

    let total_deadline = Instant::now() + Duration::from_millis(1_500);
    let candidates = vec![hung_exe.clone(), slow_ok_exe.clone()];
    let mut skipped_dirs = HashSet::new();

    let pass1 = probe_ordered_with(
        &candidates,
        total_deadline,
        &CancellationToken::new(),
        &mut skipped_dirs,
        Some(0),
        stat_fn.clone(),
    )
    .await
    .unwrap();
    assert_eq!(pass1.len(), 2);
    assert!(matches!(pass1[0], ProbeResult::Unchecked));
    assert!(matches!(pass1[1], ProbeResult::Unchecked));
    assert!(skipped_dirs.contains(&hung_key));
    assert!(skipped_dirs.contains(&slow_ok_key));

    let pass2_start = Instant::now();
    let (hit, higher_unresolved) = retry_unchecked_candidates_with(
        &candidates,
        0,
        total_deadline,
        &CancellationToken::new(),
        stat_fn.clone(),
    )
    .await
    .unwrap();
    assert_eq!(hit.as_ref(), Some(&slow_ok_exe));
    assert!(
        higher_unresolved,
        "pending 3s hung directory ahead of hit must report higher_priority_unresolved = true"
    );
    assert!(
        pass2_start.elapsed() < Duration::from_millis(900),
        "Pass 2 took {:?}, must not wait for 3s hung directory",
        pass2_start.elapsed()
    );

    let hung_only = retry_unchecked_candidates_with(
        &[hung_exe],
        0,
        Instant::now() + Duration::from_millis(200),
        &CancellationToken::new(),
        stat_fn,
    )
    .await
    .unwrap();
    assert_eq!(hung_only, (None, true));

    let missing_exe = root.join("SlowMissing").join("bash.exe");
    let slow_absent_res = retry_unchecked_candidates_with(
        &[missing_exe],
        0,
        Instant::now() + Duration::from_millis(500),
        &CancellationToken::new(),
        |_p| {
            std::thread::sleep(Duration::from_millis(80));
            ProbeResult::Absent
        },
    )
    .await
    .unwrap();
    assert_eq!(slow_absent_res, (None, false));

    let _ = std::fs::remove_dir_all(&root);
}
