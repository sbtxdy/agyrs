//! Tree-aware symbol filtering, ancestor preservation, and `Parent.member` / regex matching.

use agyrs_core::OutlineSymbol;
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatSymbol {
    pub kind: String,
    pub name: String,
    pub ancestors: Vec<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub decl_line: usize,
    pub depth: usize,
    pub exported: bool,
    pub has_exported_descendant: bool,
    pub has_children: bool,
    pub detail: Option<String>,
    pub fields: Vec<String>,
    /// True when this symbol directly matched active filters; false when kept only as
    /// structural ancestor context for a matched descendant.
    pub is_match: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct KindFilter {
    allowed: HashSet<String>,
}

impl KindFilter {
    pub(crate) fn compile(raw: Option<&[String]>) -> Result<Option<Self>, String> {
        let Some(items) = raw else {
            return Ok(None);
        };
        let mut allowed = HashSet::new();
        for item in items {
            for part in item.split(',') {
                let token = part.trim().to_ascii_lowercase();
                if token.is_empty() {
                    continue;
                }
                if !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'@'))
                {
                    return Err(format!(
                        "invalid symbol kind '{token}' in 'kinds' (use comma-separated kind names like 'struct,enum,fn,method')"
                    ));
                }
                expand_kind_synonyms(&token, &mut allowed);
            }
        }
        if allowed.is_empty() {
            return Err(
                "'kinds' must contain at least one symbol kind (e.g. 'struct,enum,fn,method')"
                    .to_string(),
            );
        }
        Ok(Some(Self { allowed }))
    }

    pub(crate) fn matches(&self, sym_kind: &str) -> bool {
        self.allowed.contains(&sym_kind.to_ascii_lowercase())
    }
}

fn expand_kind_synonyms(token: &str, out: &mut HashSet<String>) {
    match token {
        "callable" => out.extend(
            ["fn", "function", "method", "test", "constructor", "lambda"].map(str::to_owned),
        ),
        "parameter" => {
            out.insert("param".to_string());
        }
        "fn" | "func" | "function" | "def" => {
            out.insert("fn".to_string());
            out.insert("function".to_string());
        }
        "mod" | "module" => {
            out.insert("mod".to_string());
            out.insert("module".to_string());
        }
        "const" | "constant" => {
            out.insert("const".to_string());
        }
        "var" | "variable" | "let" => {
            out.insert("var".to_string());
        }
        "iface" | "interface" => {
            out.insert("interface".to_string());
        }
        "reexport" | "re-export" => {
            out.insert("reexport".to_string());
        }
        other => {
            out.insert(other.to_string());
        }
    }
}

impl FlatSymbol {
    pub(crate) fn is_public_api(&self) -> bool {
        self.exported || self.has_exported_descendant
    }

    pub(crate) fn parent_name(&self) -> Option<&str> {
        self.ancestors.last().map(String::as_str)
    }
}

pub(crate) fn count_symbols(symbols: &[OutlineSymbol]) -> usize {
    symbols.iter().map(|s| 1 + count_symbols(&s.children)).sum()
}

pub(crate) fn count_methods(
    symbols: &[OutlineSymbol],
    exported_only: bool,
    filter: Option<&SymbolFilter>,
) -> usize {
    if filter.is_some() {
        let methods = KindFilter {
            allowed: HashSet::from(["method".to_string()]),
        };
        return filter_and_flatten_symbols(symbols, exported_only, filter, Some(&methods))
            .iter()
            .filter(|sym| sym.is_match)
            .count();
    }
    symbols
        .iter()
        .map(|sym| {
            let matches =
                (!exported_only || sym.exported) && sym.kind.eq_ignore_ascii_case("method");
            usize::from(matches) + count_methods(&sym.children, exported_only, None)
        })
        .sum()
}

const MAX_AVAILABLE_KINDS_HINT: usize = 12;

/// Collects distinct symbol kinds present before applying `KindFilter`, honoring active
/// export and symbol filter constraints.
pub(crate) fn collect_available_kinds_into(
    symbols: &[OutlineSymbol],
    exported_only: bool,
    filter: Option<&SymbolFilter>,
    out: &mut BTreeSet<String>,
) {
    let flat = filter_and_flatten_symbols(symbols, exported_only, filter, None);
    for sym in flat {
        if sym.is_match && !sym.kind.is_empty() {
            out.insert(sym.kind);
        }
    }
}

pub(crate) fn format_available_kinds(kinds: &BTreeSet<String>) -> Option<String> {
    if kinds.is_empty() {
        return None;
    }
    let total = kinds.len();
    if total <= MAX_AVAILABLE_KINDS_HINT {
        Some(kinds.iter().cloned().collect::<Vec<_>>().join(", "))
    } else {
        let shown = kinds
            .iter()
            .take(MAX_AVAILABLE_KINDS_HINT)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "{shown}, ... (+{} more)",
            total - MAX_AVAILABLE_KINDS_HINT
        ))
    }
}

pub const MAX_SYMBOLS_FILTER: usize = 40;

pub(crate) enum ExactSymbolSpec {
    Name(String),
    TopLevelName(String),
    Qualified {
        raw_lower: String,
        segments: Vec<String>,
    },
}

pub(crate) enum SymbolFilter {
    Regex(Regex),
    Substring(String),
    AnySubstring(Vec<String>),
    ExactList(Vec<ExactSymbolSpec>),
    TopLevel(String),
    QualifiedPath {
        raw_lower: String,
        segments: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchRank {
    None = 0,
    SubstrBoth = 1,
    SubstrAncestorExactLeaf = 2,
    ExactAncestorSubstrLeaf = 3,
    ExactBoth = 4,
}

impl SymbolFilter {
    pub(crate) fn compile_request(
        raw_filter: Option<&str>,
        raw_symbols: Option<&[String]>,
    ) -> Result<(Option<String>, Option<Self>), String> {
        let trimmed_filter = raw_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let cleaned_symbols: Vec<String> = raw_symbols
            .unwrap_or(&[])
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if trimmed_filter.is_some() && !cleaned_symbols.is_empty() {
            return Err(
                "do not combine 'symbols' with 'filter'; use 'symbols' for exact multi-symbol selection or 'filter' for substring/regex matching."
                    .to_string(),
            );
        }
        if !cleaned_symbols.is_empty() {
            if cleaned_symbols.len() > MAX_SYMBOLS_FILTER {
                return Err(format!(
                    "'symbols' must contain 1 to {MAX_SYMBOLS_FILTER} non-empty symbol names."
                ));
            }
            let specs = cleaned_symbols
                .iter()
                .map(|item| {
                    if let Some(top) = parse_top_level_symbol(item) {
                        ExactSymbolSpec::TopLevelName(top.to_string())
                    } else if let Some(segments) = parse_qualified_path(item) {
                        ExactSymbolSpec::Qualified {
                            raw_lower: item.to_lowercase(),
                            segments,
                        }
                    } else {
                        ExactSymbolSpec::Name(item.clone())
                    }
                })
                .collect();
            let display = cleaned_symbols.join(", ");
            return Ok((Some(display), Some(Self::ExactList(specs))));
        }
        let matcher = Self::compile(trimmed_filter.as_deref())?;
        Ok((trimmed_filter, matcher))
    }

    pub(crate) fn compile(raw: Option<&str>) -> Result<Option<Self>, String> {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };

        if trimmed.starts_with('/') {
            if let Some((pattern, flags)) = parse_slash_regex(trimmed) {
                return build_regex_with_flags(pattern, flags).map(|re| Some(Self::Regex(re)));
            }
            return Ok(Some(Self::Substring(trimmed.to_lowercase())));
        }

        if let Some(top) = parse_top_level_symbol(trimmed)
            && !has_non_dot_regex_metachar(top)
        {
            return Ok(Some(Self::TopLevel(top.to_lowercase())));
        }

        if let Some(segments) = parse_qualified_path(trimmed) {
            return Ok(Some(Self::QualifiedPath {
                raw_lower: trimmed.to_lowercase(),
                segments,
            }));
        }

        if let Some(terms) = parse_bare_alternation(trimmed) {
            return Ok(Some(Self::AnySubstring(terms)));
        }

        Ok(Some(Self::Substring(trimmed.to_lowercase())))
    }

    fn rank(&self, ancestors: &[&str], sym: &OutlineSymbol) -> MatchRank {
        fn matches_any_field(sym: &OutlineSymbol, mut pred: impl FnMut(&str) -> bool) -> MatchRank {
            let combined = format!("{} {}", sym.kind, sym.name);
            if pred(&sym.name) || pred(&combined) || sym.detail.as_deref().is_some_and(pred) {
                MatchRank::ExactBoth
            } else {
                MatchRank::None
            }
        }
        match self {
            Self::Regex(re) => matches_any_field(sym, |s| re.is_match(s)),
            Self::Substring(needle) => {
                matches_any_field(sym, |s| s.to_lowercase().contains(needle))
            }
            Self::AnySubstring(needles) => matches_any_field(sym, |s| {
                let lower = s.to_lowercase();
                needles.iter().any(|needle| lower.contains(needle))
            }),
            Self::ExactList(specs) => {
                if specs.iter().any(|spec| match spec {
                    ExactSymbolSpec::Name(exact) => exact_leaf_name_matches(&sym.name, exact),
                    ExactSymbolSpec::TopLevelName(exact) => {
                        is_bare_top_level_symbol(ancestors, &sym.name)
                            && exact_leaf_name_matches(&sym.name, exact)
                    }
                    ExactSymbolSpec::Qualified {
                        raw_lower,
                        segments,
                    } => {
                        rank_qualified_match(ancestors, sym, raw_lower, segments)
                            == MatchRank::ExactBoth
                    }
                }) {
                    MatchRank::ExactBoth
                } else {
                    MatchRank::None
                }
            }
            Self::TopLevel(needle_lower) => {
                if !is_bare_top_level_symbol(ancestors, &sym.name) {
                    MatchRank::None
                } else if seg_matches_exact(&sym.name, needle_lower) {
                    MatchRank::ExactBoth
                } else if seg_matches_substr(&sym.name, needle_lower) {
                    MatchRank::SubstrBoth
                } else {
                    MatchRank::None
                }
            }
            Self::QualifiedPath {
                raw_lower,
                segments,
            } => rank_qualified_match(ancestors, sym, raw_lower, segments),
        }
    }
}

#[derive(Clone, Copy)]
struct FilterSpec<'a> {
    exported_only: bool,
    filter: Option<&'a SymbolFilter>,
    kind_filter: Option<&'a KindFilter>,
    min_rank: MatchRank,
}

pub(crate) fn filter_and_flatten_symbols(
    symbols: &[OutlineSymbol],
    exported_only: bool,
    filter: Option<&SymbolFilter>,
    kind_filter: Option<&KindFilter>,
) -> Vec<FlatSymbol> {
    let min_rank = match filter {
        Some(f @ (SymbolFilter::QualifiedPath { .. } | SymbolFilter::TopLevel(_))) => {
            let mut ancestors = Vec::new();
            let best = max_match_rank(symbols, exported_only, f, kind_filter, &mut ancestors);
            if best == MatchRank::None {
                return Vec::new();
            }
            best
        }
        Some(_) => MatchRank::SubstrBoth,
        None => MatchRank::None,
    };

    let spec = FilterSpec {
        exported_only,
        filter,
        kind_filter,
        min_rank,
    };
    let mut out = Vec::with_capacity(symbols.len());
    let mut ancestors = Vec::new();
    filter_flatten_into(symbols, 0, spec, &mut ancestors, &mut out);
    out
}

fn max_match_rank<'a>(
    symbols: &'a [OutlineSymbol],
    exported_only: bool,
    filter: &SymbolFilter,
    kind_filter: Option<&KindFilter>,
    ancestors: &mut Vec<&'a str>,
) -> MatchRank {
    let mut best = MatchRank::None;
    for sym in symbols {
        let child_best = if !sym.children.is_empty() {
            ancestors.push(&sym.name);
            let res = max_match_rank(&sym.children, exported_only, filter, kind_filter, ancestors);
            ancestors.pop();
            res
        } else {
            MatchRank::None
        };
        if child_best > best {
            best = child_best;
        }
        if (!exported_only || sym.exported) && kind_filter.is_none_or(|kf| kf.matches(&sym.kind)) {
            let r = filter.rank(ancestors, sym);
            if r > best {
                best = r;
            }
        }
    }
    best
}

fn filter_flatten_into<'a>(
    symbols: &'a [OutlineSymbol],
    depth: usize,
    spec: FilterSpec<'_>,
    ancestors: &mut Vec<&'a str>,
    out: &mut Vec<FlatSymbol>,
) -> (bool, bool) {
    let mut any_kept = false;
    let mut any_exported = false;

    let default_view = spec.filter.is_none() && spec.kind_filter.is_none();
    for sym in symbols {
        // Preserve parameter symbols for explicit queries and source lookup.
        if default_view && depth > 0 && sym.kind == "param" {
            continue;
        }
        let fold_dependencies = default_view
            && sym.kind == "table"
            && sym.children.len() > 12
            && matches!(
                sym.name.rsplit('.').next(),
                Some("dependencies" | "dev-dependencies" | "build-dependencies")
            )
            && sym.children.iter().all(|child| child.kind == "key");
        let sym_end = sym.end_line.max(sym.start_line);
        let decl_line = sym.decl_line_or_start();
        let passes_export = !spec.exported_only || sym.exported;
        let passes_kind = spec.kind_filter.is_none_or(|kf| kf.matches(&sym.kind));
        let passes_filter = match spec.filter {
            Some(f) => f.rank(ancestors, sym) >= spec.min_rank,
            None => true,
        };
        let self_match = passes_export && passes_kind && passes_filter;

        let insert_idx = out.len();
        out.push(FlatSymbol {
            kind: sym.kind.clone(),
            name: sym.name.clone(),
            ancestors: ancestors.iter().map(|&s| s.to_owned()).collect(),
            start_line: sym.start_line,
            end_line: sym_end,
            decl_line,
            depth,
            exported: sym.exported,
            has_exported_descendant: false,
            has_children: !sym.children.is_empty(),
            detail: if fold_dependencies {
                Some(format!("{} dependencies", sym.children.len()))
            } else {
                sym.detail.clone()
            },
            fields: sym.fields.clone(),
            is_match: self_match,
        });

        let (child_kept, child_exported) = if fold_dependencies {
            (false, true)
        } else if sym.children.is_empty() {
            (false, false)
        } else {
            ancestors.push(&sym.name);
            let res = filter_flatten_into(&sym.children, depth + 1, spec, ancestors, out);
            ancestors.pop();
            res
        };

        if self_match || child_kept {
            out[insert_idx].has_exported_descendant = child_exported;
            any_kept = true;
            if sym.exported || child_exported {
                any_exported = true;
            }
        } else {
            out.truncate(insert_idx);
        }
    }

    (any_kept, any_exported)
}

fn has_unescaped_slash(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut in_class = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'[' if !in_class => {
                in_class = true;
                i += 1;
            }
            b']' if in_class => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => return true,
            _ => i += 1,
        }
    }
    false
}

fn parse_slash_regex(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix('/')?;
    let last_slash = rest.rfind('/')?;
    if last_slash == 0 {
        return None;
    }
    let pattern = &rest[..last_slash];
    if has_unescaped_slash(pattern) {
        return None;
    }
    let flags = &rest[last_slash + 1..];
    let mut seen_mask = 0u8;
    for b in flags.bytes() {
        let bit = match b {
            b'i' => 1,
            b'm' => 2,
            b's' => 4,
            b'u' => 8,
            b'x' => 16,
            _ => return None,
        };
        if seen_mask & bit != 0 {
            return None;
        }
        seen_mask |= bit;
    }
    if !flags.is_empty() && flags != "i" && !has_non_dot_regex_metachar(pattern) {
        return None;
    }
    Some((pattern, flags))
}

fn build_regex_with_flags(pattern: &str, flags: &str) -> Result<Regex, String> {
    let mut case_insensitive = flags.is_empty();
    let mut multi_line = false;
    let mut dot_matches_new_line = false;
    let mut ignore_whitespace = false;

    for ch in flags.chars() {
        match ch {
            'i' => case_insensitive = true,
            'm' => multi_line = true,
            's' => dot_matches_new_line = true,
            'x' => ignore_whitespace = true,
            'u' => {}
            _ => {
                return Err(format!(
                    "invalid regex flag '{ch}' in filter '/{pattern}/{flags}' (supported flags: i, m, s, u, x)"
                ));
            }
        }
    }

    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .multi_line(multi_line)
        .dot_matches_new_line(dot_matches_new_line)
        .ignore_whitespace(ignore_whitespace)
        .build()
        .map_err(|e| format!("invalid regex in filter '/{pattern}/{flags}': {e}"))
}

fn has_non_dot_regex_metachar(s: &str) -> bool {
    s.bytes().any(|b| {
        matches!(
            b,
            b'|' | b'^'
                | b'$'
                | b'*'
                | b'+'
                | b'?'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'\\'
        )
    })
}

fn parse_bare_alternation(raw: &str) -> Option<Vec<String>> {
    if !raw.contains('|') {
        return None;
    }
    if raw.bytes().any(|b| {
        matches!(
            b,
            b'^' | b'$'
                | b'*'
                | b'+'
                | b'?'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'\\'
                | b'.'
                | b'#'
                | b'<'
                | b'>'
                | b' '
                | b'\t'
        )
    }) || raw.contains("->")
    {
        return None;
    }
    let parts: Vec<String> = raw.split('|').map(str::to_lowercase).collect();
    (parts.len() >= 2 && parts.iter().all(|p| !p.is_empty())).then_some(parts)
}

fn split_qualified_delim(raw: &str, reject_empty: bool) -> Option<Vec<&str>> {
    let bytes = raw.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let step = if bytes[i] == b'.' {
            1
        } else if bytes[i] == b':' && bytes.get(i + 1) == Some(&b':') {
            2
        } else {
            i += 1;
            continue;
        };
        let seg = raw[start..i].trim();
        if seg.is_empty() {
            if reject_empty {
                return None;
            }
        } else {
            parts.push(seg);
        }
        i += step;
        start = i;
    }
    let tail = raw[start..].trim();
    if tail.is_empty() {
        if reject_empty {
            return None;
        }
    } else {
        parts.push(tail);
    }
    Some(parts)
}

fn parse_top_level_symbol(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix("::")?.trim();
    if rest.is_empty() || rest.contains("::") || rest.contains('.') {
        return None;
    }
    Some(rest)
}

pub(crate) fn is_bare_top_level_symbol(ancestors: &[&str], sym_name: &str) -> bool {
    ancestors.is_empty() && split_symbol_path_parts(sym_name).len() == 1
}

fn parse_qualified_path(raw: &str) -> Option<Vec<String>> {
    if raw.starts_with('/') || has_non_dot_regex_metachar(raw) {
        return None;
    }
    if !raw.contains("::") && !raw.contains('.') {
        return None;
    }
    let parts = split_qualified_delim(raw, true)?;
    (parts.len() >= 2).then(|| parts.into_iter().map(str::to_lowercase).collect())
}

fn split_symbol_path_parts(name: &str) -> Vec<&str> {
    if name.starts_with('(')
        && let Some((recv, method)) = name.rsplit_once(')')
    {
        let recv_head = recv.trim_start_matches('(');
        let recv_no_gen = recv_head.split('[').next().unwrap_or(recv_head);
        let recv_ty = recv_no_gen
            .split_whitespace()
            .next_back()
            .unwrap_or("")
            .trim_start_matches(['*', '&'])
            .trim();
        let method_name = method.trim();
        if !recv_ty.is_empty() && !method_name.is_empty() {
            return vec![recv_ty, method_name];
        }
    }
    if name.contains(" for ") || (!name.contains("::") && !name.contains('.')) {
        return vec![name];
    }
    let parts = split_qualified_delim(name, false).unwrap_or_default();
    if parts.is_empty() { vec![name] } else { parts }
}

fn strip_generic_and_last_path_seg(lower: &str) -> &str {
    let no_gen = lower.split('<').next().unwrap_or(lower).trim();
    no_gen
        .rsplit("::")
        .next()
        .unwrap_or(no_gen)
        .rsplit('.')
        .next()
        .unwrap_or(no_gen)
        .trim()
}

fn exact_leaf_name_matches(candidate: &str, exact: &str) -> bool {
    if candidate == exact {
        return true;
    }
    let parts = split_symbol_path_parts(candidate);
    let leaf = parts.last().copied().unwrap_or(candidate);
    if leaf == exact {
        return true;
    }
    let no_gen = leaf.split('<').next().unwrap_or(leaf).trim();
    no_gen == exact
}

fn seg_matches_exact(candidate: &str, needle_lower: &str) -> bool {
    let lower = candidate.to_lowercase();
    if lower == needle_lower {
        return true;
    }
    let base = lower.split('<').next().unwrap_or(&lower).trim();
    if base == needle_lower {
        return true;
    }
    if let Some((tr, ty)) = lower.split_once(" for ") {
        let tr_base = strip_generic_and_last_path_seg(tr);
        let ty_base = strip_generic_and_last_path_seg(ty);
        if tr_base == needle_lower || ty_base == needle_lower {
            return true;
        }
    }
    false
}

fn seg_matches_substr(candidate: &str, needle_lower: &str) -> bool {
    candidate.to_lowercase().contains(needle_lower)
}

fn match_ancestor_chain(
    ancestors: &[&str],
    needles: &[String],
    matcher: impl Fn(&str, &str) -> bool,
) -> bool {
    if needles.is_empty() || ancestors.len() < needles.len() {
        return false;
    }
    let mut idx = 0usize;
    for &anc in ancestors {
        if matcher(anc, &needles[idx]) {
            idx += 1;
            if idx == needles.len() {
                return true;
            }
        }
    }
    false
}

fn exact_qualified_chain_matches(ancestors: &[&str], sym_name: &str, raw_lower: &str) -> bool {
    if ancestors.is_empty() || raw_lower.is_empty() {
        return false;
    }
    let Some((_, raw_leaf)) = raw_lower.rsplit_once("::") else {
        return false;
    };
    let sym_lower = sym_name.to_lowercase();
    if raw_leaf != sym_lower {
        return false;
    }
    let mut suffix = sym_lower;
    for &anc in ancestors.iter().rev() {
        suffix = format!("{}::{suffix}", anc.to_lowercase());
        if suffix == raw_lower {
            return true;
        }
    }
    false
}

fn rank_qualified_match(
    ancestors: &[&str],
    sym: &OutlineSymbol,
    raw_lower: &str,
    segments: &[String],
) -> MatchRank {
    if !raw_lower.is_empty()
        && (sym.name.to_lowercase() == raw_lower
            || exact_qualified_chain_matches(ancestors, &sym.name, raw_lower))
    {
        return MatchRank::ExactBoth;
    }
    let mut expanded_ancs: Vec<&str> = Vec::with_capacity(ancestors.len() + 2);
    for &anc in ancestors {
        expanded_ancs.extend(split_symbol_path_parts(anc));
    }
    let sym_parts = split_symbol_path_parts(&sym.name);
    let leaf = if sym_parts.len() > 1 {
        expanded_ancs.extend_from_slice(&sym_parts[..sym_parts.len() - 1]);
        sym_parts[sym_parts.len() - 1]
    } else {
        sym.name.as_str()
    };

    let anc_needles = &segments[..segments.len() - 1];
    let leaf_needle = &segments[segments.len() - 1];

    let exact_anc = match_ancestor_chain(&expanded_ancs, anc_needles, seg_matches_exact);
    let exact_leaf = seg_matches_exact(leaf, leaf_needle);
    if exact_anc && exact_leaf {
        return MatchRank::ExactBoth;
    }

    let substr_leaf = exact_leaf || seg_matches_substr(leaf, leaf_needle);
    if exact_anc && substr_leaf {
        return MatchRank::ExactAncestorSubstrLeaf;
    }

    let substr_anc =
        exact_anc || match_ancestor_chain(&expanded_ancs, anc_needles, seg_matches_substr);
    if substr_anc && exact_leaf {
        return MatchRank::SubstrAncestorExactLeaf;
    }
    if substr_anc && substr_leaf {
        return MatchRank::SubstrBoth;
    }

    if !raw_lower.is_empty()
        && sym
            .detail
            .as_deref()
            .is_some_and(|d| d.to_lowercase().contains(raw_lower))
    {
        return MatchRank::SubstrBoth;
    }
    MatchRank::None
}

#[cfg(test)]
mod qualified_chain_tests {
    use super::*;

    fn sym(name: &str, kind: &str, children: Vec<OutlineSymbol>) -> OutlineSymbol {
        OutlineSymbol {
            name: name.to_string(),
            kind: kind.to_string(),
            start_line: 1,
            end_line: 10,
            decl_line: 0,
            name_position: None,
            exported: true,
            inline_test: false,
            detail: None,
            fields: Vec::new(),
            children,
        }
    }

    #[test]
    fn qualified_exact_match_preserves_nested_and_path_qualified_trait_impls() {
        let tree = vec![
            sym(
                "Display for Foo",
                "impl",
                vec![sym("fmt", "method", vec![sym("helper", "fn", vec![])])],
            ),
            sym(
                "inner",
                "mod",
                vec![sym(
                    "std::fmt::Display for Bar",
                    "impl",
                    vec![sym("fmt", "method", vec![sym("helper", "fn", vec![])])],
                )],
            ),
        ];

        for query in [
            "Display for Foo::fmt::helper",
            "inner::std::fmt::Display for Bar::fmt",
            "std::fmt::Display for Bar::fmt",
            "inner::std::fmt::Display for Bar::fmt::helper",
        ] {
            let names = [query.to_string()];
            let (_, filter) =
                SymbolFilter::compile_request(None, Some(names.as_slice())).expect("compile");
            let flat = filter_and_flatten_symbols(&tree, false, filter.as_ref(), None);
            let hits: Vec<_> = flat.iter().filter(|s| s.is_match).collect();
            assert_eq!(hits.len(), 1, "query={query:?} hits={hits:?}");
        }
    }
}
