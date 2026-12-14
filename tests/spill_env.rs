//! Shared by the search, outline and analysis spill tests.
pub fn available() -> bool {
    if agyrs_core::paths::resolve_plugin_data_dir().is_some() {
        return true;
    }
    let required = ["CI", "AGYRS_REQUIRE_ENV_TESTS"]
        .into_iter()
        .any(agyrs_core::env_flags::env_var_is_truthy);
    assert!(
        !required,
        "spill tests require a private plugin data directory"
    );
    eprintln!("[SKIP] spill assertions require a private plugin data directory");
    false
}
