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

impl crate::TreeSitterAstAnalyzer {
    /// Canonical Tree-sitter grammar names, partitioned by actual parser support.
    pub fn grammar_names() -> (Vec<&'static str>, Vec<&'static str>) {
        use agyrs_core::lang::FileLang;
        let mut available = vec![
            "typescript",
            "tsx",
            "javascript",
            "rust",
            "python",
            "go",
            "c",
            "cpp",
            "java",
            "html",
            "css",
            "json",
            "toml",
            "yaml",
            "bash",
            "powershell",
        ];
        let mut omitted = Vec::new();
        for lang in [FileLang::CSharp, FileLang::Php, FileLang::Ruby] {
            let name = lang.optional_grammar().expect("optional grammar name");
            if extract::is_ts_lang(lang) {
                available.push(name);
            } else {
                omitted.push(name);
            }
        }
        (available, omitted)
    }

    /// Include this grammar selection in the parser ABI of shared AST indexes.
    pub const GRAMMAR_PROFILE: &'static str = if cfg!(feature = "full") {
        "full"
    } else {
        "slim"
    };
}
