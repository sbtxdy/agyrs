//! Run a single libtest case with private checkpoint storage. The child releases
//! session leases before the parent removes the test directory, even on failure.
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::time::SystemTime;
use std::{env, fs, process};

pub fn in_child() -> bool {
    in_child_with_env(&[])
}

pub fn in_child_with_env(overrides: &[(&str, &str)]) -> bool {
    const CHILD: &str = "AGYRS_TEST_PRIVATE_PLUGIN_DATA";
    let thread = std::thread::current();
    let test = thread.name().expect("libtest case name");
    if env::var(CHILD).as_deref() == Ok(test) {
        let data = env::temp_dir().join("plugin-data");
        assert_eq!(
            agyrs_core::paths::resolve_plugin_data_dir().as_deref(),
            Some(data.as_path())
        );
        fs::create_dir(data).expect("create private plugin data");
        return true;
    }

    let key = RandomState::new().hash_one((process::id(), SystemTime::now(), test));
    let base = env::temp_dir().join(format!("agy-test-{key:016x}"));
    fs::create_dir(&base).expect("create exclusive test directory");
    let data = base.join("plugin-data");
    let output = process::Command::new(env::current_exe().expect("test binary"))
        .args(["--exact", test])
        .current_dir(&base)
        .envs(overrides.iter().copied())
        .env(CHILD, test)
        .env("AGYRS_PLUGIN_DATA", &data)
        .env("PLUGIN_DATA", &data)
        .env("LOCALAPPDATA", &base)
        .env("TMP", &base)
        .env("TEMP", &base)
        .env("TMPDIR", &base)
        .env_remove("CODEX_THREAD_ID")
        .env_remove("AGYRS_SESSION_ID")
        // A test that initializes a Git fixture must use its own repository and index.
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_CONFIG")
        .env("GIT_CEILING_DIRECTORIES", &base)
        .output();
    let cleanup = fs::remove_dir_all(&base);
    let output = match output {
        Ok(output) => output,
        Err(err) => panic!("run isolated test: {err}; cleanup: {cleanup:?}"),
    };
    let summary = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && summary.contains("1 passed"),
        "{summary} {} (cleanup: {cleanup:?})",
        String::from_utf8_lossy(&output.stderr)
    );
    cleanup.expect("clean private test directory");
    false
}
