//! Phase 1 planning, matching, re-indentation, rename resolution, and syntax preflight.

mod anchor_literal;
pub(crate) mod anchor_scope;
pub(crate) mod anchored;
pub(crate) mod binding;
pub(crate) mod closest_region;
mod config;
mod create;
pub(crate) mod diagnostics;
pub(crate) mod eol_splice;
pub(crate) mod hunk_plan;
pub(crate) mod matcher;
pub(crate) mod planner;
pub(crate) mod regex_match;
pub(crate) mod reindent;
pub(crate) mod rename_plan;
pub(crate) mod sig_impact;
pub(crate) mod strict_match;
mod structural;
pub(crate) mod syntax_check;
