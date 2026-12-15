//! Compare concrete syntax iteratively. Only a variadic marker introduces a
//! list split, so recursive matching depth is bounded by MAX_VARIABLES.
use super::{CANCELLED, Pattern, ignored, literal};
use agyrs_core::structural::{CancellationToken, StructuralMatch};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use tree_sitter::{Node, TreeCursor};

pub(super) struct Matcher<'source> {
    pub(super) source: &'source str,
    pub(super) cancel: &'source CancellationToken,
    pub(super) remaining: usize,
}

#[derive(Clone)]
enum Binding<'tree> {
    Single(Node<'tree>),
    List {
        nodes: Arc<[Node<'tree>]>,
        indices: Range<usize>,
        bytes: Range<usize>,
    },
}

impl Binding<'_> {
    fn into_range(self) -> Range<usize> {
        match self {
            Self::Single(node) => node.byte_range(),
            Self::List { bytes, .. } => bytes,
        }
    }
}

type Bindings<'p, 't> = BTreeMap<&'p str, Binding<'t>>;

impl Matcher<'_> {
    pub(super) fn visit(&mut self) -> Result<(), String> {
        if self.remaining == 0 {
            return Err("AST matching exceeded node budget".into());
        }
        if self.remaining.is_multiple_of(256) && self.cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        self.remaining -= 1;
        Ok(())
    }

    pub(super) fn try_match(
        &mut self,
        pattern: &Pattern,
        root: Node<'_>,
        node: Node<'_>,
        capture: bool,
    ) -> Result<Option<StructuralMatch>, String> {
        self.visit()?;
        if node.kind_id() != root.kind_id() {
            return Ok(None);
        }
        let mut bindings = BTreeMap::new();
        if !self.compare(root, node, Some(pattern), &mut bindings)? {
            return Ok(None);
        }
        let captures = if capture {
            bindings
                .into_iter()
                .map(|(name, binding)| (name.to_owned(), binding.into_range()))
                .collect()
        } else {
            BTreeMap::new()
        };
        Ok(Some(StructuralMatch {
            range: node.byte_range(),
            captures,
        }))
    }

    fn next(&mut self, cursor: &mut TreeCursor<'_>, text: &str) -> Result<bool, String> {
        while cursor.goto_next_sibling() {
            if !ignored(cursor.node(), text) {
                return Ok(true);
            }
            self.visit()?;
        }
        Ok(false)
    }

    fn descend(&mut self, cursor: &mut TreeCursor<'_>, text: &str) -> Result<bool, String> {
        if !cursor.goto_first_child() {
            return Ok(false);
        }
        if !ignored(cursor.node(), text) || self.next(cursor, text)? {
            return Ok(true);
        }
        cursor.goto_parent();
        Ok(false)
    }

    fn compare<'p, 't>(
        &mut self,
        expected: Node<'_>,
        actual: Node<'t>,
        pattern: Option<&'p Pattern>,
        bindings: &mut Bindings<'p, 't>,
    ) -> Result<bool, String> {
        let expected_text = pattern.map_or(self.source, |p| p.text.as_str());
        let mut left = expected.walk();
        let mut right = actual.walk();
        loop {
            self.visit()?;
            let expected = left.node();
            let actual = right.node();
            if let Some(var) = pattern.and_then(|p| p.variables.get(&expected.id())) {
                if !actual.is_named() || actual.is_extra() || var.variadic {
                    return Ok(false);
                }
                if let Some(Binding::Single(previous)) = bindings.get(var.name.as_str()) {
                    let left_bound = unwrap_same_span(*previous, self.source);
                    let right_bound = unwrap_same_span(actual, self.source);
                    if !self.compare(left_bound, right_bound, None, bindings)? {
                        return Ok(false);
                    }
                } else if var.name != "_" {
                    bindings.insert(&var.name, Binding::Single(actual));
                }
            } else if expected.kind_id() != actual.kind_id() {
                return Ok(false);
            } else if let Some(pattern) = pattern.filter(|p| p.sequences.contains(&expected.id())) {
                let expected = self.elements(expected, expected_text)?;
                let elements = self.elements(actual, self.source)?;
                let list = List {
                    nodes: elements.into(),
                    end: actual.end_byte(),
                    token_tree: actual.kind() == "token_tree",
                };
                if !self.compare_list(&expected, &list, 0, pattern, bindings)? {
                    return Ok(false);
                }
            } else if literal(expected)
                || (expected.child_count() == 0 && actual.child_count() == 0)
            {
                if expected_text.get(expected.byte_range()) != self.source.get(actual.byte_range())
                {
                    return Ok(false);
                }
            } else {
                let child = self.descend(&mut left, expected_text)?;
                if child != self.descend(&mut right, self.source)? {
                    return Ok(false);
                }
                if child {
                    continue;
                }
            }
            loop {
                let sibling = self.next(&mut left, expected_text)?;
                if sibling != self.next(&mut right, self.source)? {
                    return Ok(false);
                }
                if sibling {
                    break;
                }
                if !left.goto_parent() {
                    return Ok(true);
                }
                right.goto_parent();
            }
        }
    }

    fn elements<'t>(&mut self, parent: Node<'t>, text: &str) -> Result<Vec<Node<'t>>, String> {
        let mut elements = Vec::new();
        // In a Rust macro, punctuation is input to the macro grammar. Unlike
        // ordinary argument lists, adjacent identifiers don't imply a comma.
        let token_tree = parent.kind() == "token_tree";
        let mut after_element = false;
        let mut push = |child: Node<'t>| {
            if ignored(child, text) {
                return;
            }
            // A leading or repeated comma can be a real array hole. Only a
            // separator after an element may disappear with an empty spread.
            if token_tree || child.kind() != "," || !after_element {
                elements.push(child);
            }
            after_element = child.is_named();
        };
        for child in parent.children(&mut parent.walk()) {
            self.visit()?;
            if matches!(
                child.kind(),
                "command_elements" | "argument_expression_list"
            ) {
                // These optional PowerShell wrappers disappear for zero arguments.
                for inner in child.children(&mut child.walk()) {
                    self.visit()?;
                    push(inner);
                }
            } else {
                push(child);
            }
        }
        Ok(elements)
    }

    fn compare_list<'p, 't>(
        &mut self,
        mut expected: &[Node<'_>],
        actual: &List<'t>,
        mut start: usize,
        pattern: &'p Pattern,
        bindings: &mut Bindings<'p, 't>,
    ) -> Result<bool, String> {
        let variadic = |node: Node<'_>| pattern.variables.get(&node.id()).filter(|v| v.variadic);
        while let Some((&node, rest)) = expected.split_first() {
            self.visit()?;
            // A missing comma may belong to an empty spread, never to a
            // fixed pair of tokens or a nonempty capture. Omit at most one
            // separator per empty spread, even in the middle of a token tree.
            let missing_comma = actual.token_tree
                && actual
                    .nodes
                    .get(start)
                    .is_none_or(|item| item.kind() != ",");
            let force_empty = missing_comma
                && node.kind() == ","
                && rest.first().copied().and_then(variadic).is_some();
            let (node, rest) = if force_empty {
                (rest[0], &rest[1..])
            } else {
                (node, rest)
            };
            let Some(var) = variadic(node) else {
                let Some(&element) = actual.nodes.get(start) else {
                    return Ok(false);
                };
                if !self.compare(node, element, Some(pattern), bindings)? {
                    return Ok(false);
                }
                expected = rest;
                start += 1;
                continue;
            };
            let suffix = |empty: bool| {
                if empty
                    && missing_comma
                    && !force_empty
                    && rest.first().is_some_and(|n| n.kind() == ",")
                {
                    &rest[1..]
                } else {
                    rest
                }
            };
            if let Some(Binding::List { nodes, indices, .. }) = bindings.get(var.name.as_str()) {
                if force_empty && !indices.is_empty() {
                    return Ok(false);
                }
                expected = suffix(indices.is_empty());
                let previous = Arc::clone(nodes);
                let indices = indices.clone();
                for &prior in &previous[indices] {
                    let Some(&element) = actual.nodes.get(start) else {
                        return Ok(false);
                    };
                    if !self.compare(prior, element, None, bindings)? {
                        return Ok(false);
                    }
                    start += 1;
                }
                continue;
            }
            // Later empty spreads can each elide one separator in a token tree.
            // The recursive comparison still checks every remaining fixed token.
            let mut fixed = 0;
            for &node in rest {
                self.visit()?;
                if variadic(node).is_none() {
                    fixed += 1;
                }
            }
            let later_spreads = rest.len() - fixed;
            let mut end = if force_empty {
                start
            } else if actual.token_tree {
                actual
                    .nodes
                    .len()
                    .saturating_sub(fixed.saturating_sub(later_spreads))
                    .max(start)
            } else if let Some(end) = actual
                .nodes
                .len()
                .checked_sub(fixed)
                .filter(|&end| end >= start)
            {
                end
            } else {
                return Ok(false);
            };
            for (offset, item) in actual.nodes[start..end].iter().enumerate() {
                self.visit()?;
                // Rust macro operands are token sequences, so operators such
                // as '+' belong to the captured argument too.
                if (!actual.token_tree && !item.is_named()) || item.is_extra() {
                    end = start + offset;
                    break;
                }
            }
            let minimum = if later_spreads == 0 { end } else { start };
            for stop in (minimum..=end).rev() {
                self.visit()?;
                let mut trial = bindings.clone();
                if var.name != "_" {
                    trial.insert(&var.name, actual.binding(start..stop));
                }
                if self.compare_list(suffix(stop == start), actual, stop, pattern, &mut trial)? {
                    *bindings = trial;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Ok(start == actual.nodes.len())
    }
}

struct List<'tree> {
    nodes: Arc<[Node<'tree>]>,
    end: usize,
    token_tree: bool,
}

impl<'tree> List<'tree> {
    fn binding(&self, indices: Range<usize>) -> Binding<'tree> {
        let start = self
            .nodes
            .get(indices.start)
            .map_or(self.end, Node::start_byte);
        let end = if indices.is_empty() {
            start
        } else {
            self.nodes[indices.end - 1].end_byte()
        };
        Binding::List {
            nodes: Arc::clone(&self.nodes),
            indices,
            bytes: start..end,
        }
    }
}

/// Descend through single-child named wrappers covering the exact same span
/// (for example C# `argument -> identifier` or PowerShell command argument wrappers)
/// so repeated single-node metavariables compare equal across argument and expression sites.
fn unwrap_same_span<'tree>(mut node: Node<'tree>, text: &str) -> Node<'tree> {
    let range = node.byte_range();
    loop {
        let mut cursor = node.walk();
        let mut sole = None;
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if !ignored(child, text) {
                    if sole.is_some() {
                        sole = None;
                        break;
                    }
                    sole = Some(child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        match sole {
            Some(child) if child.is_named() && child.byte_range() == range => node = child,
            _ => return node,
        }
    }
}
