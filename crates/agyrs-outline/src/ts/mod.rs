//! Tree-sitter grammar extractors, AST analysis, and static import scanning.

pub(crate) mod c_oo;
pub(crate) mod edit_scope;
pub(crate) mod extract;
pub(crate) mod fields;
pub(crate) mod imports;
pub(crate) mod js;
mod js_exports;
pub(crate) mod markup_config;
pub(crate) mod noise;
pub(crate) mod powershell;
pub(crate) mod syntax;
pub(crate) mod walk;
