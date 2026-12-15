use crate::encoding::{
    BoundedBytesRead, RequestedEncoding, decode_text_vec_core, normalize_crlf_cow,
    read_file_bytes_bounded_observed,
};
use crate::lang::FileLang;
use crate::workspace::{FileChangeStamp, FileFingerprint};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
pub use tokio_util::sync::CancellationToken;

pub const MAX_PATTERN_BYTES: usize = 4096;
pub const MAX_MATCHES: usize = 10_000;

/// Downscale structural caches on memory-constrained hosts. Never expand
/// their normal limits when the workspace budget exceeds its default.
pub fn structural_cache_budget() -> usize {
    use crate::workspace::{DEFAULT_MAX_ENGINE_BYTES, clamp_max_engine_bytes};
    std::env::var("AGYRS_MAX_ENGINE_BYTES")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .map(clamp_max_engine_bytes)
        .unwrap_or(DEFAULT_MAX_ENGINE_BYTES)
        .min(DEFAULT_MAX_ENGINE_BYTES)
        / 16
}

/// Strict decoding for both cold searches and stale indexed entries. The stamp
/// and fingerprint must describe the handle we read, never a later path lookup.
pub fn read_structural_file(
    path: &Path,
    limit: u64,
    encoding: RequestedEncoding,
) -> Result<(String, FileFingerprint, FileChangeStamp), String> {
    let mut stamp = FileChangeStamp::default();
    let read = read_file_bytes_bounded_observed(path, limit, |file| {
        stamp = FileChangeStamp::capture(file);
    })
    .map_err(|error| error.to_string())?;
    let (bytes, meta) = match read {
        BoundedBytesRead::Ok(bytes, meta) => (bytes, meta),
        BoundedBytesRead::TooLarge(size) => return Err(format!("file too large ({size} B)")),
        BoundedBytesRead::NotRegularFile => return Err("not a regular file".into()),
    };
    let fingerprint = FileFingerprint::from_metadata(&meta);
    if bytes.len() as u64 != fingerprint.len
        || (stamp != FileChangeStamp::default()
            && FileChangeStamp::for_path(path, fingerprint) != Some(stamp))
    {
        return Err("AST source changed during read".into());
    }
    let (decoded, _) = decode_text_vec_core(bytes, &path.to_string_lossy(), encoding, true, true)
        .map_err(|error| error.to_string())?;
    // Explicit legacy encodings can give the same physical file a different
    // syntax tree. Key those results by the exact decoded bytes instead.
    if !matches!(encoding, RequestedEncoding::Auto | RequestedEncoding::Utf8) {
        stamp = FileChangeStamp::default();
    }
    Ok((decoded.raw_content, fingerprint, stamp))
}

/// The parser and a conservative workspace file_type for its indexed sources.
pub fn structural_language(language: &str) -> Result<(FileLang, &'static str), String> {
    Ok(match language.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => (FileLang::Rust, "rs"),
        "javascript" | "js" => (FileLang::JavaScript, "js"),
        "typescript" | "ts" => (FileLang::TypeScript, "ts"),
        "tsx" => (FileLang::Tsx, "tsx"),
        "python" | "py" => (FileLang::Python, "py"),
        "go" | "golang" => (FileLang::Go, "go"),
        "c" => (FileLang::C, "c"),
        "cpp" | "c++" | "cxx" => (FileLang::Cpp, "cpp"),
        "cs" | "csharp" | "c#" => (FileLang::CSharp, "cs"),
        "ps1" | "powershell" | "pwsh" => (FileLang::PowerShell, "powershell"),
        "java" => (FileLang::Java, "java"),
        "bash" | "sh" | "shell" => (FileLang::Bash, "bash"),
        _ => return Err(
            "unsupported AST language; use rs, js, ts, tsx, py, go, c, cpp, cs, ps1, java or bash"
                .into(),
        ),
    })
}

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

/// Normalize lazily so a validated trigram miss never needs to touch the source bytes.
pub struct StructuralSource<'a> {
    pub path: &'a Path,
    /// From the same open handle as the text. Without a stamp verify the bytes instead.
    pub version: Option<(FileFingerprint, FileChangeStamp)>,
    raw: &'a str,
    normalized: OnceCell<Cow<'a, str>>,
    digest: OnceCell<[u8; 32]>,
    parse: OnceCell<Arc<dyn Send + Sync>>,
}

impl<'a> StructuralSource<'a> {
    pub fn new(path: &'a Path, raw: &'a str, version: (FileFingerprint, FileChangeStamp)) -> Self {
        Self {
            path,
            version: Some(version),
            raw,
            normalized: OnceCell::new(),
            digest: OnceCell::new(),
            parse: OnceCell::new(),
        }
    }

    /// Direct callers of find expect offsets in exactly the supplied text.
    pub fn verbatim(path: &'a Path, text: &'a str) -> Self {
        Self {
            path,
            version: None,
            raw: text,
            normalized: OnceCell::from(Cow::Borrowed(text)),
            digest: OnceCell::new(),
            parse: OnceCell::new(),
        }
    }

    pub fn text(&self) -> &str {
        self.normalized.get_or_init(|| normalize_crlf_cow(self.raw))
    }

    pub fn digest(&self) -> [u8; 32] {
        *self
            .digest
            .get_or_init(|| crate::rev::sha256_bytes(self.text().as_bytes()))
    }

    /// Hold the provider's tree only while the current file is being scanned.
    /// Even an uncachable tree can serve all patterns in this batch.
    pub fn retain_parse<T: Send + Sync + 'static>(&self, tree: &Arc<T>) {
        self.parse
            .get_or_init(|| Arc::clone(tree) as Arc<dyn Send + Sync>);
    }

    pub fn into_text(self) -> Cow<'a, str> {
        self.normalized
            .into_inner()
            .unwrap_or_else(|| normalize_crlf_cow(self.raw))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StructuralMode {
    Content(usize),
    Count,
    Exists,
    /// A mandatory token is absent. Syntax errors still invalidate the scan.
    Validate,
}

#[derive(Debug, Default)]
pub struct StructuralScan {
    pub hits: StructuralMatches,
    pub count: usize,
}

pub trait StructuralPattern: Send + Sync {
    fn supports_path(&self, path: &Path) -> bool;

    /// An exact, case-sensitive substring present in every successful match.
    fn required_literal(&self) -> Option<&str> {
        None
    }

    fn scan(
        &self,
        source: &StructuralSource<'_>,
        mode: StructuralMode,
        cancel: &CancellationToken,
    ) -> Result<StructuralScan, String> {
        let limit = match mode {
            StructuralMode::Content(limit) => limit,
            StructuralMode::Count => MAX_MATCHES,
            StructuralMode::Exists => 1,
            StructuralMode::Validate => 0,
        };
        let hits = self.find(source.path, source.text(), limit, cancel)?;
        Ok(StructuralScan {
            count: hits.matches.len(),
            hits,
        })
    }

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
    pub fn parse(text: &str, has_capture: impl Fn(&str) -> bool) -> Result<Self, String> {
        Self::parse_with_variadics(text, has_capture, |_| false)
    }

    pub fn parse_with_variadics(
        mut text: &str,
        has_capture: impl Fn(&str) -> bool,
        is_variadic: impl Fn(&str) -> bool,
    ) -> Result<Self, String> {
        if text.len() > 16 * 1024 || text.contains('\0') {
            return Err("AST replacement must fit 16 KiB and contain no NUL".into());
        }
        let mut parts = Vec::new();
        while let Some((literal, tail)) = text.split_once('$') {
            // Keep the existing $$ escape (including $$$X for a literal dollar
            // followed by a single capture) unless the pattern bound $$$X.
            if let Some(rest) = tail.strip_prefix("$$")
                && let Ok(name) = metavariable_name(rest)
                && is_variadic(name)
            {
                if !literal.is_empty() {
                    parts.push(Part::Text(literal.to_owned()));
                }
                parts.push(Part::Capture(name.to_owned()));
                text = &rest[name.len()..];
            } else if let Some(rest) = tail.strip_prefix('$') {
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
