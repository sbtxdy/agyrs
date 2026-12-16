use crate::ts::extract::parse_tree_for_lang;
use crate::ts::walk::{
    MAX_AST_ANALYSIS_BYTES, WalkControl, tree_sitter_language, walk_tree_preorder,
};
use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::structural::{
    CancellationToken, MAX_MATCHES, MAX_PATTERN_BYTES, StructuralMatches, StructuralMode,
    StructuralPattern, StructuralScan, StructuralSource, StructuralTemplate, metavariable_name,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

mod matching;
mod syntax;
use matching::Matcher;

const MAX_VARIABLES: usize = 32;
const MAX_VISITS: usize = 4_000_000;
const CANCELLED: &str = "AST matching cancelled";

struct Variable {
    name: String,
    variadic: bool,
}

struct Pattern {
    language: FileLang,
    text: String,
    tree: Tree,
    snippet: std::ops::Range<usize>,
    variables: BTreeMap<usize, Variable>,
    sequences: BTreeSet<usize>,
    required_literal: Option<std::ops::Range<usize>>,
}

fn literal(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "string"
            | "string_literal"
            | "raw_string_literal"
            | "interpreted_string_literal"
            | "verbatim_string_literal"
            | "interpolated_string_expression"
            | "raw_string"
            | "ansi_c_string"
            | "heredoc_body"
            | "template_string"
            | "char_literal"
            | "character_literal"
            | "rune_literal"
            | "regex"
    )
}

fn ignored(node: Node<'_>, text: &str) -> bool {
    matches!(node.kind(), "comment" | "line_comment" | "block_comment")
        || (node.kind() == "command_argument_sep" && text[node.byte_range()].trim().is_empty())
}

fn only_child<'a>(node: Node<'a>, text: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    let mut children = node
        .named_children(&mut cursor)
        .filter(|&n| !ignored(n, text));
    let child = children.next()?;
    children.next().is_none().then_some(child)
}

fn pattern_node<'a>(
    tree: &'a Tree,
    text: &str,
    snippet: &std::ops::Range<usize>,
) -> Result<Node<'a>, String> {
    let root = tree.root_node();
    let invalid = "AST pattern must be a single complete expression or statement";
    if root.has_error() {
        return Err("AST pattern syntax error".into());
    }
    // A shell background operator, for example, is an anonymous sibling of
    // the command. Dropping it would silently broaden the query.
    if root
        .children(&mut root.walk())
        .any(|n| !n.is_named() && n.kind() != ";" && !text[n.byte_range()].trim().is_empty())
    {
        return Err(invalid.into());
    }
    let mut node = only_child(root, text).ok_or(invalid)?;
    if snippet.start != 0 {
        if node.kind() != "compound_statement" {
            return Err(invalid.into());
        }
        node = only_child(node, text).ok_or(invalid)?;
    }
    // PowerShell wraps a program in a statement list and each command in
    // one or more pipeline nodes. C# wraps top-level statements as globals.
    if matches!(node.kind(), "statement_list" | "global_statement") {
        node = only_child(node, text).ok_or(invalid)?;
    }
    while matches!(node.kind(), "pipeline" | "pipeline_chain") {
        let Some(inner) = only_child(node, text) else {
            break;
        };
        node = inner;
    }
    if node.kind() == "expression_statement"
        && let Some(expression) = only_child(node, text)
        && !node
            .children(&mut node.walk())
            .any(|n| n.kind() == ";" && n.start_byte() < snippet.end)
    {
        node = expression;
    }
    if node.is_extra() || node.is_missing() || node.byte_range().is_empty() {
        return Err(invalid.into());
    }
    Ok(node)
}

struct Placeholder<'a> {
    start: usize,
    name: &'a str,
    variadic: bool,
}

impl<'a> Placeholder<'a> {
    fn parse(pattern: &'a str, start: usize) -> Result<Self, String> {
        let tail = &pattern[start + 1..];
        let variadic = tail.starts_with("$$");
        let tail = tail.strip_prefix("$$").unwrap_or(tail);
        let name =
            if tail.starts_with('_') && tail.as_bytes().get(1).is_none_or(|&b| !is_ident_byte(b)) {
                "_"
            } else {
                metavariable_name(tail)?
            };
        Ok(Self {
            start,
            name,
            variadic,
        })
    }

    fn end(&self) -> usize {
        self.start + self.name.len() + if self.variadic { 3 } else { 1 }
    }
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
) -> Result<Vec<Placeholder<'_>>, String> {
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
                let placeholder = Placeholder::parse(pattern, i)?;
                i = placeholder.end();
                placeholders.push(placeholder);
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

fn native_shell_variable(language: FileLang, pattern: &str, var: &Placeholder<'_>) -> bool {
    let escape = match language {
        FileLang::PowerShell => b'`',
        FileLang::Bash => b'\\',
        _ => return false,
    };
    let escapes = pattern.as_bytes()[..var.start]
        .iter()
        .rev()
        .take_while(|&&b| b == escape)
        .count();
    if escapes % 2 == 1 {
        return true;
    }
    if var.variadic {
        return false;
    }
    let suffix = &pattern[var.end()..];
    // Keep PowerShell's pipeline receiver in e.g. $_.Name. An independent
    // $_ argument is still an anonymous wildcard in every language.
    if language == FileLang::PowerShell {
        return suffix.starts_with(':')
            || (var.name == "_" && suffix.starts_with(['.', '[', '?']))
            || matches!(
                var.name,
                "HOME"
                    | "PWD"
                    | "PID"
                    | "PSHOME"
                    | "PSSCRIPTROOT"
                    | "PSITEM"
                    | "TRUE"
                    | "FALSE"
                    | "NULL"
            );
    }
    matches!(var.name, "HOME" | "PWD" | "PATH" | "PID" | "SHELL" | "USER")
}

// Use the linked grammars' literal/comment ranges, including raw strings and
// here-strings. This first tree can contain errors before marker replacement.
fn linked_placeholders(language: FileLang, pattern: &str) -> Result<Vec<Placeholder<'_>>, String> {
    let tree = parse_tree_for_lang(language, pattern).ok_or("AST grammar unavailable")?;
    let mut protected = vec![false; pattern.len()];
    walk_tree_preorder(tree.root_node(), |node| {
        if literal(node) || ignored(node, pattern) || node.kind() == "braced_variable" {
            protected[node.byte_range()].fill(true);
            return WalkControl::SkipChildren;
        }
        WalkControl::Continue
    });
    let shell = matches!(language, FileLang::PowerShell | FileLang::Bash);
    let mut placeholders = Vec::new();
    let mut end = 0;
    for (start, _) in pattern.match_indices('$') {
        if start < end || protected[start] {
            continue;
        }
        let var = match Placeholder::parse(pattern, start) {
            Ok(var) => var,
            // $path, $env:PATH, $1, $(...) and other native shell syntax.
            Err(_) if shell => continue,
            Err(err) => return Err(err),
        };
        if native_shell_variable(language, pattern, &var) {
            end = var.end();
            continue;
        }
        if placeholders.len() == MAX_VARIABLES {
            return Err("AST pattern exceeds 32 metavariable occurrences".into());
        }
        end = var.end();
        placeholders.push(var);
    }
    Ok(placeholders)
}

fn placeholder_node<'a>(
    root: Node<'a>,
    var: &Placeholder<'_>,
    language: FileLang,
) -> Result<Node<'a>, String> {
    let range = var.start..var.end();
    let mut node = root
        .named_descendant_for_byte_range(range.start, range.end)
        .filter(|n| {
            n.byte_range() == range
                && (n.kind().ends_with("identifier")
                    || matches!(
                        (language, n.kind()),
                        (FileLang::PowerShell, "variable") | (FileLang::Bash, "word")
                    ))
        })
        .ok_or_else(|| format!("${} must occupy one complete AST identifier", var.name))?;
    if node.byte_range() == root.byte_range() {
        return Err("an AST pattern cannot be only a metavariable".into());
    }
    if std::iter::successors(node.parent(), Node::parent).any(literal) {
        return Err(format!("${} cannot occur inside an AST literal", var.name));
    }
    // An argument can be wrapped in several single-child expression nodes.
    // Bind at its list boundary, including the leading $ of a PS variable.
    if var.variadic
        || matches!(
            language,
            FileLang::PowerShell | FileLang::CSharp | FileLang::Bash
        )
    {
        while let Some(parent) = node.parent() {
            if parent.byte_range() != range
                || parent == root
                || matches!(
                    parent.kind(),
                    "argument_expression_list"
                        | "command_elements"
                        | "command_name"
                        | "statement_list"
                        | "expression_list"
                )
            {
                break;
            }
            node = parent;
        }
    }
    Ok(node)
}

fn sequence_parent(node: Node<'_>) -> Result<Node<'_>, String> {
    let err = "$$$ metavariables must occupy a complete list element";
    let parent = node.parent().ok_or(err)?;
    match parent.kind() {
        // Optional PowerShell wrappers are absent for empty argument lists.
        "command_elements" | "argument_expression_list" => {
            parent.parent().ok_or_else(|| err.into())
        }
        "argument_list"
        | "arguments"
        | "array"
        | "array_expression"
        | "list"
        | "tuple"
        | "tuple_expression"
        | "expression_list"
        | "parameters"
        | "formal_parameters"
        | "parameter_list"
        | "formal_parameter_list"
        | "initializer_list"
        | "token_tree"
        | "command" => Ok(parent),
        _ => Err(err.into()),
    }
}

pub(super) fn compile(language: &str, pattern: &str) -> Result<Box<dyn StructuralPattern>, String> {
    let (language, _) = agyrs_core::structural::structural_language(language).map_err(|error| {
        if cfg!(feature = "full") {
            error
        } else {
            "unsupported AST language in slim build; use rs, js, ts, tsx, py, go, c, cpp, ps1, java or bash (c-sharp, php and ruby grammars omitted)".into()
        }
    })?;
    if let Some(name) = language.optional_grammar()
        && !crate::ts::extract::is_ts_lang(language)
    {
        return Err(agyrs_core::lang::grammar_unavailable(name));
    }
    if pattern.len() > MAX_PATTERN_BYTES || pattern.trim().is_empty() || pattern.contains('\0') {
        return Err("AST pattern must be nonempty, fit 4 KiB and contain no NUL".into());
    }
    let pattern = pattern.trim();
    let placeholders = match language {
        FileLang::Rust
        | FileLang::JavaScript
        | FileLang::TypeScript
        | FileLang::Tsx
        | FileLang::Python => scan_pattern_placeholders(language, pattern)?,
        _ => linked_placeholders(language, pattern)?,
    };
    let mut text = String::with_capacity(pattern.len());
    let mut last = 0;
    for var in &placeholders {
        text.push_str(&pattern[last..var.start]);
        text.push(if language == FileLang::PowerShell {
            '$'
        } else {
            '_'
        });
        if var.variadic {
            text.push_str("__");
        }
        text.push_str(var.name);
        last = var.end();
    }
    text.push_str(&pattern[last..]);
    let parse = |input: &str| parse_tree_for_lang(language, input).ok_or("AST grammar unavailable");
    let mut tree = parse(&text)?;
    let mut snippet = 0..text.len();
    if tree.root_node().has_error()
        && matches!(
            language,
            FileLang::Rust
                | FileLang::Go
                | FileLang::C
                | FileLang::Cpp
                | FileLang::Java
                | FileLang::CSharp
        )
        && !text.ends_with(';')
    {
        // Terminate trailing line comments before supplying punctuation.
        text.push_str(if language == FileLang::Go {
            "\n"
        } else {
            "\n;"
        });
        tree = parse(&text)?;
    }
    if tree.root_node().has_error() && matches!(language, FileLang::C | FileLang::Cpp) {
        // The C++ grammar may parse a file-scope expression as a malformed
        // parameter pack. Require exactly one valid statement in block context.
        text = format!("{{{text}\n}}");
        snippet = 1..snippet.end + 1;
        tree = parse(&text)?;
    }
    let root = pattern_node(&tree, &text, &snippet)?;
    let mut variables = BTreeMap::<usize, Variable>::new();
    let mut sequences = BTreeSet::new();
    for mut var in placeholders {
        var.start += snippet.start;
        let node = placeholder_node(root, &var, language)?;
        if var.name != "_"
            && variables
                .values()
                .any(|v| v.name == var.name && v.variadic != var.variadic)
        {
            return Err(format!(
                "${} cannot bind both one node and a list",
                var.name
            ));
        }
        if var.variadic {
            sequences.insert(sequence_parent(node)?.id());
        }
        variables.insert(
            node.id(),
            Variable {
                name: var.name.to_owned(),
                variadic: var.variadic,
            },
        );
    }
    // Only a token compared verbatim is mandatory. Exclude the entire subtree
    // of a wrapped placeholder (and every ignored comment) from prefiltering.
    let mut required_literal: Option<std::ops::Range<usize>> = None;
    walk_tree_preorder(root, |node| {
        if variables.contains_key(&node.id()) || ignored(node, &text) || node.kind() == "," {
            return WalkControl::SkipChildren;
        }
        if node.child_count() > 0 && !literal(node) {
            return WalkControl::Continue;
        }
        let range = node.byte_range();
        if range.len() > required_literal.as_ref().map_or(0, |current| current.len()) {
            required_literal = Some(range);
        }
        WalkControl::SkipChildren
    });
    Ok(Box::new(Pattern {
        language,
        text,
        tree,
        snippet,
        variables,
        sequences,
        required_literal,
    }))
}

#[cfg(test)]
thread_local! {
    static SOURCE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parse_source(
    language: FileLang,
    source: &str,
    cancel: &CancellationToken,
) -> Result<Tree, String> {
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let mut parser = Parser::new();
    let grammar = tree_sitter_language(language).ok_or("AST grammar unavailable")?;
    parser
        .set_language(&grammar)
        .map_err(|err| err.to_string())?;
    let mut stop = |_: &tree_sitter::ParseState| cancel.is_cancelled();
    let options = ParseOptions::new().progress_callback(&mut stop);
    #[cfg(test)]
    SOURCE_PARSES.set(SOURCE_PARSES.get() + 1);
    let tree = parser.parse_with_options(
        &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
        None,
        Some(options),
    );
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    tree.ok_or_else(|| "AST source parsing failed".into())
}

impl StructuralPattern for Pattern {
    fn supports_path(&self, path: &Path) -> bool {
        detect_file_lang(path) == Some(self.language)
    }

    fn required_literal(&self) -> Option<&str> {
        self.required_literal
            .as_ref()
            .map(|range| &self.text[range.clone()])
    }

    fn template(&self, replacement: &str) -> Result<StructuralTemplate, String> {
        StructuralTemplate::parse_with_variadics(
            replacement,
            |name| self.variables.values().any(|v| v.name == name),
            |name| {
                self.variables
                    .values()
                    .any(|v| v.variadic && v.name == name)
            },
        )
    }

    fn find(
        &self,
        path: &Path,
        source: &str,
        max_matches: usize,
        cancel: &CancellationToken,
    ) -> Result<StructuralMatches, String> {
        let source = StructuralSource::verbatim(path, source);
        self.scan(&source, StructuralMode::Content(max_matches), cancel)
            .map(|result| result.hits)
    }

    fn scan(
        &self,
        source: &StructuralSource<'_>,
        mode: StructuralMode,
        cancel: &CancellationToken,
    ) -> Result<StructuralScan, String> {
        if !self.supports_path(source.path) {
            return Err(format!(
                "AST language {:?} does not match file extension",
                self.language
            ));
        }
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        let validate_miss = mode == StructuralMode::Validate
            || self
                .required_literal()
                .is_some_and(|literal| !source.text().contains(literal));
        let Some(tree) = syntax::validated_tree(self.language, source, validate_miss, cancel)?
        else {
            return Ok(StructuralScan::default());
        };
        let root = pattern_node(&self.tree, &self.text, &self.snippet)?;
        let mut matcher = Matcher {
            source: source.text(),
            cancel,
            remaining: MAX_VISITS,
        };
        let mut output = StructuralScan::default();
        let mut failure = None;
        let limit = match mode {
            StructuralMode::Content(limit) => limit.min(MAX_MATCHES),
            _ => MAX_MATCHES,
        };
        walk_tree_preorder(tree.root_node(), |node| {
            if ignored(node, matcher.source) {
                return WalkControl::SkipChildren;
            }
            match matcher.try_match(self, root, node, matches!(mode, StructuralMode::Content(_))) {
                Ok(None) => WalkControl::Continue,
                Ok(Some(hit)) => {
                    if output.count == limit {
                        output.hits.truncated = true;
                        return WalkControl::Stop;
                    }
                    output.count += 1;
                    if mode == StructuralMode::Exists {
                        return WalkControl::Stop;
                    }
                    if matches!(mode, StructuralMode::Content(_)) {
                        output.hits.matches.push(hit);
                    }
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

#[cfg(test)]
mod tests;
