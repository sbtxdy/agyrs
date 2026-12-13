use crate::ts::extract::parse_tree_for_lang;
use crate::ts::walk::{
    MAX_AST_ANALYSIS_BYTES, WalkControl, tree_sitter_language, walk_tree_preorder,
};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::rev::sha256_bytes;
use agyrs_core::structural::{
    CancellationToken, StructuralMatch, StructuralMatches, StructuralPattern, StructuralTemplate,
    metavariable_name,
};
use std::collections::BTreeMap;
use std::path::Path;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

const MAX_PATTERN_BYTES: usize = 4096;
const MAX_VARIABLES: usize = 32;
const MAX_MATCHES: usize = 10_000;
const MAX_VISITS: usize = 4_000_000;
const CANCELLED: &str = "AST matching cancelled";

struct Pattern {
    language: FileLang,
    text: String,
    tree: Tree,
    variables: BTreeMap<usize, String>,
    required_literal: Option<std::ops::Range<usize>>,
}

fn literal(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "string"
            | "string_literal"
            | "raw_string_literal"
            | "template_string"
            | "char_literal"
            | "regex"
            | "comment"
            | "line_comment"
            | "block_comment"
    )
}

fn pattern_node(tree: &Tree, length: usize) -> Result<Node<'_>, String> {
    let root = tree.root_node();
    let invalid = "AST pattern must be a single complete expression or statement";
    if root.has_error() {
        return Err("AST pattern syntax error".into());
    }
    if root.named_child_count() != 1 {
        return Err(invalid.into());
    }
    let mut node = root.named_child(0).ok_or(invalid)?;
    if node.kind() == "expression_statement"
        && let Some(expression) = node.named_child(0)
        && expression.byte_range() == (0..length)
    {
        node = expression;
    }
    if node.byte_range() != (0..length) || node.is_extra() {
        return Err(invalid.into());
    }
    Ok(node)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

fn is_js_regex_keyword(word: &str) -> bool {
    matches!(
        word,
        "return"
            | "case"
            | "throw"
            | "in"
            | "instanceof"
            | "typeof"
            | "void"
            | "delete"
            | "new"
            | "yield"
            | "await"
            | "of"
            | "else"
            | "do"
    )
}

fn skip_line_comment(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_c_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_rust_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while i + 1 < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    if depth == 0 { i } else { bytes.len() }
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_triple_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 3;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes.get(i..i + 3) == Some(&[quote, quote, quote]) {
            return i + 3;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_rust_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = match bytes[start] {
        b'r' => start + 1,
        b'b' | b'c' if bytes.get(start + 1) == Some(&b'r') => start + 2,
        _ => return None,
    };
    let hashes = bytes[pos..].iter().take_while(|&&b| b == b'#').count();
    pos += hashes;
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    while pos < bytes.len() {
        if bytes[pos] == b'"'
            && bytes
                .get(pos + 1..pos + 1 + hashes)
                .is_some_and(|slice| slice.iter().all(|&b| b == b'#'))
        {
            return Some(pos + 1 + hashes);
        }
        pos += 1;
    }
    Some(bytes.len())
}

fn skip_rust_char_literal(pattern: &str, start: usize) -> Option<usize> {
    let bytes = pattern.as_bytes();
    let rest = &pattern[start + 1..];
    if rest.starts_with('\\') {
        let mut j = start + 2;
        if j >= bytes.len() || matches!(bytes[j], b'\n' | b'\r') {
            return None;
        }
        j += pattern[j..].chars().next().map_or(1, char::len_utf8);
        while j < bytes.len() && !matches!(bytes[j], b'\n' | b'\r') {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    let ch = rest.chars().next()?;
    if matches!(ch, '\'' | '\n' | '\r') {
        return None;
    }
    let end = start + 1 + ch.len_utf8();
    (bytes.get(end) == Some(&b'\'')).then_some(end + 1)
}

fn skip_js_template_segment(bytes: &[u8], mut i: usize) -> (usize, bool) {
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == b'`' {
            return (i + 1, false);
        } else if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            return (i + 2, true);
        } else {
            i += 1;
        }
    }
    (bytes.len(), false)
}

fn try_skip_js_regex(bytes: &[u8], start: usize, is_tsx: bool) -> Option<usize> {
    if is_tsx && start > 0 && bytes[start - 1] == b'<' {
        return None;
    }
    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return None,
            b'\\' => {
                if i + 1 >= bytes.len() || matches!(bytes[i + 1], b'\n' | b'\r') {
                    return None;
                }
                i += 2;
            }
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return Some(i);
            }
            _ => i += 1,
        }
    }
    None
}

fn scan_pattern_placeholders(
    language: FileLang,
    pattern: &str,
) -> Result<Vec<(usize, &str)>, String> {
    let bytes = pattern.as_bytes();
    let js_like = matches!(
        language,
        FileLang::JavaScript | FileLang::TypeScript | FileLang::Tsx
    );
    let is_tsx = language == FileLang::Tsx;
    let mut placeholders = Vec::new();
    let mut template_braces: Vec<usize> = Vec::new();
    let mut regex_allowed = true;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
            }
            b'#' if language == FileLang::Python => {
                i = skip_line_comment(bytes, i + 1);
            }
            b'/' if language != FileLang::Python && bytes.get(i + 1) == Some(&b'/') => {
                i = skip_line_comment(bytes, i + 2);
            }
            b'/' if language != FileLang::Python && bytes.get(i + 1) == Some(&b'*') => {
                i = if language == FileLang::Rust {
                    skip_rust_block_comment(bytes, i)
                } else {
                    skip_c_block_comment(bytes, i)
                };
            }
            b'/' if js_like && regex_allowed => {
                if let Some(end) = try_skip_js_regex(bytes, i, is_tsx) {
                    i = end;
                    regex_allowed = false;
                } else {
                    i += 1;
                    regex_allowed = true;
                }
            }
            b'"' => {
                i = if language == FileLang::Python && bytes[i..].starts_with(b"\"\"\"") {
                    skip_triple_quoted(bytes, i, b'"')
                } else {
                    skip_quoted(bytes, i, b'"')
                };
                regex_allowed = false;
            }
            b'\'' => {
                if language == FileLang::Rust {
                    if let Some(end) = skip_rust_char_literal(pattern, i) {
                        i = end;
                    } else {
                        i += 1;
                    }
                } else if language == FileLang::Python && bytes[i..].starts_with(b"'''") {
                    i = skip_triple_quoted(bytes, i, b'\'');
                } else {
                    i = skip_quoted(bytes, i, b'\'');
                }
                regex_allowed = false;
            }
            b'`' if js_like => {
                let (next, entered) = skip_js_template_segment(bytes, i + 1);
                i = next;
                if entered {
                    template_braces.push(0);
                    regex_allowed = true;
                } else {
                    regex_allowed = false;
                }
            }
            b'{' => {
                if let Some(depth) = template_braces.last_mut() {
                    *depth += 1;
                }
                i += 1;
                regex_allowed = true;
            }
            b'}' => {
                i += 1;
                if let Some(depth) = template_braces.last_mut() {
                    if *depth == 0 {
                        template_braces.pop();
                        let (next, entered) = skip_js_template_segment(bytes, i);
                        i = next;
                        if entered {
                            template_braces.push(0);
                            regex_allowed = true;
                        } else {
                            regex_allowed = false;
                        }
                    } else {
                        *depth -= 1;
                        regex_allowed = false;
                    }
                } else {
                    regex_allowed = false;
                }
            }
            b'$' => {
                if placeholders.len() == MAX_VARIABLES {
                    return Err("AST pattern exceeds 32 metavariable occurrences".into());
                }
                let name = metavariable_name(&pattern[i + 1..])?;
                placeholders.push((i, name));
                i += 1 + name.len();
                regex_allowed = false;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                if language == FileLang::Rust
                    && matches!(b, b'r' | b'b' | b'c')
                    && (i == 0 || !is_ident_byte(bytes[i - 1]))
                    && let Some(end) = skip_rust_raw_string(bytes, i)
                {
                    i = end;
                    regex_allowed = false;
                    continue;
                }
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                regex_allowed = js_like && is_js_regex_keyword(&pattern[start..i]);
            }
            b'+' if bytes.get(i + 1) == Some(&b'+') => {
                i += 2;
                regex_allowed = false;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                regex_allowed = false;
            }
            b'(' | b'[' | b',' | b';' | b':' | b'?' | b'=' | b'!' | b'&' | b'|' | b'^' | b'~'
            | b'+' | b'-' | b'*' | b'%' | b'/' | b'<' | b'>' => {
                i += 1;
                regex_allowed = true;
            }
            b if !b.is_ascii() => {
                i += pattern[i..].chars().next().map_or(1, char::len_utf8);
                regex_allowed = false;
            }
            _ => {
                i += 1;
                regex_allowed = false;
            }
        }
    }
    Ok(placeholders)
}

pub(super) fn compile(language: &str, pattern: &str) -> Result<Box<dyn StructuralPattern>, String> {
    let language = match language {
        "rust" | "rs" => FileLang::Rust,
        "javascript" | "js" => FileLang::JavaScript,
        "typescript" | "ts" => FileLang::TypeScript,
        "tsx" => FileLang::Tsx,
        "python" | "py" => FileLang::Python,
        _ => {
            return Err(
                "unsupported AST language; use rust, javascript, typescript, tsx or python".into(),
            );
        }
    };
    if pattern.len() > MAX_PATTERN_BYTES || pattern.trim().is_empty() || pattern.contains('\0') {
        return Err("AST pattern must be nonempty, fit 4 KiB and contain no NUL".into());
    }
    let pattern = pattern.trim();
    let placeholders = scan_pattern_placeholders(language, pattern)?;
    let mut text = String::with_capacity(pattern.len());
    let mut last = 0;
    for &(start, _) in &placeholders {
        text.push_str(&pattern[last..start]);
        text.push('_');
        last = start + 1;
    }
    text.push_str(&pattern[last..]);
    let parse = |input: &str| parse_tree_for_lang(language, input).ok_or("AST grammar unavailable");
    let mut tree = parse(&text)?;
    let mut with_semicolon = None;
    if language == FileLang::Rust && tree.root_node().has_error() && !text.ends_with(';') {
        let candidate = format!("{text};");
        tree = parse(&candidate)?;
        with_semicolon = Some(candidate);
    }
    let root = match (pattern_node(&tree, text.len()), with_semicolon) {
        (Ok(node), _) => node,
        (Err(err), Some(candidate)) => {
            let node = pattern_node(&tree, candidate.len())?;
            if node.kind() == "expression_statement" {
                return Err(err);
            }
            text = candidate;
            node
        }
        (Err(err), None) => return Err(err),
    };
    let mut variables = BTreeMap::new();
    for (start, name) in placeholders {
        let end = start + 1 + name.len();
        let node = root
            .named_descendant_for_byte_range(start, end)
            .filter(|node| {
                node.byte_range() == (start..end)
                    && node.child_count() == 0
                    && node.kind().ends_with("identifier")
            })
            .ok_or_else(|| format!("${name} must occupy one complete AST identifier"))?;
        if node.id() == root.id() {
            return Err("an AST pattern cannot be only a metavariable".into());
        }
        if std::iter::successors(node.parent(), Node::parent).any(literal) {
            return Err(format!("${name} cannot occur inside an AST literal"));
        }
        variables.insert(node.id(), name.to_owned());
    }
    // Matcher::compare compares each non-variable leaf and literal verbatim.
    // Choose the longest such token; whitespace between tokens is not required.
    let mut required_literal: Option<std::ops::Range<usize>> = None;
    walk_tree_preorder(root, |node| {
        if node.child_count() > 0 && !literal(node) {
            return WalkControl::Continue;
        }
        let range = node.byte_range();
        if !variables.contains_key(&node.id())
            && range.len() > required_literal.as_ref().map_or(0, |current| current.len())
        {
            required_literal = Some(range);
        }
        WalkControl::SkipChildren
    });
    Ok(Box::new(Pattern {
        language,
        text,
        tree,
        variables,
        required_literal,
    }))
}

fn parse_source(
    language: FileLang,
    source: &str,
    cancel: &CancellationToken,
) -> Result<Tree, String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    if source.len() > MAX_AST_ANALYSIS_BYTES || source.contains('\0') {
        return Err("AST source must fit 2 MiB and contain no NUL".into());
    }
    let mut parser = Parser::new();
    let grammar = tree_sitter_language(language).ok_or("AST grammar unavailable")?;
    parser
        .set_language(&grammar)
        .map_err(|err| err.to_string())?;
    let mut stop = |_: &tree_sitter::ParseState| cancel.is_cancelled();
    let options = ParseOptions::new().progress_callback(&mut stop);
    let tree = parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(options),
    );
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let tree = tree.ok_or("AST source parsing failed")?;
    if tree.root_node().has_error() {
        return Err("AST source syntax error; refusing partial matches".into());
    }
    Ok(tree)
}

/// A literal miss still has to surface invalid source. Cache successful syntax
/// checks by grammar and decoded content, never path or metadata alone.
fn validate_miss(
    language: FileLang,
    source: &str,
    cancel: &CancellationToken,
) -> Result<(), String> {
    use parking_lot::Mutex;
    type Slot = Mutex<Option<(FileLang, [u8; 32])>>;
    static VALID: [Slot; 4096] = [const { Mutex::new(None) }; 4096];
    let hash = sha256_bytes(source.as_bytes());
    let slot = &VALID[usize::from(u16::from_le_bytes([hash[0], hash[1]])) % VALID.len()];
    if *slot.lock() != Some((language, hash)) {
        parse_source(language, source, cancel)?;
        *slot.lock() = Some((language, hash));
    }
    Ok(())
}

impl StructuralPattern for Pattern {
    fn supports_path(&self, path: &Path) -> bool {
        detect_file_lang(path) == Some(self.language)
    }

    fn template(&self, replacement: &str) -> Result<StructuralTemplate, String> {
        StructuralTemplate::parse(replacement, |name| {
            self.variables.values().any(|variable| variable == name)
        })
    }

    fn find(
        &self,
        path: &Path,
        source: &str,
        max_matches: usize,
        cancel: &CancellationToken,
    ) -> Result<StructuralMatches, String> {
        if !self.supports_path(path) {
            return Err(format!(
                "AST language {:?} does not match file extension",
                self.language
            ));
        }
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if let Some(range) = &self.required_literal
            && !source.contains(&self.text[range.clone()])
        {
            validate_miss(self.language, source, cancel)?;
            return Ok(StructuralMatches::default());
        }
        let tree = parse_source(self.language, source, cancel)?;
        let root = pattern_node(&self.tree, self.text.len())?;
        let mut matcher = Matcher {
            source,
            cancel,
            remaining: MAX_VISITS,
        };
        let mut output = StructuralMatches::default();
        let mut failure = None;
        walk_tree_preorder(tree.root_node(), |node| {
            match matcher.try_match(self, root, node) {
                Ok(None) => WalkControl::Continue,
                Ok(Some(hit)) => {
                    if output.matches.len() == max_matches.min(MAX_MATCHES) {
                        output.truncated = true;
                        return WalkControl::Stop;
                    }
                    output.matches.push(hit);
                    WalkControl::Continue
                }
                Err(error) => {
                    failure = Some(error);
                    WalkControl::Stop
                }
            }
        });
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        failure.map_or(Ok(output), Err)
    }
}

struct Matcher<'source> {
    source: &'source str,
    cancel: &'source CancellationToken,
    remaining: usize,
}

impl Matcher<'_> {
    fn visit(&mut self) -> Result<(), String> {
        if self.remaining == 0 {
            return Err("AST matching exceeded node budget".into());
        }
        if self.remaining.is_multiple_of(256) && self.cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        self.remaining -= 1;
        Ok(())
    }

    fn try_match(
        &mut self,
        pattern: &Pattern,
        root: Node<'_>,
        node: Node<'_>,
    ) -> Result<Option<StructuralMatch>, String> {
        self.visit()?;
        if node.kind_id() != root.kind_id() {
            return Ok(None);
        }
        let mut bindings = BTreeMap::new();
        if !self.compare(root, node, Some(pattern), &mut bindings)? {
            return Ok(None);
        }
        Ok(Some(StructuralMatch {
            range: node.byte_range(),
            captures: bindings
                .into_iter()
                .map(|(name, capture)| (name.to_owned(), capture.byte_range()))
                .collect(),
        }))
    }

    fn compare<'pattern, 'tree>(
        &mut self,
        expected: Node<'_>,
        actual: Node<'tree>,
        pattern: Option<&'pattern Pattern>,
        bindings: &mut BTreeMap<&'pattern str, Node<'tree>>,
    ) -> Result<bool, String> {
        let expected_text = pattern.map_or(self.source, |pattern| pattern.text.as_str());
        let mut left = expected.walk();
        let mut right = actual.walk();
        loop {
            self.visit()?;
            let expected = left.node();
            let actual = right.node();
            if let Some(name) = pattern.and_then(|pattern| pattern.variables.get(&expected.id())) {
                if !actual.is_named() || actual.is_extra() {
                    return Ok(false);
                }
                if let Some(previous) = bindings.get(name.as_str()).copied() {
                    if !self.compare(previous, actual, None, bindings)? {
                        return Ok(false);
                    }
                } else {
                    bindings.insert(name, actual);
                }
            } else if expected.kind_id() != actual.kind_id()
                || expected.child_count() != actual.child_count()
            {
                return Ok(false);
            } else if expected.child_count() == 0 || literal(expected) {
                if expected_text.get(expected.byte_range()) != self.source.get(actual.byte_range())
                {
                    return Ok(false);
                }
            } else {
                left.goto_first_child();
                right.goto_first_child();
                continue;
            }
            loop {
                if left.goto_next_sibling() {
                    right.goto_next_sibling();
                    break;
                }
                if !left.goto_parent() {
                    return Ok(true);
                }
                right.goto_parent();
            }
        }
    }
}

#[cfg(test)]
mod tests;
