//! Workspace scanning, pattern matching, glob/git execution, and file stats.

pub(crate) mod accumulator;
pub mod discover;
pub mod engine;
pub mod fused;
pub(crate) mod fuzzy;
pub mod git;
pub mod glob;
pub mod glob_filter;
pub mod indexed;
pub(crate) mod indexed_fuzzy;
pub(crate) mod indexed_glob;
pub(crate) mod literal_counts;
pub mod matcher;
pub mod stats;
pub(crate) mod structural;
pub(crate) mod symbol;
pub mod walk;
