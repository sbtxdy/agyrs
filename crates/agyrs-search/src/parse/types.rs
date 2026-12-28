//! Core search schema types, budgets, skip trackers, and sorting helpers.

use agyrs_core::encoding::RequestedEncoding;
use rayon::prelude::*;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio_util::sync::CancellationToken;

pub const MAX_QUERIES_PER_CALL: usize = 20;
pub const MAX_CONTEXT_LINES: usize = 20;
pub const MIN_MAX_RESULTS: usize = 1;
pub const MAX_MAX_RESULTS: usize = 200;
pub const DEFAULT_MAX_RESULTS: usize = 40;
pub const DEFAULT_FUZZY_MAX_RESULTS: usize = 10;
pub const MIN_MAX_LINE_CHARS: usize = 80;
pub const MAX_MAX_LINE_CHARS: usize = 2_000;
pub const DEFAULT_MAX_LINE_CHARS: usize = 240;
pub const MIN_MAX_DEPTH: usize = 1;
pub const MAX_MAX_DEPTH: usize = 32;

pub const DIR_SEARCH_MAX_FILE_BYTES: usize =
    agyrs_core::workspace::repo::MAX_INDEXED_FILE_BYTES as usize;
pub const SINGLE_FILE_SEARCH_MAX_BYTES: usize = 50 * 1024 * 1024;
pub const DIR_PER_FILE_CAP: usize = 100;
pub const DEFAULT_WITH_STATS_MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_WALK_TIMEOUT_MS: u64 = 12_000;
pub const DEFAULT_WALK_MAX_DIRS: usize = 20_000;
pub const MAX_SKIP_SAMPLES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchQueryType {
    Text,
    Regex,
    Glob,
    Git,
    Fuzzy,
    Symbol,
    Ast,
}

impl SearchQueryType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Regex => "regex",
            Self::Glob => "glob",
            Self::Git => "git",
            Self::Fuzzy => "fuzzy",
            Self::Symbol => "symbol",
            Self::Ast => "ast",
        }
    }
}

impl FromStr for SearchQueryType {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "regex" => Ok(Self::Regex),
            "glob" => Ok(Self::Glob),
            "git" => Ok(Self::Git),
            "fuzzy" => Ok(Self::Fuzzy),
            "symbol" => Ok(Self::Symbol),
            "ast" => Ok(Self::Ast),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
    Summary,
    Totals,
}

impl OutputMode {
    pub fn is_summary_like(self) -> bool {
        self == Self::FilesWithMatches || self.counts_matches()
    }

    pub(crate) fn counts_matches(self) -> bool {
        self == Self::Count || self.is_aggregate()
    }

    /// Aggregate modes cover all scanned matches, regardless of the display limit.
    pub(crate) fn is_aggregate(self) -> bool {
        matches!(self, Self::Summary | Self::Totals)
    }
}

impl FromStr for OutputMode {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "content" => Ok(Self::Content),
            "files_with_matches" => Ok(Self::FilesWithMatches),
            "count" => Ok(Self::Count),
            "summary" => Ok(Self::Summary),
            "totals" => Ok(Self::Totals),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortBy {
    #[default]
    Path,
    Mtime,
}

impl FromStr for SortBy {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "path" => Ok(Self::Path),
            "mtime" => Ok(Self::Mtime),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnclosingRole {
    #[default]
    All,
    Def,
    Ref,
}

impl FromStr for EnclosingRole {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "def" => Ok(Self::Def),
            "ref" => Ok(Self::Ref),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GlobKind {
    #[default]
    File,
    Directory,
    All,
}

impl GlobKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::All => "all",
        }
    }
}

impl FromStr for GlobKind {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "file" => Ok(Self::File),
            "directory" => Ok(Self::Directory),
            "all" => Ok(Self::All),
            _ => Err(()),
        }
    }
}

pub(crate) type IndexedCandidate = (usize, String, SearchQuery, PathBuf, std::fs::Metadata);

pub(crate) struct ResolvedSearchRoot {
    pub(crate) repo: std::sync::Arc<agyrs_core::workspace::RepoHandle>,
    pub(crate) sub_prefix: String,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query_type: SearchQueryType,
    pub pattern: String,
    pub language: Option<String>,
    pub path: Option<String>,
    pub glob: Option<String>,
    pub file_type: Option<String>,
    pub multiline: bool,
    pub output_mode: OutputMode,
    pub sort_by: SortBy,
    pub case_sensitive: bool,
    pub case_sensitive_explicit: bool,
    pub context_lines: usize,
    pub max_results: usize,
    pub max_results_explicit: bool,
    pub result_page: Option<std::sync::Arc<super::paging::ResultPage>>,
    pub max_line_chars: usize,
    pub include_ignored: bool,
    pub with_stats: bool,
    pub encoding: RequestedEncoding,
    pub encoding_label: Option<String>,
    pub word_boundary: bool,
    pub enclosing: bool,
    pub enclosing_role: EnclosingRole,
    pub definition_body: bool,
    pub definition_body_explicit: bool,
    pub exclude_tests: bool,
    pub exclude_comments: bool,
    pub exclude_strings: bool,
    pub kind: GlobKind,
    pub max_depth: Option<usize>,
}

#[cfg(test)]
impl SearchQuery {
    pub(crate) fn new(query_type: SearchQueryType, pattern: impl Into<String>) -> Self {
        Self {
            query_type,
            pattern: pattern.into(),
            language: None,
            path: None,
            glob: None,
            file_type: None,
            multiline: false,
            output_mode: OutputMode::Content,
            sort_by: SortBy::Path,
            case_sensitive: query_type != SearchQueryType::Glob,
            case_sensitive_explicit: false,
            context_lines: 0,
            max_results: DEFAULT_MAX_RESULTS,
            max_results_explicit: false,
            result_page: None,
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            include_ignored: false,
            with_stats: false,
            encoding: RequestedEncoding::Auto,
            encoding_label: None,
            word_boundary: false,
            enclosing: false,
            enclosing_role: EnclosingRole::All,
            definition_body: false,
            definition_body_explicit: false,
            exclude_tests: false,
            exclude_comments: false,
            exclude_strings: false,
            kind: GlobKind::File,
            max_depth: None,
        }
    }
}

impl SearchQuery {
    /// Path-only classification using workspace-relative paths; inline test modules remain
    /// in ordinary source files, and ancestor directories above `cwd` do not trigger exclusion.
    pub(crate) fn includes_test_path(&self, relative: &str) -> bool {
        !self.exclude_tests || !agyrs_core::lang::is_test_path(Path::new(relative))
    }

    pub fn has_ast_filters(&self) -> bool {
        self.exclude_comments || self.exclude_strings || self.enclosing_role != EnclosingRole::All
    }

    /// Reuse existing AST hits only, without changing lexical scans or ranking.
    pub fn wants_short_definitions(&self, defs: usize) -> bool {
        !self.definition_body_explicit
            && self.context_lines == 0
            && self.output_mode == OutputMode::Content
            && self.enclosing
            && match self.enclosing_role {
                EnclosingRole::Def => (1..=4).contains(&defs),
                EnclosingRole::All => {
                    let name = self.pattern.strip_prefix("fn ").unwrap_or(&self.pattern);
                    defs == 1
                        && name.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$'))
                        && name
                            .chars()
                            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
                }
                EnclosingRole::Ref => false,
            }
    }

    pub fn has_explicit_max_results(&self) -> bool {
        self.max_results_explicit
            || (self.max_results != DEFAULT_MAX_RESULTS
                && !(self.query_type == SearchQueryType::Fuzzy
                    && self.max_results == DEFAULT_FUZZY_MAX_RESULTS))
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct BatchSearchRequest {
    pub queries: Vec<SearchQuery>,
    pub max_chars: Option<usize>,
}

pub(crate) fn encoding_cache_key(encoding: RequestedEncoding) -> &'static str {
    match encoding {
        RequestedEncoding::Auto => "auto",
        RequestedEncoding::Utf8 => "utf-8",
        RequestedEncoding::Utf16Le => "utf-16le",
        RequestedEncoding::Utf16Be => "utf-16be",
        RequestedEncoding::Gb18030 => "gb18030",
        RequestedEncoding::Gbk => "gbk",
    }
}

#[derive(Debug, Clone)]
pub struct QueryBudget {
    pub deadline: Instant,
    pub walk_timeout: Duration,
    pub walk_max_dirs: usize,
    pub with_stats_max_scan_bytes: usize,
    pub preview_budget: TextCost,
    pub cancel: Option<CancellationToken>,
}

impl QueryBudget {
    pub fn from_timeout_secs(call_timeout_secs: u64) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(call_timeout_secs.max(1)),
            walk_timeout: Duration::from_millis(DEFAULT_WALK_TIMEOUT_MS),
            walk_max_dirs: DEFAULT_WALK_MAX_DIRS,
            with_stats_max_scan_bytes: DEFAULT_WITH_STATS_MAX_SCAN_BYTES,
            preview_budget: TextCost::default(),
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: Option<CancellationToken>) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn remaining_ms(&self) -> u64 {
        u64::try_from(self.remaining().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn effective_walk_deadline(&self) -> Instant {
        (Instant::now() + self.walk_timeout).min(self.deadline)
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MethodSignature {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum EnclosingTag {
    Def {
        kind: String,
        name: String,
        start_line: usize,
        end_line: usize,
        signature: Option<Box<MethodSignature>>,
    },
    RefIn {
        kind: String,
        name: String,
        start_line: usize,
        end_line: usize,
    },
    TopRef,
}

impl EnclosingTag {
    pub fn is_def(&self) -> bool {
        matches!(self, Self::Def { .. })
    }

    pub fn format_bracket(&self) -> String {
        let format_tagged = |prefix: &str, kind: &str, name: &str, s: usize, e: usize| {
            if e > s {
                format!("[{prefix} {kind} {name} L{s}-L{e}]")
            } else {
                format!("[{prefix} {kind} {name}]")
            }
        };
        match self {
            Self::Def {
                kind,
                name,
                start_line,
                end_line,
                ..
            } => format_tagged("def", kind, name, *start_line, *end_line),
            Self::RefIn {
                kind,
                name,
                start_line,
                end_line,
            } => format_tagged("ref in", kind, name, *start_line, *end_line),
            Self::TopRef => "[ref]".to_string(),
        }
    }

    pub fn summary_key(&self) -> (String, bool) {
        match self {
            Self::Def { kind, name, .. } => (format!("{kind} {name}"), true),
            Self::RefIn { kind, name, .. } => (format!("{kind} {name}"), false),
            Self::TopRef => ("(top-level)".to_string(), false),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DefinitionPreview {
    /// Optional enrichment. Never displace hits, cursor metadata or requested bodies.
    Short(String),
    /// A nearby declaration, not a resolved call or an additional search hit.
    Scope { line: usize, text: String },
    Requested {
        body: Option<String>,
        read: DefinitionRead,
    },
}

#[derive(Debug, Clone)]
pub struct DefinitionRead {
    pub encoding: RequestedEncoding,
    pub slices: Vec<serde_json::Value>,
}

impl std::fmt::Display for DefinitionRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut args = serde_json::json!({"slices": self.slices});
        if self.encoding != RequestedEncoding::Auto {
            args["encoding"] = encoding_cache_key(self.encoding).into();
        }
        write!(f, "read_slices {args}")
    }
}

#[derive(Debug, Clone)]
pub struct SearchLine {
    pub line_number: usize,
    pub text: Arc<str>,
    pub is_match: bool,
    /// UTF-8 byte start offset in `text` (when `is_match` is true).
    pub match_start: Option<usize>,
    /// UTF-8 byte end offset in `text` (when `is_match` is true).
    pub match_end: Option<usize>,
    /// Additional match spans on this line (populated by multiline scans with >1 match on a line).
    pub extra_match_spans: Vec<(usize, usize)>,
    pub annotation: Option<EnclosingTag>,
    pub definition: Option<Box<DefinitionPreview>>,
}

impl SearchLine {
    pub(crate) fn context(line_number: usize, text: Arc<str>) -> Self {
        Self {
            line_number,
            text,
            is_match: false,
            match_start: None,
            match_end: None,
            extra_match_spans: Vec::new(),
            annotation: None,
            definition: None,
        }
    }

    pub(crate) fn matched(
        line_number: usize,
        text: Arc<str>,
        match_span: Option<(usize, usize)>,
        extra_match_spans: Vec<(usize, usize)>,
    ) -> Self {
        Self {
            line_number,
            text,
            is_match: true,
            match_start: match_span.map(|(s, _)| s),
            match_end: match_span.map(|(_, e)| e),
            extra_match_spans,
            annotation: None,
            definition: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileMatches {
    pub file: String,
    pub abs_path: PathBuf,
    pub lines: Vec<SearchLine>,
    pub count: usize,
    pub source_rev: String,
}

#[derive(Debug, Clone, Default)]
pub struct SkipNotesInfo {
    /// Directories that could not be entered (permission/IO blind spots — unknown file count).
    pub unreachable_dirs: usize,
    pub unreachable_dir_samples: Vec<String>,
    pub skipped_errors: usize,
    pub skipped_samples: Vec<String>,
    pub encoding_skipped: usize,
    pub encoding_skipped_samples: Vec<String>,
    pub encoding_skipped_for: Option<String>,
    pub oversized_skipped: usize,
    pub oversized_samples: Vec<String>,
    /// Exact count of reached binary files skipped during text/regex scans.
    pub binary_skipped: usize,
}

impl SkipNotesInfo {
    pub fn is_empty(&self) -> bool {
        self.unreachable_dirs == 0
            && self.skipped_errors == 0
            && self.encoding_skipped == 0
            && self.oversized_skipped == 0
    }
}

#[derive(Debug, Default)]
struct SkipBucket {
    count: usize,
    samples: Vec<String>,
    seen: HashSet<String>,
}

impl SkipBucket {
    fn record(&mut self, sample: String) {
        if self.seen.insert(sample.clone()) {
            self.count += 1;
            if self.samples.len() < MAX_SKIP_SAMPLES {
                self.samples.push(sample);
            }
        }
    }

    fn merge(&mut self, count: usize, samples: &[String]) {
        if count == 0 {
            return;
        }
        let mut added = 0usize;
        for sample in samples {
            if self.seen.insert(sample.clone()) {
                added += 1;
                if self.samples.len() < MAX_SKIP_SAMPLES {
                    self.samples.push(sample.clone());
                }
            }
        }
        self.count += count.max(added);
    }
}

#[derive(Debug, Default)]
pub struct SkipTracker {
    encoding_skipped_for: Option<String>,
    unreachable_dirs: SkipBucket,
    unreadable: SkipBucket,
    encoding: SkipBucket,
    oversized: SkipBucket,
    binary_skipped: usize,
}

impl SkipTracker {
    pub fn new(encoding_label: Option<&str>) -> Self {
        let encoding_skipped_for = encoding_label.and_then(|label| {
            let norm = label.trim().to_ascii_lowercase();
            (!matches!(norm.as_str(), "" | "auto" | "utf-8" | "utf8")).then_some(norm)
        });
        Self {
            encoding_skipped_for,
            ..Self::default()
        }
    }

    pub fn record_unreadable(&mut self, sample: String) {
        self.unreadable.record(sample);
    }

    pub fn record_encoding_skip(&mut self, sample: String) {
        self.encoding.record(sample);
    }

    pub fn record_oversized(&mut self, sample: String) {
        self.oversized.record(sample);
    }

    pub fn record_binary(&mut self) {
        self.binary_skipped += 1;
    }

    pub fn merge_unreadable(&mut self, count: usize, samples: &[String]) {
        self.unreadable.merge(count, samples);
    }

    pub fn merge_unreachable_dirs(&mut self, count: usize, samples: &[String]) {
        self.unreachable_dirs.merge(count, samples);
    }

    pub fn to_info(&self) -> SkipNotesInfo {
        SkipNotesInfo {
            unreachable_dirs: self.unreachable_dirs.count,
            unreachable_dir_samples: self.unreachable_dirs.samples.clone(),
            skipped_errors: self.unreadable.count,
            skipped_samples: self.unreadable.samples.clone(),
            encoding_skipped: self.encoding.count,
            encoding_skipped_samples: self.encoding.samples.clone(),
            encoding_skipped_for: (self.encoding.count > 0)
                .then(|| self.encoding_skipped_for.clone())
                .flatten(),
            oversized_skipped: self.oversized.count,
            oversized_samples: self.oversized.samples.clone(),
            binary_skipped: self.binary_skipped,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TextSearchResult {
    pub files: Vec<FileMatches>,
    pub total_matches: usize,
    pub truncated: bool,
    pub budget_exceeded: bool,
    pub discovery_truncated: bool,
    pub single_file_skip_note: Option<String>,
    pub per_file_cap_files: Vec<String>,
    pub total_matched_files: Option<usize>,
    pub total_matched_files_lower_bound: bool,
    pub omitted_files: Vec<String>,
    pub external_base: Option<String>,
    pub empty_hint: Option<String>,
    pub skip_notes: SkipNotesInfo,
    pub skipped_default_noise: usize,
}

#[derive(Debug, Clone)]
pub struct ContentSectionData {
    pub result: TextSearchResult,
    pub max_line_chars: usize,
    pub sort_by: SortBy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SearchBody {
    pub text: String,
    pub coverage: agyrs_core::continuation::Coverage,
    pub page: Option<serde_json::Value>,
}

impl SearchBody {
    pub fn new(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    pub fn into_section(self, header: String) -> ExecutedQuerySection {
        let mut section = ExecutedQuerySection::ok(header, &self.text);
        section.result_page = self.page;
        section.with_coverage(self.coverage)
    }
}

#[derive(Debug, Clone)]
pub struct ExecutedQuerySection {
    pub header: String,
    pub text: String,
    pub is_error: bool,
    pub content_result: Option<ContentSectionData>,
    pub result_page: Option<serde_json::Value>,
    pub coverage: agyrs_core::continuation::Coverage,
}

impl ExecutedQuerySection {
    pub fn with_coverage(mut self, coverage: agyrs_core::continuation::Coverage) -> Self {
        if !coverage.complete() {
            self.text.insert_str(self.header.len(), " [partial]");
            self.header.push_str(" [partial]");
        }
        self.coverage = coverage;
        self
    }

    pub fn ok(header: String, body: &str) -> Self {
        Self {
            text: format!("{header}\n{body}"),
            header,
            is_error: false,
            content_result: None,
            result_page: None,
            coverage: Default::default(),
        }
    }

    pub fn err(header: String, message: &str) -> Self {
        let mut coverage = agyrs_core::continuation::Coverage::default();
        coverage.scan_gap("query_failed");
        Self {
            text: format!("{header}\nERROR: {message}"),
            header,
            is_error: true,
            content_result: None,
            result_page: None,
            coverage,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TextCost {
    pub chars: usize,
    pub bytes: usize,
}

impl TextCost {
    pub fn line(text: &str) -> Self {
        Self {
            chars: 1 + text.chars().count(),
            bytes: 1 + text.len(),
        }
    }

    pub fn fits(self, char_budget: usize, byte_budget: usize) -> bool {
        self.chars <= char_budget && self.bytes <= byte_budget
    }
}

impl std::ops::Add for TextCost {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self {
            chars: self.chars + rhs.chars,
            bytes: self.bytes + rhs.bytes,
        }
    }
}

impl std::ops::AddAssign for TextCost {
    fn add_assign(&mut self, rhs: Self) {
        self.chars += rhs.chars;
        self.bytes += rhs.bytes;
    }
}

pub fn measure_cost(text: &str) -> TextCost {
    TextCost {
        chars: text.chars().count(),
        bytes: text.len(),
    }
}

pub fn relative_prefix(base_cwd: &Path, search_root: &Path) -> Option<String> {
    relative_prefix_with_index(base_cwd, search_root, None)
}

pub(crate) fn relative_prefix_with_index(
    base_cwd: &Path,
    search_root: &Path,
    indexed: Option<&str>,
) -> Option<String> {
    use agyrs_core::paths::{rel_posix_under, to_posix_path, to_windows_io_path};

    let relative = rel_posix_under(base_cwd, search_root)?;
    let prefix = relative.trim_matches('/');
    if prefix.is_empty() || prefix == "." {
        return Some(String::new());
    }
    let canonical;
    let spelling = if let Some(indexed) = indexed {
        indexed
    } else if let Ok(path) = std::fs::canonicalize(to_windows_io_path(search_root)) {
        canonical = to_posix_path(&path.to_string_lossy());
        &canonical
    } else {
        return Some(prefix.to_owned());
    };
    let suffix = spelling
        .rmatch_indices('/')
        .nth(prefix.matches('/').count())
        .map_or(spelling, |(offset, _)| &spelling[offset + 1..]);
    if suffix.eq_ignore_ascii_case(prefix) || suffix.to_lowercase() == prefix.to_lowercase() {
        return Some(suffix.to_owned());
    }
    Some(prefix.to_owned())
}

pub fn abs_posix_display(path: &Path) -> String {
    let s = agyrs_core::paths::to_posix_path(&path.to_string_lossy());
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        if s.starts_with('/') {
            "/".to_string()
        } else {
            s
        }
    } else if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        format!("{trimmed}/")
    } else {
        trimmed.to_string()
    }
}

pub fn display_path_for_file_target(base_cwd: &Path, abs_file: &Path) -> String {
    relative_prefix(base_cwd, abs_file)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| abs_posix_display(abs_file))
}

fn has_camel_non_prod_suffix(stem: &str) -> bool {
    for suffix in ["Test", "Tests", "Mock", "Mocks", "Fixture", "Fixtures"] {
        if let Some(prefix) = stem.strip_suffix(suffix)
            && prefix
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Returns `true` when `path` is clearly a test, mock, fixture, example, or benchmark path.
/// Used only as a tie-break / overflow-prioritization signal, never as a hard filter.
pub(crate) fn is_non_prod_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    if agyrs_core::lang::is_test_path(Path::new(path)) {
        return true;
    }

    let mut segments = path.split(['/', '\\']).filter(|s| !s.is_empty());
    let Some(file_name) = segments.next_back() else {
        return false;
    };

    for dir in segments {
        if matches!(
            dir.to_ascii_lowercase().as_str(),
            "test"
                | "tests"
                | "__tests__"
                | "__mocks__"
                | "mocks"
                | "fixture"
                | "fixtures"
                | "testdata"
                | "examples"
                | "benches"
        ) {
            return true;
        }
    }

    let stem = match file_name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < file_name.len() => &file_name[..dot],
        _ => file_name,
    };
    if has_camel_non_prod_suffix(stem) {
        return true;
    }
    let stem_lower = stem.to_ascii_lowercase();
    matches!(
        stem_lower.as_str(),
        "test" | "tests" | "mock" | "mocks" | "fixture" | "fixtures"
    ) || stem_lower.starts_with("test_")
        || stem_lower.starts_with("mock_")
        || stem_lower.ends_with("_test")
        || stem_lower.ends_with("_tests")
        || stem_lower.ends_with(".test")
        || stem_lower.ends_with(".spec")
        || stem_lower.ends_with("_spec")
        || stem_lower.ends_with("_mock")
        || stem_lower.ends_with(".mock")
        || stem_lower.ends_with("_fixture")
        || stem_lower.ends_with(".fixture")
}

pub fn sort_by_mtime_desc<T, FPath, FKey>(
    items: &mut [T],
    get_abs: FPath,
    get_key: FKey,
    cancel: Option<&CancellationToken>,
) where
    T: Send + Sync,
    FPath: Fn(&T) -> PathBuf + Sync,
    FKey: Fn(&T) -> &str + Sync,
{
    if items.len() <= 1 || cancel.is_some_and(CancellationToken::is_cancelled) {
        return;
    }
    let mtimes: Vec<Option<SystemTime>> = items
        .par_iter()
        .map(|item| {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return None;
            }
            let abs = get_abs(item);
            std::fs::metadata(&abs)
                .or_else(|_| std::fs::symlink_metadata(&abs))
                .ok()
                .and_then(|m| m.modified().ok())
        })
        .collect();
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return;
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        mtimes[b]
            .cmp(&mtimes[a])
            .then_with(|| get_key(&items[a]).cmp(get_key(&items[b])))
    });
    // Apply permutation in-place without requiring Clone on T.
    let mut visited = vec![false; items.len()];
    for start in 0..items.len() {
        if visited[start] || order[start] == start {
            continue;
        }
        let mut cur = start;
        visited[cur] = true;
        while !visited[order[cur]] {
            let next = order[cur];
            items.swap(cur, next);
            cur = next;
            visited[cur] = true;
        }
    }
}

#[cfg(test)]
mod types_tests {
    use super::*;

    #[test]
    fn indexed_spelling_corrects_nested_cwd_without_replacing_link_aliases() {
        let cwd = Path::new(r"D:\repo\app");
        for (query, expected) in [("SRC/Lib", "src/lib"), ("link/Lib", "link/Lib")] {
            assert_eq!(
                relative_prefix_with_index(cwd, &cwd.join(query), Some("app/src/lib")).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn relative_prefix_never_panics_on_windows_non_ascii_paths() {
        assert_eq!(
            relative_prefix(Path::new(r"D:\中文a"), Path::new(r"D:\a\测试")),
            None
        );
        assert_eq!(
            relative_prefix(Path::new(r"d:\中文a"), Path::new(r"D:\中文a\sub\目录")),
            Some("sub/目录".to_string())
        );
    }

    #[test]
    fn enum_from_str_trims_and_lowercases_consistently() {
        assert_eq!(" CONTENT ".parse::<OutputMode>(), Ok(OutputMode::Content));
        assert_eq!(
            " Files_With_Matches\t".parse::<OutputMode>(),
            Ok(OutputMode::FilesWithMatches)
        );
        assert_eq!(" Count ".parse::<OutputMode>(), Ok(OutputMode::Count));
        assert_eq!("SUMMARY".parse::<OutputMode>(), Ok(OutputMode::Summary));
        assert_eq!(" totals ".parse::<OutputMode>(), Ok(OutputMode::Totals));
        assert!("unknown".parse::<OutputMode>().is_err());

        assert_eq!(" Path ".parse::<SortBy>(), Ok(SortBy::Path));
        assert_eq!(" MTIME\n".parse::<SortBy>(), Ok(SortBy::Mtime));
        assert!("size".parse::<SortBy>().is_err());

        assert_eq!(" File ".parse::<GlobKind>(), Ok(GlobKind::File));
        assert_eq!(" DIRECTORY ".parse::<GlobKind>(), Ok(GlobKind::Directory));
        assert_eq!("\tALL ".parse::<GlobKind>(), Ok(GlobKind::All));
        assert!("symlink".parse::<GlobKind>().is_err());
    }

    #[test]
    fn is_non_prod_path_classifies_tests_fixtures_mocks_and_prod_cleanly() {
        for non_prod in [
            "tests/worker.rs",
            "a_crate/tests/worker_test.rs",
            "src/worker_test.rs",
            "src/worker_tests.rs",
            "src/worker.test.ts",
            "src/worker.spec.tsx",
            "src/__tests__/worker.js",
            "src/__mocks__/client.ts",
            "crates/foo/fixtures/sample.rs",
            "pkg/testdata/input.json",
            "examples/demo.rs",
            "benches/bench_search.rs",
            "src/test_runner.py",
            "src/WorkerTest.java",
            "src/ClientMock.kt",
            "src/mock_client.rs",
            "src/client_fixture.rs",
            "src/tests.rs",
        ] {
            assert!(is_non_prod_path(non_prod), "expected non-prod: {non_prod}");
        }

        for prod in [
            "",
            "/",
            "src/worker.rs",
            "src/latest.rs",
            "src/contest.rs",
            "src/attestation.rs",
            "crates/agyrs-snapshot/src/lib.rs",
            "src/a/UP.rs",
            "src/UserProfile.rs",
            "src/中文模块.rs",
        ] {
            assert!(!is_non_prod_path(prod), "expected prod: {prod}");
        }
    }
}
