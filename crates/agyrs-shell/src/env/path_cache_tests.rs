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

    // Deleting the file hits the 30s positive cache until explicit invalidation.
    fs::remove_file(&exe).expect("remove exe");
    let cached = resolve_direct_executable_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached.as_deref(), Some(exe.as_path()));

    invalidate_direct_exec_path_in(&cache, &exe);
    let after_invalidate = resolve_direct_executable_in(
        &cache,
        "mytool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(after_invalidate, None);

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

    fs::remove_file(&exe).expect("remove global fake exe");
    let cached = resolve_direct_executable(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(cached.as_deref(), Some(exe.as_path()));

    invalidate_direct_exec_path(&exe);
    let after_invalidate = resolve_direct_executable(
        "globaltool",
        &path_env,
        DEFAULT_PATHEXT,
        DirectResolveMode::Bash,
    );
    assert_eq!(after_invalidate, None);

    let _ = fs::remove_dir_all(&dir);
}
