//! Bounded declaration hints for previews of an already decoded file or host result.

use crate::TreeSitterAstAnalyzer;
use agyrs_core::{AstAnalyzer, OutlineSymbol, lang};
use std::{borrow::Cow, cell::OnceCell, path::Path};

/// Never read the file by path here. In particular, a host may have delivered
/// only a prefix or redacted data in a previous hook.
pub struct ReadPreview<'a> {
    pub(crate) limit: usize,
    pub(crate) through: usize,
    path: &'a Path,
    source: Cow<'a, str>,
    symbols: OnceCell<Vec<OutlineSymbol>>,
}

impl<'a> ReadPreview<'a> {
    pub fn new(
        limit: usize,
        path: &'a Path,
        source: impl Into<Cow<'a, str>>,
        through: usize,
    ) -> Self {
        Self {
            limit,
            through,
            path,
            source: source.into(),
            symbols: OnceCell::new(),
        }
    }

    pub(crate) const PREFIX_BYTES: usize = 64 * 1024;

    /// Streamed inputs retain only the leading complete rows for navigation.
    pub(crate) fn from_rows(limit: usize, path: &'a Path, rows: &[String]) -> Self {
        let mut prefix = String::new();
        let mut through = 0;
        if lang::is_code_file_for_callers(path) {
            for row in rows {
                if prefix.len() + row.len() >= Self::PREFIX_BYTES {
                    break;
                }
                prefix.push_str(row);
                prefix.push('\n');
                through += 1;
            }
        }
        Self::new(limit, path, prefix, through)
    }

    /// The returned lines are navigation hints only, never proof of read coverage.
    pub fn declarations(&self, shown: usize) -> Vec<String> {
        if !lang::is_code_file_for_callers(self.path) || shown >= self.through {
            return Vec::new();
        }
        if let Some(missing) = lang::missing_grammar(&TreeSitterAstAnalyzer, self.path) {
            return vec![format!("[{}]", lang::grammar_unavailable(missing))];
        }
        // A byte-budget refit can move the last displayed row. Parse only once.
        let symbols = self.symbols.get_or_init(|| {
            TreeSitterAstAnalyzer.extract_symbols_from_str(self.path, &self.source)
        });
        let mut stack = vec![symbols.iter()];
        let mut hints = Vec::new();
        while let Some(iter) = stack.last_mut() {
            let Some(symbol) = iter.next() else {
                stack.pop();
                continue;
            };
            if !symbol.children.is_empty() {
                stack.push(symbol.children.iter());
            }
            let line = symbol.decl_line_or_start();
            if line <= shown
                || line > self.through
                || !matches!(
                    symbol.kind.as_str(),
                    "fn" | "function"
                        | "method"
                        | "class"
                        | "struct"
                        | "enum"
                        | "trait"
                        | "interface"
                        | "type"
                        | "mod"
                        | "module"
                        | "constructor"
                        | "impl"
                )
                || symbol.name.is_empty()
                || symbol.name.len() > 96
                || symbol.name.chars().any(char::is_control)
            {
                continue;
            }
            hints.push(format!("L{line} {}", symbol.name));
            if hints.len() == 6 {
                break;
            }
        }
        hints
    }
}
