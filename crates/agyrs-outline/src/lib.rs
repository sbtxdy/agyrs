//! Hybrid Tree-sitter + lightweight symbol outline extractor and `read_slices` reader.

mod bundle;
mod dir_scan;
mod lang;
mod lightweight;
mod parse;
mod preview;
mod render;
mod sfc;
mod slices;
mod structural;
mod tool;
mod tool_notes;
mod trace;
mod ts;

#[cfg(test)]
mod tests;

use agyrs_core::{
    AstAnalyzer, AstBundle, AstBundleRequest, ImportedModule, NoiseSpan, OutlineSymbol,
    SkeletonMode, SymbolRangeKind, SyntaxCheckReport,
};
use std::path::Path;

pub use dir_scan::MAX_DIR_OUTLINE_FILES;
pub use preview::ReadPreview;
pub use slices::coverage;
#[cfg(test)]
pub(crate) use slices::parse_read_slices_from_json;
pub use slices::{
    MAX_SLICE_CONTEXT_LINES, MAX_SLICE_RADIUS, run_read_slices, run_read_slices_scoped,
    run_read_slices_with_budget,
};
pub use tool::{
    MAX_OUTLINES, MAX_SYMBOLS_FILTER, OutlineRenderMode, QuickOutlineRequest,
    parse_quick_outline_from_json, run_quick_outline, run_quick_outline_request,
    run_quick_outline_with_budget,
};
pub use ts::powershell::powershell_sites;

pub(crate) fn format_path_io_error(err: &std::io::Error, display: &str) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => format!("Path does not exist: {display}"),
        std::io::ErrorKind::PermissionDenied => format!("Permission denied: {display}"),
        _ => err.to_string(),
    }
}

pub(crate) fn format_path_io_error_with_suggestion(
    err: &std::io::Error,
    display: &str,
    path: &Path,
    cwd: &Path,
    engine: Option<&agyrs_core::workspace::WorkspaceEngine>,
) -> String {
    let message = format_path_io_error(err, display);
    if err.kind() == std::io::ErrorKind::NotFound {
        agyrs_core::path_suggestions::with_path_suggestion(message, display, path, cwd, engine)
    } else {
        message
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TreeSitterAstAnalyzer;

impl AstAnalyzer for TreeSitterAstAnalyzer {
    fn resolve_symbol_edit_range(
        &self,
        name: &str,
        symbols: &[OutlineSymbol],
        path: &Path,
        source: &str,
        kind: SymbolRangeKind,
    ) -> Result<(usize, usize), String> {
        if let Some(name) = agyrs_core::lang::missing_grammar(self, path) {
            return Err(agyrs_core::lang::grammar_unavailable(name));
        }
        let rust_source = path
            .extension()
            .is_some_and(|ext| ext == "rs")
            .then_some(source);
        let (start, end) = slices::resolve_edit_symbol(name, symbols, rust_source, 2048)?;
        let Some(first) = ts::edit_scope::owned_start(path, source, symbols, start, end, kind)
        else {
            return Err(format!(
                "symbol '{name}' boundary cannot be isolated on lines {start}-{end}; read those lines and any nearby directives, then provide a unique text anchor"
            ));
        };
        Ok((first, end))
    }

    fn snapshot_abi(&self) -> Option<&'static str> {
        // Bump when grammar revisions or outline semantics change between releases.
        Some(concat!(env!("CARGO_PKG_VERSION"), "/outline-2/full"))
    }

    fn call_graph_abi(&self) -> Option<&'static str> {
        // Bump for grammar, call extraction or import changes between releases.
        Some(concat!(env!("CARGO_PKG_VERSION"), "/calls-2/full"))
    }

    fn extract_call_graph(&self, path: &Path, source: &str) -> Option<agyrs_core::CallGraphFile> {
        trace::extract(path, source)
    }

    fn js_preview<'a>(
        &self,
        path: &Path,
        source: &'a str,
        with_calls: bool,
    ) -> Option<agyrs_core::JsPreview<'a>> {
        ts::js_preview::extract(
            path,
            source,
            with_calls,
            trace::MAX_ENTRIES,
            trace::js_call_site,
        )
    }

    fn extract_calls_and_imports(
        &self,
        path: &Path,
        source: &str,
    ) -> Option<(agyrs_core::CallGraphFile, Vec<agyrs_core::ImportedModule>)> {
        let mut imports = Vec::new();
        let calls = trace::extract_with_imports(path, source, Some(&mut imports))?;
        Some((calls, imports))
    }

    fn is_supported_path(&self, path: &Path) -> bool {
        lang::is_supported_outline_path(path)
    }

    fn compile_ast(
        &self,
        language: &str,
        pattern: &str,
    ) -> Result<Box<dyn agyrs_core::structural::StructuralPattern>, String> {
        structural::compile(language, pattern)
    }

    fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
        lang::extract_outline_symbols(path, lines)
    }

    fn extract_symbols_from_str(&self, path: &Path, source: &str) -> Vec<OutlineSymbol> {
        lang::extract_outline_symbols_from_str(path, source)
    }

    fn extract_symbols_with_lines(
        &self,
        path: &Path,
        source: &str,
        lines: &[&str],
    ) -> Vec<OutlineSymbol> {
        lang::extract_outline_symbols_with_lines(path, source, lines)
    }

    fn resolve_symbol_range(
        &self,
        name: &str,
        symbols: &[OutlineSymbol],
        path: &Path,
        source: &str,
    ) -> Result<(usize, usize), String> {
        self.resolve_symbol_edit_range(name, symbols, path, source, SymbolRangeKind::Declaration)
    }

    fn resolve_symbol_delete_range(
        &self,
        name: &str,
        symbols: &[OutlineSymbol],
        path: &Path,
        source: &str,
    ) -> Result<(usize, usize), String> {
        self.resolve_symbol_edit_range(name, symbols, path, source, SymbolRangeKind::Delete)
    }

    fn js_module_call_exclusions(&self, path: &Path, source: &str) -> Vec<(usize, usize)> {
        ts::js::module_call_exclusions(path, source)
    }

    fn has_js_test_entrypoint(&self, path: &Path, source: &str) -> bool {
        ts::js_entrypoint::has_test_entrypoint(path, source)
    }

    fn check_syntax(&self, path: &Path, source: &str) -> SyntaxCheckReport {
        ts::syntax::check_syntax(path, source)
    }

    fn supports_noise_filter(&self, path: &Path, source: &str) -> bool {
        ts::noise::noise_language(path, source).is_some()
    }

    fn extract_noise_spans(&self, path: &Path, source: &str) -> Vec<NoiseSpan> {
        ts::noise::extract_noise_spans(path, source)
    }

    fn literal_indent_ranges(
        &self,
        path: &Path,
        source: &str,
    ) -> Option<Vec<std::ops::RangeInclusive<usize>>> {
        ts::noise::literal_indent_ranges(path, source)
    }

    fn extract_imports(&self, path: &Path, source: &str) -> Vec<ImportedModule> {
        ts::imports::extract_imports(path, source)
    }

    fn analyze_bundle(&self, path: &Path, source: &str, req: AstBundleRequest) -> AstBundle {
        bundle::analyze_bundle(path, source, req, None)
    }

    fn analyze_crlf_imports_with_calls(
        &self,
        path: &Path,
        raw: &str,
        reserve: &dyn Fn() -> bool,
    ) -> Option<(AstBundle, Option<agyrs_core::CallGraphFile>)> {
        bundle::rust_crlf_imports_with_calls(path, raw, reserve)
    }

    fn analyze_bundle_with_calls(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        reserve: &dyn Fn() -> bool,
    ) -> (AstBundle, Option<agyrs_core::CallGraphFile>) {
        let mut calls = None;
        let bundle = bundle::analyze_bundle(path, source, req, Some((reserve, &mut calls)));
        (bundle, calls)
    }

    fn render_file_skeleton(
        &self,
        path: &Path,
        source: &str,
        symbols: &[OutlineSymbol],
        exported_only: bool,
        mode: SkeletonMode,
    ) -> Option<String> {
        if symbols.is_empty() {
            return None;
        }
        let mut flat =
            render::filter::filter_and_flatten_symbols(symbols, exported_only, None, None);
        if flat.is_empty() && exported_only {
            flat = render::filter::filter_and_flatten_symbols(symbols, false, None, None);
        }
        if flat.is_empty() {
            return None;
        }
        match mode {
            SkeletonMode::Signatures => {
                let file_lang = agyrs_core::lang::detect_file_lang(path);
                let lines = lang::split_normalized_lines(source);
                let rendered: Vec<String> = flat
                    .iter()
                    .map(|sym| {
                        render::signatures::format_signature_item(&lines, sym, file_lang, true)
                    })
                    .collect();
                Some(rendered.join("\n"))
            }
            SkeletonMode::Names => {
                let groups = render::names::collect_names_by_kind(&flat, false);
                if groups.is_empty() {
                    None
                } else {
                    Some(render::names::format_names_group_lines(&groups).join("\n"))
                }
            }
        }
    }
}

#[cfg(test)]
mod grammar_smoke_tests {
    use tree_sitter::{Language, Parser};

    #[test]
    fn all_tree_sitter_grammars_load_and_parse() {
        let cases: Vec<(&str, Language, &str)> = vec![
            (
                "typescript",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                "export function f(x: number) { return x; }",
            ),
            (
                "tsx",
                tree_sitter_typescript::LANGUAGE_TSX.into(),
                "export const App = () => <div/>;",
            ),
            (
                "javascript",
                tree_sitter_javascript::LANGUAGE.into(),
                "function g() { return 1; }",
            ),
            (
                "rust",
                tree_sitter_rust::LANGUAGE.into(),
                "pub fn main() {}",
            ),
            (
                "python",
                tree_sitter_python::LANGUAGE.into(),
                "def foo(a):\n    return a\n",
            ),
            (
                "go",
                tree_sitter_go::LANGUAGE.into(),
                "package main\nfunc main() {}\n",
            ),
            (
                "c",
                tree_sitter_c::LANGUAGE.into(),
                "int main(void) { return 0; }",
            ),
            (
                "cpp",
                tree_sitter_cpp::LANGUAGE.into(),
                "class A { public: void f(); };",
            ),
            (
                "java",
                tree_sitter_java::LANGUAGE.into(),
                "public class A { void f() {} }",
            ),
            (
                "csharp",
                tree_sitter_c_sharp::LANGUAGE.into(),
                "public class A { public void F() {} }",
            ),
            (
                "html",
                tree_sitter_html::LANGUAGE.into(),
                "<html><body><h1>Hi</h1></body></html>",
            ),
            (
                "css",
                tree_sitter_css::LANGUAGE.into(),
                ".btn { color: red; }",
            ),
            (
                "powershell",
                tree_sitter_powershell::LANGUAGE.into(),
                "Get-Item .",
            ),
            ("json", tree_sitter_json::LANGUAGE.into(), r#"{"a": 1}"#),
            (
                "toml",
                tree_sitter_toml_ng::LANGUAGE.into(),
                "[package]\nname = \"x\"\n",
            ),
            (
                "yaml",
                tree_sitter_yaml::LANGUAGE.into(),
                "name: test\nitems:\n  - a\n",
            ),
            (
                "bash",
                tree_sitter_bash::LANGUAGE.into(),
                "hello() { echo hi; }\n",
            ),
            (
                "php",
                tree_sitter_php::LANGUAGE_PHP.into(),
                "<?php function f() {} ?>",
            ),
            (
                "ruby",
                tree_sitter_ruby::LANGUAGE.into(),
                "def hello\n  1\nend\n",
            ),
        ];

        for (name, lang, sample) in cases {
            let mut parser = Parser::new();
            parser
                .set_language(&lang)
                .unwrap_or_else(|e| panic!("failed to load grammar {name}: {e}"));
            let tree = parser
                .parse(sample, None)
                .unwrap_or_else(|| panic!("failed to parse sample for {name}"));
            assert!(
                tree.root_node().child_count() > 0,
                "expected non-empty AST for {name}"
            );
        }
    }
}
