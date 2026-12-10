use super::*;
use std::fs;
use uuid::Uuid;

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agyrs-pathcache-{label}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn caches_local_exe_and_honors_invalidate() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir = make_temp_dir("hit");
    let exe = dir.join("mytool.exe");
    fs::write(&exe, b"MZ-test").expect("write fake exe");

    let path_env = dir.to_string_lossy().into_owned();
    let first = resolve_direct_target_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first, Some(DirectTarget::NativeExe(exe.clone())));

    // Unchanged directory stays cached across repeated lookups; explicit invalidation drops it.
    let cached = resolve_direct_target_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached, Some(DirectTarget::NativeExe(exe.clone())));
    assert_eq!(cache.read().entry_count(), 1);

    invalidate_direct_exec_path_in(&cache, &exe);
    assert_eq!(
        cache.read().entry_count(),
        0,
        "explicit invalidation must evict cached path immediately"
    );

    // Re-populate cache, then delete the file: directory mtime change invalidates without 30s wait.
    let repopulated = resolve_direct_target_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(repopulated, Some(DirectTarget::NativeExe(exe.clone())));
    std::thread::sleep(Duration::from_millis(40));
    fs::remove_file(&exe).expect("remove exe");
    let after_delete = resolve_direct_target_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(after_delete, None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prevents_cmd_ps1_and_bash_extensionless_script_shadowing() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir1 = make_temp_dir("shadow1");
    let dir2 = make_temp_dir("shadow2");
    let path_env = format!("{};{}", dir1.display(), dir2.display());

    // dir1 has shim.cmd and dir2 has shim.exe -> Bash bare `shim` must NOT skip shim.cmd to dir2\shim.exe.
    fs::write(dir1.join("shim.cmd"), b"@echo off\r\n").expect("write cmd");
    fs::write(dir2.join("shim.exe"), b"MZ-test").expect("write exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "shim",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );

    // Extensionless POSIX script in Bash mode must NOT be shadowed by later dir2\tool.exe.
    fs::write(dir1.join("posixtool"), b"#!/bin/sh\necho ok\n").expect("write script");
    fs::write(dir2.join("posixtool.exe"), b"MZ-test").expect("write later exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "posixtool",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );

    // Same directory containing both `coexist` (no ext) and `coexist.exe`: Bash resolves the
    // extensionless script first (must return None), while Pwsh resolves `coexist.exe`.
    fs::write(dir1.join("coexist"), b"#!/bin/sh\n").expect("write script");
    fs::write(dir1.join("coexist.exe"), b"MZ-test").expect("write exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "coexist",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "coexist",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh
        ),
        Some(DirectTarget::NativeExe(dir1.join("coexist.exe")))
    );

    // Pwsh mode rejects `.ps1` ahead of later `.exe` (even though `.ps1` isn't in DEFAULT_PATHEXT).
    fs::write(dir1.join("psscript.ps1"), b"Write-Output 1").expect("write ps1");
    fs::write(dir2.join("psscript.exe"), b"MZ-test").expect("write later exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "psscript",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh
        ),
        None
    );

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn skips_unc_relative_and_windowsapps_entries_without_caching_network() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir = make_temp_dir("unc-rel");
    let exe = dir.join("localtool.exe");
    fs::write(&exe, b"MZ-test").expect("write exe");

    // UNC share before local dir must bail out uncached.
    let unc_path = format!(r"\\server\share\bin;{}", dir.display());
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "localtool",
            &unc_path,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    {
        let guard = cache.read();
        assert_eq!(
            guard.entry_count(),
            0,
            "UNC paths must never populate cache entries"
        );
        assert!(
            guard.envs.is_empty(),
            "UNC paths must never populate cache envs"
        );
    }

    // Relative entry before local dir must bail out uncached.
    let rel_path = format!(r".\bin;{}", dir.display());
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "localtool",
            &rel_path,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    {
        let guard = cache.read();
        assert_eq!(guard.entry_count(), 0);
        assert!(guard.envs.is_empty());
    }

    // WindowsApps alias must never be direct-spawned.
    let winapps = dir.join("Microsoft").join("WindowsApps");
    fs::create_dir_all(&winapps).expect("mkdir windowsapps");
    fs::write(winapps.join("aliasapp.exe"), b"MZ-alias").expect("write alias");
    let winapps_path = winapps.to_string_lossy().into_owned();
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "aliasapp",
            &winapps_path,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh
        ),
        None
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn evicts_entries_past_256_bound() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir = make_temp_dir("evict");
    let path_env = dir.to_string_lossy().into_owned();

    for i in 0..300 {
        let _ = resolve_direct_target_in(
            &cache,
            &format!("missing_cmd_{i}"),
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        );
    }
    let guard = cache.read();
    assert!(
        guard.entry_count() <= MAX_CACHE_ENTRIES,
        "cache size {} exceeded {MAX_CACHE_ENTRIES}",
        guard.entry_count()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn public_global_resolve_and_invalidate_work_on_unique_temp_dir() {
    let dir = make_temp_dir("global");
    let exe = dir.join("globaltool.exe");
    fs::write(&exe, b"MZ-test").expect("write global fake exe");
    let path_env = dir.to_string_lossy().into_owned();

    let first = resolve_direct_target(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first, Some(DirectTarget::NativeExe(exe.clone())));

    let cached = resolve_direct_target(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached, Some(DirectTarget::NativeExe(exe.clone())));

    invalidate_direct_exec_path(&exe);
    assert!(
        !DIRECT_PATH_CACHE.read().contains_resolved_path(&exe),
        "invalidate_direct_exec_path must evict global entry"
    );

    let repopulated = resolve_direct_target(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(repopulated, Some(DirectTarget::NativeExe(exe.clone())));

    std::thread::sleep(Duration::from_millis(40));
    fs::remove_file(&exe).expect("remove global fake exe");
    let after_delete = resolve_direct_target(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(after_delete, None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bash_mode_skips_com_and_resolves_sibling_or_later_exe() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir1 = make_temp_dir("com1");
    let dir2 = make_temp_dir("com2");
    let path_env = format!("{};{}", dir1.display(), dir2.display());

    // 1. Only `.com` exists: Bash must NOT match `.com` (even with explicit `.com`), while Pwsh does.
    let only_com = dir1.join("dosonly.com");
    fs::write(&only_com, b"MZ-com").expect("write dosonly.com");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "dosonly",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "dosonly.com",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "dosonly",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh,
        ),
        Some(DirectTarget::NativeExe(only_com.clone()))
    );

    // 2. Same directory with both `.com` and `.exe`: Bash ignores `.com` and matches `.exe`.
    let both_com = dir1.join("both.com");
    let both_exe = dir1.join("both.exe");
    fs::write(&both_com, b"MZ-com").expect("write both.com");
    fs::write(&both_exe, b"MZ-exe").expect("write both.exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "both",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::NativeExe(both_exe.clone()))
    );

    // 3. Earlier dir has `.com`, later dir has `.exe`: Bash ignores earlier `.com` and hits `.exe`.
    fs::write(dir1.join("split.com"), b"MZ-com").expect("write split.com");
    let split_exe = dir2.join("split.exe");
    fs::write(&split_exe, b"MZ-exe").expect("write split.exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "split",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::NativeExe(split_exe.clone()))
    );

    // 4. Extensionless POSIX script still blocks Bash direct spawn even if `.com` / `.exe` exist.
    fs::write(dir1.join("posixcom"), b"#!/bin/sh\n").expect("write posixcom");
    fs::write(dir1.join("posixcom.com"), b"MZ-com").expect("write posixcom.com");
    fs::write(dir1.join("posixcom.exe"), b"MZ-exe").expect("write posixcom.exe");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "posixcom",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn invalidates_30s_cache_immediately_when_earlier_path_dir_mtime_changes() {
    let cache = RwLock::new(DirectPathCache::default());
    let root = make_temp_dir("mtime-root");
    let missing_dir = root.join("missing_first");
    let empty_dir = root.join("empty_mid");
    let bin_dir = root.join("bin_last");
    fs::create_dir_all(&empty_dir).expect("mkdir empty_mid");
    fs::create_dir_all(&bin_dir).expect("mkdir bin_last");

    let old_exe = bin_dir.join("shadowed.exe");
    fs::write(&old_exe, b"MZ-old").expect("write old exe");
    let path_env = format!(
        "{};{};{}",
        missing_dir.display(),
        empty_dir.display(),
        bin_dir.display()
    );

    let first = resolve_direct_target_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first, Some(DirectTarget::NativeExe(old_exe.clone())));

    // Wait past Windows NTFS timestamp granularity, then add a new `.exe` to the earlier empty dir.
    std::thread::sleep(Duration::from_millis(40));
    let mid_exe = empty_dir.join("shadowed.exe");
    fs::write(&mid_exe, b"MZ-mid").expect("write mid exe");

    let second = resolve_direct_target_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(
        second,
        Some(DirectTarget::NativeExe(mid_exe.clone())),
        "earlier PATH directory mtime change must invalidate 30s cache immediately"
    );

    // Creating a previously non-existent earlier PATH directory with `.exe` must also invalidate.
    std::thread::sleep(Duration::from_millis(40));
    fs::create_dir_all(&missing_dir).expect("mkdir missing_first");
    let first_exe = missing_dir.join("shadowed.exe");
    fs::write(&first_exe, b"MZ-first").expect("write first exe");

    let third = resolve_direct_target_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(
        third,
        Some(DirectTarget::NativeExe(first_exe.clone())),
        "newly appearing earlier PATH directory must invalidate 30s cache immediately"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pwsh_and_bash_resolve_batch_shims_according_to_shell_parity() {
    let cache = RwLock::new(DirectPathCache::default());
    let dir1 = make_temp_dir("batch1");
    let dir2 = make_temp_dir("batch2");
    let path_env = format!("{};{}", dir1.display(), dir2.display());

    let npm_cmd = dir1.join("npm.cmd");
    let helper_bat = dir1.join("helper.bat");
    fs::write(&npm_cmd, b"@echo off\r\n").expect("write npm.cmd");
    fs::write(&helper_bat, b"@echo off\r\n").expect("write helper.bat");

    // Pwsh bare `npm` resolves BatchShim(dir1/npm.cmd) when no .ps1 or .exe precedes it.
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "npm",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh,
        ),
        Some(DirectTarget::BatchShim(npm_cmd.clone()))
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "helper",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh,
        ),
        Some(DirectTarget::BatchShim(helper_bat.clone()))
    );

    // Invalidating by batch path removes the cached BatchShim entry.
    invalidate_direct_exec_path_in(&cache, &npm_cmd);
    assert!(!cache.read().contains_resolved_path(&npm_cmd));

    // Bash bare `npm` with `npm.cmd` returns None, while explicit `npm.cmd` and `helper.bat` resolve BatchShim.
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "npm",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "npm.cmd",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::BatchShim(npm_cmd))
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "helper.bat",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::BatchShim(helper_bat))
    );

    // Pwsh `psbatch.ps1` + `psbatch.cmd` returns None (.ps1 shadows .cmd).
    fs::write(dir1.join("psbatch.ps1"), b"Write-Output 1").expect("write psbatch.ps1");
    fs::write(dir1.join("psbatch.cmd"), b"@echo off\r\n").expect("write psbatch.cmd");
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "psbatch",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh,
        ),
        None
    );

    // Empty `.cmd` returns None and blocks later dir2`.exe`/`.cmd`.
    fs::write(dir1.join("emptyshim.cmd"), b"").expect("write empty.cmd");
    fs::write(dir2.join("emptyshim.exe"), b"MZ-test").expect("write later exe");
    for (mode, cmd) in [
        (DirectResolveMode::Pwsh, "emptyshim"),
        (DirectResolveMode::Pwsh, "emptyshim.cmd"),
        (DirectResolveMode::Bash, "emptyshim.cmd"),
    ] {
        assert_eq!(
            resolve_direct_target_in(&cache, cmd, &path_env, DEFAULT_PATHEXT, mode),
            None,
            "empty .cmd must return None for {mode:?} {cmd}"
        );
    }

    // `.cmd` inside WindowsApps returns None and blocks later dir2`.cmd`.
    let winapps = dir1.join("Microsoft").join("WindowsApps");
    fs::create_dir_all(&winapps).expect("mkdir windowsapps");
    fs::write(winapps.join("storetool.cmd"), b"@echo off\r\n").expect("write storetool.cmd");
    fs::write(dir2.join("storetool.cmd"), b"@echo off\r\n").expect("write dir2 storetool.cmd");
    let winapps_first = format!("{};{}", winapps.display(), dir2.display());
    for (mode, cmd) in [
        (DirectResolveMode::Pwsh, "storetool"),
        (DirectResolveMode::Pwsh, "storetool.cmd"),
        (DirectResolveMode::Bash, "storetool.cmd"),
    ] {
        assert_eq!(
            resolve_direct_target_in(&cache, cmd, &winapps_first, DEFAULT_PATHEXT, mode),
            None,
            "WindowsApps .cmd must return None for {mode:?} {cmd}"
        );
    }

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn concurrent_read_hits_and_case_folding_reuse_single_slot() {
    let cache = std::sync::Arc::new(RwLock::new(DirectPathCache::default()));
    let dir = make_temp_dir("concurrent-case");
    let exe = dir.join("mytool.exe");
    fs::write(&exe, b"MZ-test").expect("write exe");
    let path_env = dir.to_string_lossy().into_owned();

    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "mytool",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::NativeExe(exe.clone()))
    );
    assert_eq!(
        resolve_direct_target_in(
            &cache,
            "MYTOOL",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        Some(DirectTarget::NativeExe(exe.clone()))
    );
    assert_eq!(
        cache.read().entry_count(),
        1,
        "mixed-case lookup must reuse lowercase entry without duplicating slots"
    );

    let mut handles = Vec::new();
    for _ in 0..8 {
        let cache = std::sync::Arc::clone(&cache);
        let path_env = path_env.clone();
        let exe = exe.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..50 {
                let cmd = if i % 2 == 0 { "mytool" } else { "MyTool" };
                let resolved = resolve_direct_target_in(
                    &cache,
                    cmd,
                    &path_env,
                    DEFAULT_PATHEXT,
                    DirectResolveMode::Bash,
                );
                assert_eq!(resolved, Some(DirectTarget::NativeExe(exe.clone())));
            }
        }));
    }
    for handle in handles {
        handle.join().expect("reader thread join");
    }
    assert_eq!(cache.read().entry_count(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn evicts_least_recently_used_env_slot_past_max_env_slots() {
    let cache = RwLock::new(DirectPathCache::default());
    let root = make_temp_dir("env-slots");
    let mut dirs = Vec::new();
    for i in 0..=MAX_ENV_SLOTS {
        let d = root.join(format!("slot_{i}"));
        fs::create_dir_all(&d).expect("mkdir slot");
        fs::write(d.join(format!("cmd_{i}.exe")), b"MZ-test").expect("write exe");
        dirs.push(d);
    }

    for (i, d) in dirs.iter().enumerate() {
        let path_env = d.to_string_lossy().into_owned();
        let cmd = format!("cmd_{i}");
        let res = resolve_direct_target_in(
            &cache,
            &cmd,
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        );
        assert_eq!(
            res,
            Some(DirectTarget::NativeExe(d.join(format!("{cmd}.exe"))))
        );
    }

    {
        let guard = cache.read();
        assert_eq!(
            guard.envs.len(),
            MAX_ENV_SLOTS,
            "envs count must remain capped at MAX_ENV_SLOTS"
        );
        let slot0_path = dirs[0].to_string_lossy().into_owned();
        assert!(
            !guard.envs.iter().any(|s| s.path_env == slot0_path),
            "oldest env slot must be evicted when adding slot past MAX_ENV_SLOTS"
        );
    }

    let _ = fs::remove_dir_all(&root);
}
