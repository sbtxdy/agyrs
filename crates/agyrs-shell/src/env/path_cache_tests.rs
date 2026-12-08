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
    let cache = Mutex::new(DirectPathCache::default());
    let dir = make_temp_dir("hit");
    let exe = dir.join("mytool.exe");
    fs::write(&exe, b"MZ-test").expect("write fake exe");

    let path_env = dir.to_string_lossy().into_owned();
    let first = resolve_direct_executable_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first.as_deref(), Some(exe.as_path()));

    // Unchanged directory stays cached across repeated lookups; explicit invalidation drops it.
    let cached = resolve_direct_executable_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached.as_deref(), Some(exe.as_path()));
    assert_eq!(cache.lock().entries.len(), 1);

    invalidate_direct_exec_path_in(&cache, &exe);
    assert!(
        cache.lock().entries.is_empty(),
        "explicit invalidation must evict cached path immediately"
    );

    // Re-populate cache, then delete the file: directory mtime change invalidates without 30s wait.
    let repopulated = resolve_direct_executable_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(repopulated.as_deref(), Some(exe.as_path()));
    std::thread::sleep(Duration::from_millis(40));
    fs::remove_file(&exe).expect("remove exe");
    let after_delete = resolve_direct_executable_in(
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
    let cache = Mutex::new(DirectPathCache::default());
    let dir1 = make_temp_dir("shadow1");
    let dir2 = make_temp_dir("shadow2");
    let path_env = format!("{};{}", dir1.display(), dir2.display());

    // dir1 has shim.cmd and dir2 has shim.exe -> must NOT skip shim.cmd to dir2\shim.exe.
    fs::write(dir1.join("shim.cmd"), b"@echo off\r\n").expect("write cmd");
    fs::write(dir2.join("shim.exe"), b"MZ-test").expect("write exe");
    assert_eq!(
        resolve_direct_executable_in(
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
        resolve_direct_executable_in(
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
        resolve_direct_executable_in(
            &cache,
            "coexist",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "coexist",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh
        )
        .as_deref(),
        Some(dir1.join("coexist.exe").as_path())
    );

    // Pwsh mode rejects `.ps1` ahead of later `.exe` (even though `.ps1` isn't in DEFAULT_PATHEXT).
    fs::write(dir1.join("psscript.ps1"), b"Write-Output 1").expect("write ps1");
    fs::write(dir2.join("psscript.exe"), b"MZ-test").expect("write later exe");
    assert_eq!(
        resolve_direct_executable_in(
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
    let cache = Mutex::new(DirectPathCache::default());
    let dir = make_temp_dir("unc-rel");
    let exe = dir.join("localtool.exe");
    fs::write(&exe, b"MZ-test").expect("write exe");

    // UNC share before local dir must bail out uncached.
    let unc_path = format!(r"\\server\share\bin;{}", dir.display());
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "localtool",
            &unc_path,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    {
        let guard = cache.lock();
        assert!(
            guard.entries.is_empty(),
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
        resolve_direct_executable_in(
            &cache,
            "localtool",
            &rel_path,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash
        ),
        None
    );
    {
        let guard = cache.lock();
        assert!(guard.entries.is_empty());
        assert!(guard.envs.is_empty());
    }

    // WindowsApps alias must never be direct-spawned.
    let winapps = dir.join("Microsoft").join("WindowsApps");
    fs::create_dir_all(&winapps).expect("mkdir windowsapps");
    fs::write(winapps.join("aliasapp.exe"), b"MZ-alias").expect("write alias");
    let winapps_path = winapps.to_string_lossy().into_owned();
    assert_eq!(
        resolve_direct_executable_in(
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
    let cache = Mutex::new(DirectPathCache::default());
    let dir = make_temp_dir("evict");
    let path_env = dir.to_string_lossy().into_owned();

    for i in 0..300 {
        let _ = resolve_direct_executable_in(
            &cache,
            &format!("missing_cmd_{i}"),
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        );
    }
    let guard = cache.lock();
    assert!(
        guard.entries.len() <= MAX_CACHE_ENTRIES,
        "cache size {} exceeded {MAX_CACHE_ENTRIES}",
        guard.entries.len()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn public_global_resolve_and_invalidate_work_on_unique_temp_dir() {
    let dir = make_temp_dir("global");
    let exe = dir.join("globaltool.exe");
    fs::write(&exe, b"MZ-test").expect("write global fake exe");
    let path_env = dir.to_string_lossy().into_owned();

    let first = resolve_direct_executable(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first.as_deref(), Some(exe.as_path()));

    let cached = resolve_direct_executable(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached.as_deref(), Some(exe.as_path()));

    invalidate_direct_exec_path(&exe);
    assert!(
        !DIRECT_PATH_CACHE
            .lock()
            .entries
            .values()
            .any(|e| e.resolved.as_deref() == Some(exe.as_path())),
        "invalidate_direct_exec_path must evict global entry"
    );

    let repopulated = resolve_direct_executable(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(repopulated.as_deref(), Some(exe.as_path()));

    std::thread::sleep(Duration::from_millis(40));
    fs::remove_file(&exe).expect("remove global fake exe");
    let after_delete = resolve_direct_executable(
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
    let cache = Mutex::new(DirectPathCache::default());
    let dir1 = make_temp_dir("com1");
    let dir2 = make_temp_dir("com2");
    let path_env = format!("{};{}", dir1.display(), dir2.display());

    // 1. Only `.com` exists: Bash must NOT match `.com` (even with explicit `.com`), while Pwsh does.
    let only_com = dir1.join("dosonly.com");
    fs::write(&only_com, b"MZ-com").expect("write dosonly.com");
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "dosonly",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "dosonly.com",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        ),
        None
    );
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "dosonly",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Pwsh,
        )
        .as_deref(),
        Some(only_com.as_path())
    );

    // 2. Same directory with both `.com` and `.exe`: Bash ignores `.com` and matches `.exe`.
    let both_com = dir1.join("both.com");
    let both_exe = dir1.join("both.exe");
    fs::write(&both_com, b"MZ-com").expect("write both.com");
    fs::write(&both_exe, b"MZ-exe").expect("write both.exe");
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "both",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        )
        .as_deref(),
        Some(both_exe.as_path())
    );

    // 3. Earlier dir has `.com`, later dir has `.exe`: Bash ignores earlier `.com` and hits `.exe`.
    fs::write(dir1.join("split.com"), b"MZ-com").expect("write split.com");
    let split_exe = dir2.join("split.exe");
    fs::write(&split_exe, b"MZ-exe").expect("write split.exe");
    assert_eq!(
        resolve_direct_executable_in(
            &cache,
            "split",
            &path_env,
            DEFAULT_PATHEXT,
            DirectResolveMode::Bash,
        )
        .as_deref(),
        Some(split_exe.as_path())
    );

    // 4. Extensionless POSIX script still blocks Bash direct spawn even if `.com` / `.exe` exist.
    fs::write(dir1.join("posixcom"), b"#!/bin/sh\n").expect("write posixcom");
    fs::write(dir1.join("posixcom.com"), b"MZ-com").expect("write posixcom.com");
    fs::write(dir1.join("posixcom.exe"), b"MZ-exe").expect("write posixcom.exe");
    assert_eq!(
        resolve_direct_executable_in(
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
    let cache = Mutex::new(DirectPathCache::default());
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

    let first = resolve_direct_executable_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(first.as_deref(), Some(old_exe.as_path()));

    // Wait past Windows NTFS timestamp granularity, then add a new `.exe` to the earlier empty dir.
    std::thread::sleep(Duration::from_millis(40));
    let mid_exe = empty_dir.join("shadowed.exe");
    fs::write(&mid_exe, b"MZ-mid").expect("write mid exe");

    let second = resolve_direct_executable_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(
        second.as_deref(),
        Some(mid_exe.as_path()),
        "earlier PATH directory mtime change must invalidate 30s cache immediately"
    );

    // Creating a previously non-existent earlier PATH directory with `.exe` must also invalidate.
    std::thread::sleep(Duration::from_millis(40));
    fs::create_dir_all(&missing_dir).expect("mkdir missing_first");
    let first_exe = missing_dir.join("shadowed.exe");
    fs::write(&first_exe, b"MZ-first").expect("write first exe");

    let third = resolve_direct_executable_in(
        &cache,
        "shadowed",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(
        third.as_deref(),
        Some(first_exe.as_path()),
        "newly appearing earlier PATH directory must invalidate 30s cache immediately"
    );

    let _ = fs::remove_dir_all(&root);
}
