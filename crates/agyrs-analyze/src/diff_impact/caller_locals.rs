//! Rust's outline omits plain local bindings. Match simple let patterns and
//! start shadowing only after the initializer, up to the enclosing block end.
use super::callers::overlaps_noise;
use regex::Regex;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

type Position = (usize, usize);

#[derive(Default)]
struct Block<'a> {
    pending: Option<(&'a str, usize)>,
    bindings: Vec<(&'a str, Position)>,
}

#[derive(Default)]
pub(super) struct RustLocals<'a> {
    scopes: HashMap<&'a str, Vec<Range<Position>>>,
}

impl<'a> RustLocals<'a> {
    pub(super) fn collect(
        lines: &[&'a str],
        noise: &HashMap<usize, Vec<(usize, usize)>>,
        relevant: impl Fn(&str) -> bool,
    ) -> Self {
        static EVENTS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\b(?:(?:if|while)\s+)?let\s+(?:ref\s+)?(?:mut\s+)?(\w+)|[{};()\[\]]")
                .expect("valid let binding pattern")
        });
        let mut locals = Self::default();
        let mut blocks: Vec<Block<'_>> = Vec::new();
        let mut delimiter_depth = 0usize;
        for (i, &line) in lines.iter().enumerate() {
            let number = i + 1;
            let spans = noise.get(&number);
            for capture in EVENTS.captures_iter(line) {
                let token = capture.get(0).expect("whole match");
                if overlaps_noise(spans, token.start(), token.end()) {
                    continue;
                }
                match token.as_str() {
                    "{" => blocks.push(Block::default()),
                    "}" => {
                        if let Some(block) = blocks.pop() {
                            for (name, start) in block.bindings {
                                locals
                                    .scopes
                                    .entry(name)
                                    .or_default()
                                    .push(start..(number, token.start()));
                            }
                        }
                    }
                    "[" | "(" => delimiter_depth += 1,
                    "]" | ")" => delimiter_depth = delimiter_depth.saturating_sub(1),
                    ";" => {
                        // Arrays and macro arguments can contain their own semicolons.
                        if let Some(block) = blocks.last_mut()
                            && let Some((name, _)) = block
                                .pending
                                .take_if(|(_, depth)| *depth == delimiter_depth)
                        {
                            block.bindings.push((name, (number, token.end())));
                        }
                    }
                    // Conditional patterns bind inside their arm, not in the outer block.
                    binding if binding.starts_with("let") => {
                        if let Some(block) = blocks.last_mut() {
                            block.pending = capture
                                .get(1)
                                .map(|m| m.as_str())
                                .filter(|name| relevant(name))
                                .map(|name| (name, delimiter_depth));
                        }
                    }
                    _ => {}
                }
            }
        }
        locals
    }

    pub(super) fn shadows(&self, token: regex::Match<'_>, line: usize) -> bool {
        self.scopes.get(token.as_str()).is_some_and(|ranges| {
            ranges
                .iter()
                .any(|range| range.contains(&(line, token.start())))
        })
    }
}
