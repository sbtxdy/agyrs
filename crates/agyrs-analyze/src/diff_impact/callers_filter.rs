//! Qualified-owner caller filtering, Rust inline test range detection, and 1-hop barrel re-export expansion.

use super::caller_locals::RustLocals;
use super::callers::{
    CallerHit, CallerMatchKind, CallerTarget, MAX_CALLER_FILE_BYTES, MAX_SNIPPET_CHARS,
    call_suffix, is_ident_char, is_valid_ident_chars, read_caller_text,
};
use super::callers_ctor::is_js_ts_lang;
use crate::dep_graph::bindings::origins::call_binding;
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
use crate::identity::{Bindings, Resolution, SiteKind};
use crate::workspace_io::push_unique_str;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::encoding::normalize_crlf_cow;
use agyrs_core::lang::{FileLang, detect_file_lang, is_test_path, powershell_command_name};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::workspace::{FileChangeStamp, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, OutlineSymbol};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(super) fn is_python_class_def_at(line: &str, match_start: usize) -> bool {
    line[..match_start]
        .trim_end()
        .strip_suffix("class")
        .is_some_and(super::callers::has_ident_boundary_before)
}

pub(super) fn is_resolver_manifest_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("tsconfig.json")
                || name.eq_ignore_ascii_case("jsconfig.json")
                || matches!(
                    name,
                    "go.mod" | "Cargo.toml" | "pyproject.toml" | "setup.py" | "setup.cfg"
                )
        })
}

pub(super) fn is_caller_eligible_symbol_kind(kind: &str) -> bool {
    !matches!(
        kind.to_ascii_lowercase().as_str(),
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "heading"
            | "section"
            | "table"
            | "array-table"
            | "key"
            | "selector"
            | "rule"
            | "tag"
            | "element"
            | "file"
            | "hunk"
            | "header"
            | "column"
            | "row"
            | "test"
            | "suite"
            | "target"
            | "stage"
    )
}

pub(super) fn is_def_exclusion(target: &CallerTarget, rel_path: &str, line_num: usize) -> bool {
    target
        .def_exclusions
        .iter()
        .any(|(def_path, ds, de)| def_path == rel_path && line_num >= *ds && line_num <= *de)
}

/// PowerShell arguments and command names can both be bare words. Match the
/// command AST to exclude arguments, parameters and declarations.
pub(super) struct PowerShellTargets<'a> {
    names: HashMap<String, (usize, &'a CallerTarget)>,
    pattern: Option<regex::Regex>,
}

impl<'a> PowerShellTargets<'a> {
    pub(super) fn new(targets: &'a [CallerTarget]) -> Self {
        let mut names = HashMap::new();
        for (index, target) in targets.iter().enumerate() {
            if target.source_paths.is_empty()
                || target
                    .source_paths
                    .iter()
                    .any(|path| detect_file_lang(Path::new(path)) == Some(FileLang::PowerShell))
            {
                names.insert(
                    powershell_command_name(&target.bare_name).to_lowercase(),
                    (index, target),
                );
            }
        }
        let pattern = names
            .keys()
            .map(|name| regex::escape(name))
            .collect::<Vec<_>>()
            .join("|");
        Self {
            names,
            pattern: regex::RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .ok(),
        }
    }

    pub(super) fn may_match(&self, raw: &str) -> bool {
        !self.names.is_empty()
            && self
                .pattern
                .as_ref()
                .is_none_or(|pattern| pattern.is_match(raw))
    }

    pub(super) fn scan(
        &self,
        rel: &str,
        raw: &str,
        analyzer: &dyn AstAnalyzer,
        resolver: Option<&ImportResolver>,
        incomplete: &AtomicBool,
    ) -> Option<Vec<(usize, CallerHit)>> {
        if !self.may_match(raw) {
            return None;
        }
        let text = normalize_crlf_cow(raw);
        let Some((graph, imports)) = analyzer.extract_calls_and_imports(Path::new(rel), &text)
        else {
            incomplete.store(true, Ordering::Relaxed);
            return None;
        };
        if graph.partial {
            incomplete.store(true, Ordering::Relaxed);
        }
        let lines: Vec<_> = text.lines().collect();
        let bindings = Bindings::collect(rel, &lines, &imports, resolver);
        let local: HashSet<_> = graph
            .functions
            .iter()
            .map(|function| powershell_command_name(&function.name).to_lowercase())
            .collect();
        let calls = graph.functions.iter().flat_map(|function| &function.calls);
        let mut seen = HashSet::new();
        let mut hits = Vec::new();
        for site in calls.chain(&graph.module_calls) {
            let name = powershell_command_name(&site.name).to_lowercase();
            let Some(&(idx, target)) = self.names.get(&name) else {
                continue;
            };
            let same_file = target.source_paths.iter().any(|path| path == rel);
            if (!same_file && !target.source_paths.is_empty() && local.contains(&name))
                || is_def_exclusion(target, rel, site.line)
                || !seen.insert((idx, site.line))
            {
                continue;
            }
            let imported = target
                .source_paths
                .iter()
                .any(|path| bindings.files.contains(path));
            let kind = if !same_file && !imported && !bindings.files.is_empty() {
                SiteKind::Unconfirmed
            } else {
                SiteKind::Direct
            };
            let line = lines.get(site.line - 1)?;
            hits.push((
                idx,
                CallerHit {
                    import: None,
                    rel_path: rel.to_owned(),
                    line: site.line,
                    snippet: slice_safe_chars(line.trim(), MAX_SNIPPET_CHARS).to_owned(),
                    priority: u8::from(!same_file && !imported),
                    kind,
                },
            ));
        }
        Some(hits)
    }
}

pub(super) struct Occurrence<'a> {
    pub source: &'a str,
    pub task_context: bool,
    pub language: Option<FileLang>,
    pub bindings: &'a Bindings,
    pub shadowed: &'a HashSet<&'a str>,
    pub local: &'a [agyrs_core::CallFunction],
    pub rust_locals: &'a RustLocals<'a>,
    pub js_exclusions: &'a [(usize, usize)],
    pub symbols: &'a [OutlineSymbol],
    pub methods: &'a MethodDeclarations<'a>,
    pub line: &'a str,
    pub number: usize,
}

impl Occurrence<'_> {
    pub(super) fn classify(
        &self,
        token: regex::Match<'_>,
        target: &CallerTarget,
        paths: &HashSet<String>,
    ) -> Option<SiteKind> {
        let prefix = self.line[..token.start()].trim_end();
        let suffix = &self.line[token.end()..];
        let call = call_suffix(suffix);
        let callable = matches!(target.match_kind, CallerMatchKind::Call { .. });
        let member = prefix.ends_with('.') || prefix.ends_with("::");
        // Only apply module-level binding evidence to unqualified targets.
        if callable
            && target.qualified_owner.is_none()
            && self
                .js_exclusions
                .binary_search(&(self.number, token.start()))
                .is_ok()
        {
            return None;
        }
        if callable || target.qualified_owner.is_some() {
            if !member
                && (matches!(
                    prefix.split_whitespace().next_back(),
                    Some(
                        "fn" | "let"
                            | "mut"
                            | "ref"
                            | "const"
                            | "var"
                            | "function"
                            | "def"
                            | "func"
                            | "class"
                    )
                ) || self.rust_locals.shadows(token, self.number)
                    || self.methods.contains(self.number, token, call)
                    || self.local.iter().any(|function| {
                        function.name == token.as_str()
                            && function
                                .local_scope
                                .as_ref()
                                .is_some_and(|range| range.contains(&(self.number, token.start())))
                    }))
            {
                return None;
            }
            if let Some(owner) = target.qualified_owner.as_deref()
                && self.reject_owner(token, prefix, owner, target)
            {
                return None;
            }
        }
        if matches!(target.match_kind, CallerMatchKind::Call { free: true }) {
            if prefix.ends_with('.') {
                return None;
            }
            let qualifier = prefix.strip_suffix("::").and_then(|s| {
                s.trim_end()
                    .rsplit(|ch| ch != ':' && !is_ident_char(ch))
                    .next()
            });
            if qualifier.is_none()
                && !paths.contains(self.source)
                && self.shadowed.contains(token.as_str())
            {
                return None;
            }
            if self.language != Some(FileLang::Rust) {
                return call.then_some(SiteKind::Unconfirmed);
            }
            let resolved = paths
                .iter()
                .map(|path| {
                    self.bindings
                        .resolve(self.source, path, token.as_str(), qualifier)
                })
                .max()
                .unwrap_or(Resolution::Unknown);
            if resolved == Resolution::Unrelated {
                return None;
            }
            if !call && self.bindings.lines.contains(&self.number) && !prefix.contains(';') {
                return Some(SiteKind::Reference);
            }
            if resolved == Resolution::Unknown {
                if call {
                    return Some(SiteKind::Unconfirmed);
                }
                // Bare arguments may be locals. A qualified Rust path such as
                // `spawn(crate::run)` is an explicit item reference.
                if qualifier.is_none() && !prefix.ends_with('=') && !prefix.ends_with("=>") {
                    return None;
                }
            }
        }
        if call {
            return Some(SiteKind::Direct);
        }
        if self.bindings.lines.contains(&self.number) && !prefix.contains(';') {
            return Some(SiteKind::Reference);
        }
        if callable
            && self.language == Some(FileLang::Rust)
            && !(suffix.trim_start().starts_with([',', ';', ')', '}', ']'])
                || suffix.trim_start().starts_with("as ")
                || suffix.trim().is_empty())
        {
            return None;
        }
        if prefix
            .rsplit(';')
            .next()
            .is_some_and(|stmt| stmt.contains("=>"))
        {
            Some(SiteKind::Registration)
        } else if callable {
            Some(SiteKind::FunctionValue)
        } else {
            Some(SiteKind::Reference)
        }
    }

    // Resolve the receiver of this call, not an unrelated import in the same file.
    pub(super) fn other_module(
        &self,
        prefix: &str,
        token: &str,
        target: &CallerTarget,
        paths: &HashSet<String>,
    ) -> Option<&str> {
        if target.qualified_owner.is_some()
            || !matches!(target.match_kind, CallerMatchKind::Call { .. })
            || !(is_js_ts_lang(self.language) || self.language == Some(FileLang::Python))
        {
            return None;
        }
        let (local, receiver) = call_binding(prefix, token)?;
        // diff_impact intentionally retains weak literal matches.
        if !self.task_context && (receiver || self.bindings.original(local) == local) {
            return None;
        }
        self.bindings.other_import(local, receiver, paths)
    }

    fn reject_owner(
        &self,
        token: regex::Match<'_>,
        prefix: &str,
        expected: &str,
        target: &CallerTarget,
    ) -> bool {
        let receiver = prefix
            .strip_suffix("::")
            .or_else(|| prefix.strip_suffix('.'))
            .and_then(|raw| trailing_ident(strip_trailing_angle_args(raw)));
        if self.language == Some(FileLang::Rust) {
            // self:: names a module, unlike Self:: or the value receiver self.
            if receiver == Some("self") && prefix.ends_with("::") {
                return !target.display_name.contains("::")
                    || !target.source_paths.iter().any(|path| path == self.source)
                    || !in_rust_module(self.symbols, self.number, &target.display_name)
                    || is_qualified_match_rejected(
                        self.line,
                        token.start(),
                        token.end(),
                        "self",
                        self.language,
                    );
            }
            if !prefix.ends_with(['.', ':']) && self.shadowed.contains(token.as_str()) {
                return true;
            }
        }
        if matches!(receiver, Some("self" | "Self" | "this")) {
            return enclosing_type(self.symbols, self.number, self.language)
                .is_some_and(|owner| owner != expected);
        }
        if let Some(receiver) = receiver
            && receiver != expected
            && self.bindings.original(receiver) == expected
        {
            return is_qualified_match_rejected(
                self.line,
                token.start(),
                token.end(),
                receiver,
                self.language,
            );
        }
        is_qualified_match_rejected(
            self.line,
            token.start(),
            token.end(),
            expected,
            self.language,
        )
    }
}

// Rust outline siblings follow source order. Skip preceding declarations on
// every level, including the methods in a large impl containing Self:: calls.
fn rust_symbols_at_line(
    symbols: &[OutlineSymbol],
    line: usize,
) -> impl Iterator<Item = &OutlineSymbol> {
    let first = symbols.partition_point(|sym| sym.end_line < line);
    symbols[first..]
        .iter()
        .take_while(move |sym| sym.start_line <= line)
}

fn enclosing_type(
    symbols: &[OutlineSymbol],
    line: usize,
    language: Option<FileLang>,
) -> Option<&str> {
    let symbol = if language == Some(FileLang::Rust) {
        rust_symbols_at_line(symbols, line).next()?
    } else {
        symbols
            .iter()
            .find(|sym| (sym.start_line..=sym.end_line).contains(&line))?
    };
    enclosing_type(&symbol.children, line, language).or_else(|| {
        if !matches!(symbol.kind.as_str(), "impl" | "trait" | "class" | "struct") {
            return None;
        }
        let ty = symbol.name.rsplit(" for ").next()?;
        trailing_ident(strip_trailing_angle_args(ty))
    })
}

// Match the entire path even for a removed item whose module still exists.
fn in_rust_module(symbols: &[OutlineSymbol], line: usize, qualified_name: &str) -> bool {
    let module = rust_symbols_at_line(symbols, line).find(|sym| sym.kind == "mod");
    match (module, qualified_name.split_once("::")) {
        (Some(module), Some((name, rest))) => {
            module.name == name && in_rust_module(&module.children, line, rest)
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Default)]
pub(super) struct MethodDeclarations<'a> {
    unlocated: HashSet<(&'a str, usize)>,
    positions: HashSet<(usize, usize)>,
}

impl<'a> MethodDeclarations<'a> {
    pub(super) fn index(&mut self, symbols: &'a [OutlineSymbol], relevant: &impl Fn(&str) -> bool) {
        for symbol in symbols {
            if symbol.kind == "method" && relevant(&symbol.name) {
                if let Some((line, column)) = symbol.name_position {
                    self.positions.insert((line as usize, column as usize));
                } else {
                    self.unlocated
                        .insert((&symbol.name, symbol.decl_line_or_start()));
                }
            }
            self.index(&symbol.children, relevant);
        }
    }

    fn contains(&self, line: usize, token: regex::Match<'_>, call: bool) -> bool {
        self.positions.contains(&(line, token.start()))
            || (call && self.unlocated.contains(&(token.as_str(), line)))
    }
}

fn strip_trailing_angle_args(mut s: &str) -> &str {
    s = s.trim_end();
    if s.ends_with('>') {
        let bytes = s.as_bytes();
        let mut depth = 0usize;
        for (idx, &b) in bytes.iter().enumerate().rev() {
            match b {
                b'>' => depth += 1,
                b'<' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        s = s[..idx].trim_end();
                        s = s.strip_suffix("::").unwrap_or(s).trim_end();
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    s
}

fn trailing_ident(s: &str) -> Option<&str> {
    let start = s
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_char(c))
        .last()
        .map(|(idx, _)| idx)?;
    let ident = &s[start..];
    is_valid_ident_chars(ident).then_some(ident)
}

pub(crate) fn is_qualified_match_rejected(
    line: &str,
    match_start: usize,
    match_end: usize,
    expected_owner: &str,
    file_lang: Option<FileLang>,
) -> bool {
    if file_lang == Some(FileLang::Rust) {
        let after = line[match_end..].trim_start();
        if after.starts_with('!') && !after.starts_with("!=") {
            return true;
        }
    }
    let before = line[..match_start].trim_end();
    if let Some(prefix) = before.strip_suffix("::") {
        let base = strip_trailing_angle_args(prefix);
        if let Some(prev_ident) = trailing_ident(base) {
            return prev_ident != expected_owner && prev_ident != "Self";
        }
    } else if file_lang != Some(FileLang::Rust)
        && let Some(prefix) = before.strip_suffix('.')
        && expected_owner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
    {
        let base = prefix.trim_end();
        if let Some(prev_ident) = trailing_ident(base)
            && prev_ident
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
            && prev_ident.chars().any(|c| c.is_ascii_lowercase())
        {
            return prev_ident != expected_owner && prev_ident != "Self" && prev_ident != "Super";
        }
    }
    false
}

pub(crate) fn is_rust_inline_test_attr(raw: &str) -> bool {
    raw.contains("#[test]")
        || raw.contains("#[tokio::test")
        || raw.contains("#[rstest")
        || agyrs_core::lang::is_rust_cfg_test_attr(raw)
}

/// A ranking hint only. Keep test and sample callers in the result set.
pub fn is_non_prod_caller_path(path: &Path) -> bool {
    is_test_path(path)
        || path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|stem| {
                let lower = stem.to_ascii_lowercase();
                let suffix = lower.rsplit(['.', '_', '-']).next().unwrap_or_default();
                matches!(
                    suffix,
                    "test" | "tests" | "spec" | "example" | "sample" | "fixture" | "mock"
                ) || lower.starts_with("test_")
                    || ["Test", "Tests", "Example", "Sample"].iter().any(|suffix| {
                        stem.strip_suffix(suffix).is_some_and(|prefix| {
                            prefix
                                .chars()
                                .next_back()
                                .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
                        })
                    })
            })
        || path.parent().is_some_and(|parent| {
            parent.components().any(|part| {
                let name = part.as_os_str().to_string_lossy();
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "test"
                        | "tests"
                        | "__tests__"
                        | "__mocks__"
                        | "mocks"
                        | "testdata"
                        | "example"
                        | "examples"
                        | "sample"
                        | "samples"
                        | "fixture"
                        | "fixtures"
                        | "benches"
                )
            })
        })
}

pub fn collect_rust_inline_test_ranges(
    symbols: &[OutlineSymbol],
    lines: &[&str],
) -> Vec<(usize, usize)> {
    fn walk(syms: &[OutlineSymbol], lines: &[&str], out: &mut Vec<(usize, usize)>) {
        for sym in syms {
            let start = sym.start_line.max(1);
            let end = sym.end_line.max(start);
            let header_end = sym.decl_line_or_start().clamp(start, end).min(lines.len());
            let detail_is_test = sym.detail.as_deref().is_some_and(is_rust_inline_test_attr);
            let header_is_test = !detail_is_test && {
                let lo = start.saturating_sub(1);
                lo < header_end
                    && lines[lo..header_end].iter().enumerate().any(|(idx, l)| {
                        let line_1based = lo + 1 + idx;
                        let prefix = if line_1based == header_end {
                            l.split('{').next().unwrap_or(l)
                        } else {
                            l
                        };
                        is_rust_inline_test_attr(prefix)
                    })
            };
            if detail_is_test || header_is_test {
                out.push((start, end));
            } else if !sym.children.is_empty() {
                walk(&sym.children, lines, out);
            }
        }
    }
    let mut ranges = Vec::new();
    walk(symbols, lines, &mut ranges);
    ranges
}

pub(super) fn line_in_ranges(line_num: usize, ranges: &[(usize, usize)]) -> bool {
    ranges.iter().any(|&(s, e)| line_num >= s && line_num <= e)
}

fn collect_candidate_barrel_paths(
    sp: &str,
    resolver: &ImportResolver,
    repo_root: &Path,
) -> Vec<String> {
    let mut cands = Vec::new();
    let mut push_if_exists = |rel: String| {
        if rel != sp && (resolver.contains_known_file(&rel) || repo_root.join(&rel).is_file()) {
            push_unique_str(&mut cands, rel);
        }
    };
    let ext = Path::new(sp)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let parent = sp.rsplit_once('/').map_or("", |(d, _)| d);
    match ext.as_deref() {
        Some("rs") => {
            if !parent.is_empty() {
                push_if_exists(format!("{parent}/mod.rs"));
                push_if_exists(format!("{parent}.rs"));
            }
            let mut cur = parent;
            for _ in 0..4 {
                if cur.is_empty() {
                    for root_file in ["src/lib.rs", "src/main.rs", "lib.rs", "main.rs"] {
                        push_if_exists(root_file.to_string());
                    }
                    break;
                }
                push_if_exists(format!("{cur}/lib.rs"));
                push_if_exists(format!("{cur}/main.rs"));
                push_if_exists(format!("{cur}/mod.rs"));
                cur = cur.rsplit_once('/').map_or("", |(p, _)| p);
            }
        }
        Some("ts" | "tsx" | "js" | "jsx" | "mjs" | "mts" | "cjs" | "cts") => {
            let grand = parent.rsplit_once('/').map_or("", |(d, _)| d);
            for dir in [parent, grand] {
                for idx_name in [
                    "index.ts",
                    "index.tsx",
                    "index.js",
                    "index.mjs",
                    "index.mts",
                ] {
                    let rel = if dir.is_empty() {
                        idx_name.to_string()
                    } else {
                        format!("{dir}/{idx_name}")
                    };
                    push_if_exists(rel);
                }
            }
        }
        Some("py") => {
            let grand = parent.rsplit_once('/').map_or("", |(d, _)| d);
            for dir in [parent, grand] {
                let rel = if dir.is_empty() {
                    "__init__.py".to_string()
                } else {
                    format!("{dir}/__init__.py")
                };
                push_if_exists(rel);
            }
        }
        _ => {}
    }
    cands
}

fn contains_ascii_ident(haystack: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let is_ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(ident) {
        let idx = start + rel;
        let end = idx + ident.len();
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
        while start < bytes.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

pub(super) fn expand_one_hop_barrels(
    repo_root: &Path,
    targets: &[CallerTarget],
    resolver: Option<&ImportResolver>,
    ast_analyzer: &dyn AstAnalyzer,
    workspace_engine: Option<&WorkspaceEngine>,
    deadline: Instant,
    stale: &std::sync::atomic::AtomicBool,
) -> Vec<HashSet<String>> {
    let mut effective: Vec<HashSet<String>> = targets
        .iter()
        .map(|t| t.source_paths.iter().cloned().collect())
        .collect();
    let Some(res) = resolver else {
        return effective;
    };
    if Instant::now() >= deadline {
        return effective;
    }

    let mut by_barrel: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (t_idx, target) in targets.iter().enumerate() {
        for sp in &target.source_paths {
            for cand in collect_candidate_barrel_paths(sp, res, repo_root) {
                let list = by_barrel.entry(cand).or_default();
                if !list.contains(&t_idx) {
                    list.push(t_idx);
                }
            }
        }
    }
    if by_barrel.is_empty() {
        return effective;
    }

    let ram_lookup = workspace_engine.and_then(|eng| {
        // The caller scan already synchronized this root. Only a few re-export
        // files need a live check, even when the repository has no watcher.
        let repo = eng.get_tracked_repo(repo_root)?;
        if repo.root() != canonicalize_best_effort(repo_root) {
            return None;
        }
        let state = repo.read_state();
        if !state.initialized || !state.content_loaded {
            return None;
        }
        let mut map = HashMap::new();
        for barrel_rel in by_barrel.keys() {
            if !state.has_symlinks_in_scope(barrel_rel)
                && let Some(&idx) = state.path_to_idx.get(barrel_rel)
            {
                let f = &state.files[idx];
                if f.fingerprint.len <= MAX_CALLER_FILE_BYTES
                    && let Some(ref text) = f.text
                {
                    map.insert(
                        barrel_rel.clone(),
                        (Arc::clone(text), f.fingerprint, f.stamp),
                    );
                }
            }
        }
        Some(map)
    });

    for (barrel_rel, target_indices) in by_barrel {
        if Instant::now() >= deadline {
            break;
        }
        let abs_path = canonicalize_best_effort(&repo_root.join(&barrel_rel));
        let cached = ram_lookup
            .as_ref()
            .and_then(|m| m.get(&barrel_rel))
            .and_then(|(text, fp, stamp)| {
                if *stamp != FileChangeStamp::default()
                    && FileChangeStamp::probe_regular_file(&abs_path) == Some((*fp, *stamp))
                {
                    Some((text.as_ref(), *fp))
                } else {
                    stale.store(true, Ordering::Relaxed);
                    None
                }
            });
        let Some((text_cow, fp)) = read_caller_text(&abs_path, cached, stale) else {
            continue;
        };
        if !ast_analyzer.is_supported_path(&abs_path) {
            continue;
        }
        let normalized = normalize_crlf_cow(&text_cow);
        let want = AstBundleRequest {
            symbols: true,
            noise_spans: false,
            imports: true,
        };
        let (symbols_arc, imports_arc) = if let Some(engine) = workspace_engine {
            let cb = engine.ast_cache().get_or_compute_bundle_canonical(
                &abs_path,
                fp,
                &normalized,
                ast_analyzer,
                want,
            );
            (
                cb.symbols.unwrap_or_else(|| Arc::from([])),
                cb.imports.unwrap_or_else(|| Arc::from([])),
            )
        } else {
            let bundle = ast_analyzer.analyze_bundle(&abs_path, &normalized, want);
            (Arc::from(bundle.symbols), Arc::from(bundle.imports))
        };

        let is_python_init = barrel_rel.ends_with("__init__.py");
        let is_rust = barrel_rel.ends_with(".rs");
        let mut pub_mods: HashSet<&str> = HashSet::new();
        let mut pub_mod_lines: HashSet<usize> = HashSet::new();
        if is_rust {
            for s in symbols_arc.iter() {
                if s.kind == "mod" && s.exported {
                    pub_mods.insert(s.name.as_str());
                    pub_mod_lines.insert(s.decl_line_or_start());
                }
            }
        }

        for imp in imports_arc.iter() {
            if imp.kind == "path" {
                continue;
            }
            let mod_name = imp
                .specifier
                .strip_prefix("mod ")
                .unwrap_or(imp.specifier.as_str())
                .trim();
            let mod_exported = is_rust
                && imp.kind == "mod"
                && (pub_mods.contains(mod_name) || pub_mod_lines.contains(&imp.line));
            if !(imp.is_reexport || is_python_init || mod_exported) {
                continue;
            }
            let ResolvedImport::Local(resolved_paths) = res.resolve(&barrel_rel, imp) else {
                continue;
            };
            for &t_idx in &target_indices {
                let target = &targets[t_idx];
                let rust_reexport_matches = || {
                    mod_exported
                        || imp.specifier.contains('*')
                        || !imp.specifier.contains("::")
                        || contains_ascii_ident(&imp.specifier, "self")
                        || contains_ascii_ident(&imp.specifier, &target.bare_name)
                        || target
                            .qualified_owner
                            .as_deref()
                            .is_some_and(|o| contains_ascii_ident(&imp.specifier, o))
                };
                if is_rust && !rust_reexport_matches() {
                    continue;
                }
                let matches_source = target.source_paths.iter().any(|sp| {
                    resolved_paths.iter().any(|rp| {
                        rp == sp
                            || (is_rust
                                && rp
                                    .strip_suffix("/mod.rs")
                                    .or_else(|| rp.strip_suffix(".rs"))
                                    .is_some_and(|d| sp.starts_with(&format!("{d}/"))))
                    })
                });
                if matches_source {
                    effective[t_idx].insert(barrel_rel.clone());
                }
            }
        }
    }

    effective
}
