use crate::ts::extract::parse_tree_for_lang;
use crate::ts::walk::{
    MAX_AST_ANALYSIS_BYTES, WalkControl, tree_sitter_language, walk_tree_preorder,
};
use agyrs_core::lang::{FileLang, detect_file_lang};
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
    let mut placeholders = Vec::new();
    for (start, _) in pattern.match_indices('$') {
        if placeholders.len() == MAX_VARIABLES {
            return Err("AST pattern exceeds 32 metavariable occurrences".into());
        }
        let name = metavariable_name(&pattern[start + 1..])?;
        placeholders.push((start, name));
    }
    let text = pattern.replace('$', "_");
    let parse = |input: &str| parse_tree_for_lang(language, input).ok_or("AST grammar unavailable");
    let mut tree = parse(&text)?;
    if language == FileLang::Rust && tree.root_node().has_error() && !text.ends_with(';') {
        tree = parse(&format!("{text};"))?;
    }
    let root = pattern_node(&tree, text.len())?;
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
    Ok(Box::new(Pattern {
        language,
        text,
        tree,
        variables,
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
