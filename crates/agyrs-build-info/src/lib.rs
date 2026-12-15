//! Compile-time provenance shared by both agyrs engines.

pub const BUILD_GIT_SHA: &str = env!("AGYRS_BUILD_GIT_SHA");
pub const BUILD_GIT_DIRTY: &str = env!("AGYRS_BUILD_GIT_DIRTY");
pub const BUILD_PROFILE: &str = env!("AGYRS_BUILD_PROFILE");
pub const BUILD_TARGET: &str = env!("AGYRS_BUILD_TARGET");

/// Return `None` when the source tree's Git status was unavailable.
pub fn build_git_dirty_bool() -> Option<bool> {
    BUILD_GIT_DIRTY.parse().ok()
}
