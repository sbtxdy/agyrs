use agyrs_core::{AstAnalyzer, OutlineSymbol};
use std::path::Path;

fn utf16_col_to_byte_col(line_text: &str, utf16_col: usize) -> usize {
    let mut acc = 0usize;
    for (idx, ch) in line_text.char_indices() {
        if acc >= utf16_col {
            return idx;
        }
        let units = ch.len_utf16();
        if acc.saturating_add(units) > utf16_col {
            return idx;
        }
        acc += units;
    }
    line_text.len()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn find_symbol_word_in_line(line: &str, sym: &str) -> Option<usize> {
    if sym.is_empty() {
        return None;
    }
    let bytes = line.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = line[start..].find(sym) {
        let idx = start + rel;
        let end = idx + sym.len();
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return Some(idx);
        }
        start = idx + line[idx..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn split_qualified_symbol(target: &str) -> (Option<&str>, &str) {
    let split = match (target.rfind("::"), target.rfind('.')) {
        (Some(c), Some(d)) if c > d => Some((&target[..c], &target[c + 2..])),
        (Some(c), Some(d)) if d > c => Some((&target[..d], &target[d + 1..])),
        (Some(c), None) => Some((&target[..c], &target[c + 2..])),
        (None, Some(d)) => Some((&target[..d], &target[d + 1..])),
        _ => None,
    };
    if let Some((parent, member)) = split {
        let p = parent.trim();
        let m = member.trim();
        if !p.is_empty() && !m.is_empty() {
            return (Some(p), m);
        }
    }
    (None, target)
}

fn split_go_receiver_method(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix('(')?;
    let (recv, method) = rest.rsplit_once(')')?;
    let recv_no_gen = recv.split('[').next().unwrap_or(recv);
    let recv_ty = recv_no_gen
        .split_whitespace()
        .next_back()?
        .trim_start_matches(['*', '&'])
        .trim();
    let method_name = method.trim();
    (!recv_ty.is_empty() && !method_name.is_empty()).then_some((recv_ty, method_name))
}

fn strip_generics(s: &str) -> &str {
    let trimmed = s.trim();
    let cut = trimmed.find(['<', '[']).unwrap_or(trimmed.len());
    trimmed[..cut].trim()
}

fn split_type_segments(s: &str) -> Vec<&str> {
    strip_generics(s)
        .split("::")
        .flat_map(|seg| seg.split('.'))
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect()
}

fn parent_matches(container: &str, want_parent: &str) -> bool {
    let c = container.trim();
    let w = want_parent.trim();
    if c.is_empty() || w.is_empty() {
        return false;
    }
    if c == w {
        return true;
    }
    if let Some((tr, ty)) = c.split_once(" for ") {
        return parent_matches(ty, w) || parent_matches(tr, w);
    }
    if w.contains(['<', '[']) {
        return c
            .strip_suffix(w)
            .is_some_and(|prefix| prefix.ends_with("::") || prefix.ends_with('.'));
    }
    if strip_generics(c) == strip_generics(w) {
        return true;
    }
    let c_segs = split_type_segments(c);
    let w_segs = split_type_segments(w);
    !w_segs.is_empty() && c_segs.len() >= w_segs.len() && c_segs.ends_with(&w_segs)
}

fn ancestors_match_parent(
    ancestors: &[String],
    inline_parent: Option<&str>,
    want_parent: &str,
) -> bool {
    let mut chain: Vec<&str> = ancestors.iter().map(String::as_str).collect();
    if let Some(p) = inline_parent {
        chain.push(p);
    }
    let Some(&last) = chain.last() else {
        return false;
    };
    if parent_matches(last, want_parent) {
        return true;
    }
    let w_segs = split_type_segments(want_parent);
    w_segs.len() > 1
        && chain.len() >= w_segs.len()
        && chain[chain.len() - w_segs.len()..]
            .iter()
            .zip(&w_segs)
            .all(|(c, w)| parent_matches(c, w))
}

fn find_outline_decl_line_in(
    symbols: &[OutlineSymbol],
    ancestors: &mut Vec<String>,
    parent_opt: Option<&str>,
    member: &str,
    raw_target: &str,
) -> Option<usize> {
    for sym in symbols {
        let matched = if let Some(want_parent) = parent_opt {
            if sym.name == raw_target {
                true
            } else if let Some((recv_ty, go_method)) = split_go_receiver_method(&sym.name) {
                go_method == member && ancestors_match_parent(ancestors, Some(recv_ty), want_parent)
            } else if let (Some(sym_parent), sym_member) = split_qualified_symbol(&sym.name) {
                sym_member == member
                    && ancestors_match_parent(ancestors, Some(sym_parent), want_parent)
            } else {
                sym.name == member && ancestors_match_parent(ancestors, None, want_parent)
            }
        } else {
            let short = raw_target.rsplit("::").next().unwrap_or(raw_target);
            let short = short.rsplit('.').next().unwrap_or(short);
            sym.name == raw_target
                || sym.name == short
                || split_go_receiver_method(&sym.name).is_some_and(|(_, m)| m == short)
                || split_qualified_symbol(&sym.name).1 == short
        };
        if matched {
            return Some(sym.decl_line_or_start());
        }
        if !sym.children.is_empty() {
            ancestors.push(sym.name.clone());
            let nested =
                find_outline_decl_line_in(&sym.children, ancestors, parent_opt, member, raw_target);
            ancestors.pop();
            if nested.is_some() {
                return nested;
            }
        }
    }
    None
}

fn find_outline_decl_line(symbols: &[OutlineSymbol], target: &str) -> Option<usize> {
    let (parent_opt, member) = split_qualified_symbol(target);
    let mut ancestors = Vec::new();
    find_outline_decl_line_in(symbols, &mut ancestors, parent_opt, member, target)
}

fn find_qualified_member_in_line(
    line: &str,
    parent: &str,
    member: &str,
    prefer_colon: bool,
) -> Option<usize> {
    let seps = if prefer_colon {
        ["::", "."]
    } else {
        [".", "::"]
    };
    for sep in seps {
        let pattern = format!("{parent}{sep}{member}");
        if let Some(start) = find_symbol_word_in_line(line, &pattern) {
            return Some(start + parent.len() + sep.len());
        }
    }
    None
}

fn identifier_at(line: &str, byte_col: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut idx = byte_col.min(bytes.len().saturating_sub(1));
    if !is_ident_byte(bytes[idx]) && idx > 0 && is_ident_byte(bytes[idx - 1]) {
        idx -= 1;
    }
    if !is_ident_byte(bytes[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some(line[start..end].to_string())
}

pub(crate) fn resolve_pos0(
    file: &Path,
    content: &str,
    line_1based: Option<usize>,
    char_0based_utf16: Option<usize>,
    symbol: Option<&str>,
    analyzer: &dyn AstAnalyzer,
) -> Result<((u32, u32), Option<String>), String> {
    let lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.is_empty() {
        return Err(format!("Error: '{}' is empty.", file.display()));
    }

    if let Some(line1) = line_1based {
        if line1 == 0 || line1 > lines.len() {
            return Err(format!(
                "Error: line {line1} out of range (1..={}) in '{}'.",
                lines.len(),
                file.display()
            ));
        }
        let line_text = lines[line1 - 1];
        let byte_col = if let Some(ch) = char_0based_utf16 {
            utf16_col_to_byte_col(line_text, ch)
        } else if let Some(sym) = symbol {
            let (parent_opt, member) = split_qualified_symbol(sym);
            let found = if let Some(parent) = parent_opt {
                find_qualified_member_in_line(line_text, parent, member, sym.contains("::"))
                    .or_else(|| find_symbol_word_in_line(line_text, member))
                    .or_else(|| find_symbol_word_in_line(line_text, sym))
            } else {
                find_symbol_word_in_line(line_text, member)
                    .or_else(|| find_symbol_word_in_line(line_text, sym))
            };
            found.ok_or_else(|| {
                format!(
                    "Error: symbol '{sym}' not found on line {line1} of '{}'.",
                    file.display()
                )
            })?
        } else {
            line_text
                .char_indices()
                .find(|(_, c)| !c.is_whitespace())
                .map_or(0, |(idx, _)| idx)
        };
        let detected = symbol
            .map(str::to_string)
            .or_else(|| identifier_at(line_text, byte_col));
        return Ok((
            (
                u32::try_from(line1 - 1).unwrap_or(u32::MAX),
                u32::try_from(byte_col).unwrap_or(u32::MAX),
            ),
            detected,
        ));
    }

    let sym = symbol.ok_or_else(|| {
        "Error: provide either 1-based 'line' (with optional 0-based 'character') or 'symbol'."
            .to_string()
    })?;
    let (parent_opt, member) = split_qualified_symbol(sym);
    let ast_symbols = analyzer.extract_symbols_from_str(file, content);
    if let Some(decl_line) = find_outline_decl_line(&ast_symbols, sym)
        && decl_line >= 1
        && decl_line <= lines.len()
        && let Some(col) = find_symbol_word_in_line(lines[decl_line - 1], member)
    {
        return Ok((
            (
                u32::try_from(decl_line - 1).unwrap_or(u32::MAX),
                u32::try_from(col).unwrap_or(u32::MAX),
            ),
            Some(sym.to_string()),
        ));
    }

    for (idx, line_text) in lines.iter().enumerate() {
        let hit = if let Some(parent) = parent_opt {
            find_qualified_member_in_line(line_text, parent, member, sym.contains("::"))
        } else {
            find_symbol_word_in_line(line_text, sym)
        };
        if let Some(col) = hit {
            return Ok((
                (
                    u32::try_from(idx).unwrap_or(u32::MAX),
                    u32::try_from(col).unwrap_or(u32::MAX),
                ),
                Some(sym.to_string()),
            ));
        }
    }

    Err(format!(
        "Error: symbol '{sym}' not found in '{}'; pass explicit 1-based 'line' and 0-based 'character'.",
        file.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_outline::TreeSitterAstAnalyzer;

    #[test]
    fn resolve_pos0_locates_qualified_impl_methods_and_trait_impls() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("sample.rs");
        let src = "\
pub struct LspManager<T>(T);
impl<T> LspManager<T> {
    pub fn warmup_at(&self) {}
}
pub trait Runner {
    fn run(&self);
}
pub struct Alpha;
pub struct Beta;
impl Alpha {
    pub fn run(&self) {}
}
impl Runner for Beta {
    fn run(&self) {}
}
";
        let (pos_mgr, _) = resolve_pos0(
            file,
            src,
            None,
            None,
            Some("LspManager::warmup_at"),
            &analyzer,
        )
        .expect("locate LspManager::warmup_at");
        assert_eq!(pos_mgr, (2, "    pub fn ".len() as u32));

        let (pos_alpha, _) = resolve_pos0(file, src, None, None, Some("Alpha::run"), &analyzer)
            .expect("locate Alpha::run");
        assert_eq!(pos_alpha, (10, "    pub fn ".len() as u32));

        let (pos_beta, _) = resolve_pos0(file, src, None, None, Some("Beta::run"), &analyzer)
            .expect("locate Beta::run via Trait for Beta");
        assert_eq!(pos_beta, (13, "    fn ".len() as u32));

        let (pos_trait, _) = resolve_pos0(file, src, None, None, Some("Runner::run"), &analyzer)
            .expect("locate Runner::run");
        assert_eq!(pos_trait, (5, "    fn ".len() as u32));

        let (pos_line, _) = resolve_pos0(
            file,
            src,
            Some(3),
            None,
            Some("LspManager::warmup_at"),
            &analyzer,
        )
        .expect("line + qualified symbol");
        assert_eq!(pos_line, (2, "    pub fn ".len() as u32));
    }

    #[test]
    fn resolve_pos0_qualified_callsite_column_and_rejection_without_container() {
        let analyzer = TreeSitterAstAnalyzer;
        let file = Path::new("caller.rs");
        let src = "\
pub fn run() {}
fn caller() {
    Alpha::run(); Beta::run();
}
";
        let (pos_beta, _) = resolve_pos0(file, src, None, None, Some("Beta::run"), &analyzer)
            .expect("locate Beta::run callsite");
        let expected_col = "    Alpha::run(); Beta::".len() as u32;
        assert_eq!(pos_beta, (2, expected_col));

        let (pos_line, _) = resolve_pos0(file, src, Some(3), None, Some("Beta::run"), &analyzer)
            .expect("line + Beta::run callsite");
        assert_eq!(pos_line, (2, expected_col));

        let err = resolve_pos0(file, src, None, None, Some("Gamma::run"), &analyzer)
            .expect_err("Gamma::run must not match unrelated run()");
        assert!(err.contains("Gamma::run"), "{err}");
    }

    #[test]
    fn split_qualified_and_go_receiver_and_parent_matches() {
        assert_eq!(
            split_qualified_symbol("crate::lsp::LspManager::warmup_at"),
            (Some("crate::lsp::LspManager"), "warmup_at")
        );
        assert_eq!(
            split_qualified_symbol("Server.Start"),
            (Some("Server"), "Start")
        );
        assert_eq!(split_qualified_symbol("::top_fn"), (None, "::top_fn"));
        assert_eq!(split_qualified_symbol("Foo::"), (None, "Foo::"));

        assert!(parent_matches("LspManager<T>", "LspManager"));
        assert!(parent_matches("Trait for LspManager", "LspManager"));
        assert!(parent_matches(
            "crate::mod_a::LspManager",
            "mod_a::LspManager"
        ));
        assert!(!parent_matches("Alpha", "Beta"));

        let analyzer = TreeSitterAstAnalyzer;
        let go_file = Path::new("srv.go");
        let go_src = "package main\ntype Server struct{}\nfunc (s *Server) Start() {}\n";
        let (pos_go, _) =
            resolve_pos0(go_file, go_src, None, None, Some("Server.Start"), &analyzer)
                .expect("locate Go receiver method");
        assert_eq!(pos_go, (2, "func (s *Server) ".len() as u32));

        let non_ascii_line = "let α1 = α;";
        assert_eq!(
            find_symbol_word_in_line(non_ascii_line, "α"),
            Some("let α1 = ".len())
        );
    }
}
