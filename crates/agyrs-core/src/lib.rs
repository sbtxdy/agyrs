//! Shared L0 foundation for `agyrs`.

pub mod args;
pub mod background;
pub mod budget;
pub mod continuation;
pub mod encoding;
pub mod env_flags;
pub mod git;
pub mod ignore_rules;
pub mod lang;
pub mod lex;
pub mod limits;
pub mod mcp_proto;
pub mod path_suggestions;
pub mod paths;
mod paths_uri;
pub mod process;
mod process_win_env;
pub mod rayon_bridge;
pub mod rev;
pub mod signature;
pub mod spill;
pub mod structural;
pub mod terminal_norm;
pub mod toml;
pub mod workspace;

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Shared runtime budget, timeout, and optional persistent workspace engine across tool crates.
#[derive(Clone, Copy)]
pub struct ToolRuntimeConfig {
    pub inline_max_bytes: usize,
    pub call_timeout_secs: u64,
    pub workspace_engine: Option<&'static workspace::WorkspaceEngine>,
    pub spill_enabled: bool,
    pub spill_max_chars: usize,
}

impl PartialEq for ToolRuntimeConfig {
    fn eq(&self, other: &Self) -> bool {
        self.inline_max_bytes == other.inline_max_bytes
            && self.call_timeout_secs == other.call_timeout_secs
            && self.spill_enabled == other.spill_enabled
            && self.spill_max_chars == other.spill_max_chars
            && match (self.workspace_engine, other.workspace_engine) {
                (Some(a), Some(b)) => std::ptr::eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for ToolRuntimeConfig {}

impl std::fmt::Debug for ToolRuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRuntimeConfig")
            .field("inline_max_bytes", &self.inline_max_bytes)
            .field("call_timeout_secs", &self.call_timeout_secs)
            .field("has_workspace_engine", &self.workspace_engine.is_some())
            .field("spill_enabled", &self.spill_enabled)
            .field("spill_max_chars", &self.spill_max_chars)
            .finish()
    }
}

impl ToolRuntimeConfig {
    pub fn with_inline_max_bytes(inline_max_bytes: usize) -> Self {
        Self {
            inline_max_bytes,
            call_timeout_secs: limits::MCP_CALL_BUDGET_SEC,
            workspace_engine: None,
            spill_enabled: false,
            spill_max_chars: spill::DEFAULT_SPILL_MAX_CHARS,
        }
    }

    pub fn with_workspace_engine(
        mut self,
        engine: Option<&'static workspace::WorkspaceEngine>,
    ) -> Self {
        self.workspace_engine = engine;
        self
    }
}

impl Default for ToolRuntimeConfig {
    fn default() -> Self {
        Self {
            inline_max_bytes: limits::DEFAULT_INLINE_MAX_BYTES,
            call_timeout_secs: limits::MCP_CALL_BUDGET_SEC,
            workspace_engine: None,
            spill_enabled: false,
            spill_max_chars: spill::DEFAULT_SPILL_MAX_CHARS,
        }
    }
}

/// Unified tool response returned by all MCP tool handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
    pub structured_content: Option<serde_json::Value>,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            structured_content: None,
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            structured_content: None,
        }
    }
}

/// Structured outline symbol entry shared between `agyrs-outline` and `agyrs-search` (`enclosing`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineSymbol {
    pub name: String,
    pub kind: String,
    /// 1-based inclusive start line (including leading attributes/decorators when present).
    pub start_line: usize,
    /// 1-based inclusive end line.
    pub end_line: usize,
    /// 1-based line where the actual declaration keyword/header starts (`0` defaults to `start_line`).
    #[serde(default)]
    pub decl_line: usize,
    /// Name token in BOM-free source (1-based line, 0-based UTF-8 byte column), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_position: Option<(u32, u32)>,
    pub exported: bool,
    /// A test-only declaration, including inherited Rust test scopes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline_test: bool,
    pub detail: Option<String>,
    /// Compact single-line field/variant entries extracted directly from the AST for type previews.
    #[serde(default)]
    pub fields: Vec<String>,
    pub children: Vec<OutlineSymbol>,
}

impl OutlineSymbol {
    /// Returns the 1-based declaration line, falling back to `start_line` when unset.
    pub fn decl_line_or_start(&self) -> usize {
        if self.decl_line > 0 {
            self.decl_line
        } else {
            self.start_line
        }
    }
}

/// Single Tree-sitter syntax diagnostic entry returned by `AstAnalyzer::check_syntax`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxIssue {
    /// 1-based line number.
    pub line: usize,
    /// 1-based UTF-8 byte/column offset within the line.
    pub column: usize,
    /// Diagnostic kind (e.g. `"syntax_error"` or `"missing }"`).
    pub kind: String,
    /// Trimmed excerpt of the offending source line.
    pub snippet: String,
}

/// Result of running lightweight AST syntax validation on a source file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyntaxCheckReport {
    pub supported: bool,
    pub issues: Vec<SyntaxIssue>,
}

impl SyntaxCheckReport {
    pub fn unsupported() -> Self {
        Self {
            supported: false,
            issues: Vec::new(),
        }
    }

    pub fn clean() -> Self {
        Self {
            supported: true,
            issues: Vec::new(),
        }
    }
}

/// Kind of non-code AST span used to filter noise in search results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoiseKind {
    Comment,
    StringLiteral,
}

/// Per-line half-open byte range `[start_byte, end_byte)` within the line text (excluding `\r`/`\n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoiseSpan {
    /// 1-based line number.
    pub line: usize,
    /// 0-based inclusive UTF-8 byte offset within the line.
    pub start_byte: usize,
    /// 0-based exclusive UTF-8 byte offset within the line.
    pub end_byte: usize,
    pub kind: NoiseKind,
}

/// Static module dependency / import statement extracted by `AstAnalyzer::extract_imports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedModule {
    /// Raw import specifier or module path (e.g. `"./foo"`, `"crate::paths"`, `"std::fs"`).
    pub specifier: String,
    /// Explicit local binding for an expanded, aliased import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Statement kind (e.g. `"import"`, `"reexport"`, `"require"`, `"use"`, `"mod"`, `"include"`).
    pub kind: String,
    /// 1-based start line number.
    pub line: usize,
    /// 1-based inclusive end line number (`0` defaults to `line`).
    #[serde(default)]
    pub end_line: usize,
    pub is_reexport: bool,
}

impl ImportedModule {
    /// Returns the 1-based inclusive end line of the import statement.
    pub fn end_line_or_start(&self) -> usize {
        self.end_line.max(self.line)
    }
}

/// Flags selecting which AST artifacts `AstAnalyzer::analyze_bundle` should extract in a single parse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AstBundleRequest {
    pub symbols: bool,
    pub noise_spans: bool,
    pub imports: bool,
}

impl AstBundleRequest {
    pub const IMPORTS: Self = Self {
        symbols: false,
        noise_spans: false,
        imports: true,
    };
}

/// Combined AST extraction output produced from a single Tree-sitter parse pass.
#[derive(Debug, Clone, Default)]
pub struct AstBundle {
    pub symbols: Vec<OutlineSymbol>,
    pub noise_spans: Vec<NoiseSpan>,
    pub imports: Vec<ImportedModule>,
}

impl AstBundle {
    /// Share just the fields requested on this cache miss, including empty results.
    pub fn into_shared(self, req: AstBundleRequest) -> workspace::CachedAstBundle {
        workspace::CachedAstBundle {
            symbols: req.symbols.then(|| self.symbols.into()),
            noise_spans: req.noise_spans.then(|| self.noise_spans.into()),
            imports: req.imports.then(|| self.imports.into()),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CallGraphFile {
    pub functions: Vec<CallFunction>,
    /// Script-level commands without a named caller, used by static caller searches.
    pub module_calls: Vec<CallSite>,
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallFunction {
    pub name: String,
    pub owner: Option<String>,
    /// Rust test attribute on this function or a containing item.
    pub in_test: bool,
    /// Rust free functions in an inline module use its name as their display owner.
    pub module_scope: Option<std::ops::Range<(usize, usize)>>,
    pub line: usize,
    pub byte_column0: usize,
    /// Visibility of a block-local callable after its declaration (line 1, byte column 0).
    pub local_scope: Option<std::ops::Range<(usize, usize)>>,
    pub calls: Vec<CallSite>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "q", skip_serializing_if = "Option::is_none")]
    pub qualifier: Option<String>,
    /// A simple member receiver, distinct from a module path or a computed object.
    #[serde(rename = "r", skip_serializing_if = "Option::is_none")]
    pub receiver: Option<String>,
    /// The call occurs inside an unnamed closure of the named caller.
    #[serde(rename = "v")]
    pub via_closure: bool,
    #[serde(rename = "l")]
    pub line: usize,
    #[serde(rename = "c")]
    pub byte_column0: usize,
    #[serde(rename = "d")]
    pub dispatch: CallDispatch,
}

/// Exact names in static ESM clauses. Lines are one-based, relative to the source.
/// A module can both import names and forward other names.
#[derive(Default)]
pub struct JsModuleNames<'a> {
    /// Module specifier and names requested from it, before any local alias.
    pub imports: Vec<(&'a str, Vec<(&'a str, usize)>)>,
    /// Public names of explicit re-exports, after any alias.
    pub forwarded: Vec<(&'a str, usize)>,
    /// Other exports (including export-star) can also provide a public name.
    pub other_exports: bool,
}

/// JS/TS call and argument count, unknown for complex arguments.
pub type JsCallSite = (CallSite, Option<usize>);

/// A value binding in a JS/TS module. Keep unresolved imports distinct from local names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsBinding<'a> {
    Local(&'a str),
    Named { module: &'a str, name: &'a str },
    Namespace(&'a str),
    Unknown,
}

/// One-based, inclusive extent in the host file, including multiline argument lists.
pub struct JsCallSpan<'a> {
    pub site: CallSite,
    pub end_line: usize,
    pub arguments: Option<usize>,
    /// A component's instance or setup script can shadow a module binding.
    pub instance_binding: Option<JsBinding<'a>>,
}

/// Request-local syntax facts for one overlay file. None of these enter the call graph cache.
#[derive(Default)]
pub struct JsPreview<'a> {
    pub names: JsModuleNames<'a>,
    pub imports: Vec<ImportedModule>,
    pub bindings: std::collections::HashMap<&'a str, JsBinding<'a>>,
    pub exports: std::collections::HashMap<&'a str, JsBinding<'a>>,
    /// Explicit type names shadow star exports without supplying a callable value.
    pub type_exports: std::collections::HashSet<&'a str>,
    pub stars: Vec<&'a str>,
    /// Only a single, fixed TypeScript signature has a known parameter count.
    pub arities: std::collections::HashMap<&'a str, Option<usize>>,
    /// One-based inclusive line spans of Vue `<script setup>` or Svelte instance `<script>` blocks.
    pub instance_spans: Vec<(usize, usize)>,
    /// Absent when unrequested or when call extraction exceeded its budget.
    pub calls: Option<Vec<JsCallSpan<'a>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallDispatch {
    Direct,
    Constructor,
    Dynamic,
    Macro,
}

/// Skeleton rendering style shared between `quick_outline` and `pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkeletonMode {
    #[default]
    Signatures,
    Names,
}

/// How an edit treats directives and comments at declaration boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolRangeKind {
    Declaration,
    Delete,
    InsertBefore,
    InsertAfter,
}

/// Dependency-inversion boundary so downstream crates (`agyrs-search`, `agyrs-edits`, `agyrs-analyze`)
/// can consume Tree-sitter symbols, syntax checks, noise spans, and imports without depending
/// directly on `agyrs-outline` or its C grammars.
pub trait AstAnalyzer: Send + Sync {
    /// Opt in only when call sites and imports are deterministic for a path and source.
    fn call_graph_abi(&self) -> Option<&'static str> {
        None
    }

    /// Symbol compatibility for shared outline queries. Providers opt in only for stable, deterministic grammars.
    fn snapshot_abi(&self) -> Option<&'static str> {
        None
    }

    fn is_supported_path(&self, path: &Path) -> bool;
    fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<OutlineSymbol>;

    fn extract_call_graph(&self, _path: &Path, _source: &str) -> Option<CallGraphFile> {
        None
    }

    /// Whole-file JS/TS calls excluding locally shadowed module references.
    /// Returns None for unavailable, invalid or over-budget input.
    fn js_call_sites(&self, path: &Path, source: &str) -> Option<Vec<JsCallSite>> {
        Some(
            self.js_preview(path, source, true)?
                .calls?
                .into_iter()
                .map(|call| (call.site, call.arguments))
                .collect(),
        )
    }

    /// Request-local ESM evidence for patch previews, independent of cached imports.
    fn js_module_names<'a>(&self, path: &Path, source: &'a str) -> Option<JsModuleNames<'a>> {
        Some(self.js_preview(path, source, false)?.names)
    }

    /// Extract bindings and optional calls from the same parse of the proposed text.
    fn js_preview<'a>(
        &self,
        _path: &Path,
        _source: &'a str,
        _with_calls: bool,
    ) -> Option<JsPreview<'a>> {
        None
    }

    fn extract_calls_and_imports(
        &self,
        path: &Path,
        source: &str,
    ) -> Option<(CallGraphFile, Vec<ImportedModule>)> {
        let calls = self.extract_call_graph(path, source)?;
        Some((calls, self.extract_imports(path, source)))
    }

    fn compile_ast(
        &self,
        _language: &str,
        _pattern: &str,
    ) -> Result<Box<dyn structural::StructuralPattern>, String> {
        Err("structural matching is unavailable with this AST provider".into())
    }

    /// Extracts symbols directly from full file text without forcing a line-split + join round-trip.
    fn extract_symbols_from_str(&self, path: &Path, source: &str) -> Vec<OutlineSymbol> {
        if source.is_empty() {
            return Vec::new();
        }
        let mut lines: Vec<&str> = source
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        if source.ends_with('\n') {
            lines.pop();
        }
        self.extract_symbols(path, &lines)
    }

    /// Extracts symbols when the caller already holds both `&str` source and `&[&str]` lines.
    /// Tree-sitter languages consume `source` directly while lightweight line-based extractors
    /// reuse `lines` verbatim.
    fn extract_symbols_with_lines(
        &self,
        path: &Path,
        source: &str,
        lines: &[&str],
    ) -> Vec<OutlineSymbol> {
        let _ = source;
        self.extract_symbols(path, lines)
    }

    /// Resolves an exact symbol selector against a previously extracted file snapshot.
    fn resolve_symbol_range(
        &self,
        _name: &str,
        _symbols: &[OutlineSymbol],
        _path: &Path,
        _source: &str,
    ) -> Result<(usize, usize), String> {
        Err("symbol scope is unavailable with this AST provider".into())
    }

    /// Resolves the lines to remove, including any compiler directives owned by the symbol.
    fn resolve_symbol_delete_range(
        &self,
        name: &str,
        symbols: &[OutlineSymbol],
        path: &Path,
        source: &str,
    ) -> Result<(usize, usize), String> {
        self.resolve_symbol_range(name, symbols, path, source)
    }

    /// Default to the deletion boundary for insertions before a declaration.
    /// A provider can permit intervening comments when insertion preserves them.
    fn resolve_symbol_edit_range(
        &self,
        name: &str,
        symbols: &[OutlineSymbol],
        path: &Path,
        source: &str,
        kind: SymbolRangeKind,
    ) -> Result<(usize, usize), String> {
        match kind {
            SymbolRangeKind::Declaration | SymbolRangeKind::InsertAfter => {
                self.resolve_symbol_range(name, symbols, path, source)
            }
            SymbolRangeKind::Delete | SymbolRangeKind::InsertBefore => {
                self.resolve_symbol_delete_range(name, symbols, path, source)
            }
        }
    }

    /// Sorted (1-based line, 0-based UTF-8 byte column) tokens that cannot
    /// refer to a bare JS module function. Keep candidates without evidence.
    fn js_module_call_exclusions(&self, _path: &Path, _source: &str) -> Vec<(usize, usize)> {
        Vec::new()
    }

    /// Recognizes JS/TS test registration or checks that run at module scope.
    fn has_js_test_entrypoint(&self, path: &Path, source: &str) -> bool {
        self.extract_symbols_from_str(path, source)
            .iter()
            .any(|symbol| matches!(symbol.kind.as_str(), "test" | "suite"))
    }

    /// Runs lightweight Tree-sitter syntax validation on `source`.
    fn check_syntax(&self, _path: &Path, _source: &str) -> SyntaxCheckReport {
        SyntaxCheckReport::unsupported()
    }

    /// Called after `is_supported_path` succeeds. Analyzers with outline-only
    /// languages or source limits can decline comment/string filtering here.
    fn supports_noise_filter(&self, _path: &Path, _source: &str) -> bool {
        true
    }

    /// Extracts per-line byte ranges covering comments and string literals.
    fn extract_noise_spans(&self, _path: &Path, _source: &str) -> Vec<NoiseSpan> {
        Vec::new()
    }

    /// Sorted, inclusive 1-based line ranges whose indentation is part of a
    /// multiline literal. Unlike search noise spans, include empty body lines
    /// and distinguish unavailable evidence from a successful empty result.
    fn literal_indent_ranges(
        &self,
        _path: &Path,
        _source: &str,
    ) -> Option<Vec<std::ops::RangeInclusive<usize>>> {
        None
    }

    /// Extracts static import/use/mod/include specifiers for dependency analysis.
    fn extract_imports(&self, _path: &Path, _source: &str) -> Vec<ImportedModule> {
        Vec::new()
    }

    /// Extracts any combination of symbols, noise spans, and imports in a single AST parse pass.
    fn analyze_bundle(&self, path: &Path, source: &str, req: AstBundleRequest) -> AstBundle {
        AstBundle {
            symbols: if req.symbols {
                self.extract_symbols_from_str(path, source)
            } else {
                Vec::new()
            },
            noise_spans: if req.noise_spans {
                self.extract_noise_spans(path, source)
            } else {
                Vec::new()
            },
            imports: if req.imports {
                self.extract_imports(path, source)
            } else {
                Vec::new()
            },
        }
    }

    /// Compute the same bundle on a cache miss. The original file length is a
    /// hint for avoiding speculative work on decoded or normalized input only.
    fn analyze_cached_bundle(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        _file_bytes: u64,
    ) -> AstBundle {
        self.analyze_bundle(path, source, req)
    }

    /// Compute missing fields for FileAstCache. A request-local consumer can
    /// share these exact allocations without looking up a possibly newer entry.
    fn analyze_shared_bundle(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        file_bytes: u64,
    ) -> workspace::CachedAstBundle {
        self.analyze_cached_bundle(path, source, req, file_bytes)
            .into_shared(req)
    }

    /// An imports-only cache miss on one decoded version. Providers that
    /// know only the original bundle API keep their normalized input.
    fn analyze_source_imports(
        &self,
        source: &workspace::SourceSnapshot<'_>,
    ) -> workspace::CachedAstBundle {
        self.analyze_shared_bundle(
            source.path(),
            source.normalized(),
            AstBundleRequest::IMPORTS,
            source.version().0.len,
        )
    }

    /// Opt in only if the raw parse gives the exact normalized imports.
    /// Return None before reserving when this cannot be proved. Calls, if
    /// reserved, must match extract_calls_and_imports on the raw input.
    fn analyze_crlf_imports_with_calls(
        &self,
        _path: &Path,
        _raw: &str,
        _reserve: &dyn Fn() -> bool,
    ) -> Option<(AstBundle, Option<CallGraphFile>)> {
        None
    }

    /// Return the normal bundle. Only produce calls after reserving once, and
    /// only if the pair matches extract_calls_and_imports for this exact input.
    fn analyze_bundle_with_calls(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        _reserve: &dyn Fn() -> bool,
    ) -> (AstBundle, Option<CallGraphFile>) {
        (self.analyze_bundle(path, source, req), None)
    }

    /// Renders compact file skeleton lines (API signatures or grouped symbol names) without
    /// file headers, returning `None` when no symbols are available.
    fn render_file_skeleton(
        &self,
        _path: &Path,
        _source: &str,
        symbols: &[OutlineSymbol],
        exported_only: bool,
        mode: SkeletonMode,
    ) -> Option<String> {
        if symbols.is_empty() {
            return None;
        }
        let mut selected: Vec<&OutlineSymbol> = symbols
            .iter()
            .filter(|s| !exported_only || s.exported)
            .collect();
        if selected.is_empty() && exported_only {
            selected = symbols.iter().collect();
        }
        if selected.is_empty() {
            return None;
        }
        match mode {
            SkeletonMode::Names => {
                let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
                for sym in selected {
                    if let Some((_, names)) = groups.iter_mut().find(|(k, _)| *k == sym.kind) {
                        if !names.contains(&sym.name.as_str()) {
                            names.push(sym.name.as_str());
                        }
                    } else {
                        groups.push((sym.kind.as_str(), vec![sym.name.as_str()]));
                    }
                }
                let lines: Vec<String> = groups
                    .into_iter()
                    .map(|(kind, names)| format!("  {kind}: {}", names.join(", ")))
                    .collect();
                Some(lines.join("\n"))
            }
            SkeletonMode::Signatures => {
                let lines: Vec<String> = selected
                    .into_iter()
                    .map(|sym| {
                        format!(
                            "  {} {} (L{}-L{})",
                            sym.kind,
                            sym.name,
                            sym.start_line,
                            sym.end_line.max(sym.start_line)
                        )
                    })
                    .collect();
                Some(lines.join("\n"))
            }
        }
    }
}

/// No-op analyzer used in standalone tests when AST enrichment is disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAstAnalyzer;

impl AstAnalyzer for NoopAstAnalyzer {
    fn is_supported_path(&self, _path: &Path) -> bool {
        false
    }

    fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
        Vec::new()
    }
}
