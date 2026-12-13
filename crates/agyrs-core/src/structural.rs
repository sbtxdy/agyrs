use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
pub use tokio_util::sync::CancellationToken;

#[derive(Debug, PartialEq, Eq)]
pub struct StructuralMatch {
    pub range: Range<usize>,
    pub captures: BTreeMap<String, Range<usize>>,
}

/// Stable within one file revision. Ranges use normalized UTF-8 byte offsets.
pub fn match_id(rev: &str, range: Range<usize>) -> String {
    format!("{rev}:{}-{}", range.start, range.end)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StructuralMatches {
    pub matches: Vec<StructuralMatch>,
    pub truncated: bool,
}

pub trait StructuralPattern: Send + Sync {
    fn supports_path(&self, path: &Path) -> bool;

    fn find(
        &self,
        path: &Path,
        source: &str,
        max_matches: usize,
        cancel: &CancellationToken,
    ) -> Result<StructuralMatches, String>;

    fn template(&self, replacement: &str) -> Result<StructuralTemplate, String>;
}

#[derive(Debug)]
enum Part {
    Text(String),
    Capture(String),
}

#[derive(Debug)]
pub struct StructuralTemplate(Vec<Part>);

pub fn metavariable_name(after_dollar: &str) -> Result<&str, String> {
    let end = after_dollar
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(after_dollar.len());
    let name = &after_dollar[..end];
    if !name.starts_with(|ch: char| ch.is_ascii_uppercase())
        || name.bytes().any(|byte| byte.is_ascii_lowercase())
    {
        return Err("AST metavariables must use $[A-Z][A-Z0-9_]*".into());
    }
    Ok(name)
}

impl StructuralTemplate {
    pub fn parse(mut text: &str, has_capture: impl Fn(&str) -> bool) -> Result<Self, String> {
        if text.len() > 16 * 1024 || text.contains('\0') {
            return Err("AST replacement must fit 16 KiB and contain no NUL".into());
        }
        let mut parts = Vec::new();
        while let Some((literal, tail)) = text.split_once('$') {
            if let Some(rest) = tail.strip_prefix('$') {
                parts.push(Part::Text(format!("{literal}$")));
                text = rest;
            } else {
                let name = metavariable_name(tail)?;
                if !has_capture(name) {
                    return Err(format!("unknown AST capture ${name} in replacement"));
                }
                if !literal.is_empty() {
                    parts.push(Part::Text(literal.to_owned()));
                }
                parts.push(Part::Capture(name.to_owned()));
                text = &tail[name.len()..];
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text.to_owned()));
        }
        Ok(Self(parts))
    }

    pub fn render(
        &self,
        source: &str,
        hit: &StructuralMatch,
        max_bytes: usize,
    ) -> Result<String, String> {
        let mut output = String::new();
        for part in &self.0 {
            let fragment = match part {
                Part::Text(text) => text.as_str(),
                Part::Capture(name) => hit
                    .captures
                    .get(name)
                    .filter(|range| hit.range.start <= range.start && range.end <= hit.range.end)
                    .and_then(|range| source.get(range.clone()))
                    .ok_or_else(|| format!("missing or invalid AST capture ${name}"))?,
            };
            if fragment.len() > max_bytes - output.len() {
                return Err("AST replacement exceeds byte budget".into());
            }
            output.push_str(fragment);
        }
        Ok(output)
    }
}
