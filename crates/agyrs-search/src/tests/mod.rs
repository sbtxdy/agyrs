mod ast_enclosing;
mod ast_modes_and_caps;
mod audit_regressions;
mod coverage_and_glob_kind;
mod fuzzy_and_spill;
mod glob_filters_depth_and_omitted;
mod glob_git_budget;
mod indexed_lockfile_and_paths;
mod paging;
mod path_suggestions;
mod paths_encoding_and_omitted;
mod proptest_invariants;
mod search_and_parse;
#[path = "../../../../tests/spill_env.rs"]
pub(super) mod spill_env;
mod structural;
mod symbol;

use agyrs_core::{AstAnalyzer, NoiseKind, NoiseSpan, OutlineSymbol};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) struct TempWorkspace {
    pub(super) root: PathBuf,
}

impl TempWorkspace {
    pub(super) fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("agyrs-search-{prefix}-{pid}-{nanos}-{seq}"));
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }

    pub(super) fn write_file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&p, content).expect("write file");
        p
    }

    pub(super) fn write_bytes(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&p, bytes).expect("write bytes");
        p
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) struct MockAstAnalyzer {
    calls: AtomicUsize,
    noise_calls: AtomicUsize,
}

impl MockAstAnalyzer {
    pub(super) fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            noise_calls: AtomicUsize::new(0),
        }
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    pub(super) fn noise_call_count(&self) -> usize {
        self.noise_calls.load(Ordering::Relaxed)
    }
}

fn mock_extract_line_noise_spans(line_number: usize, line: &str) -> Vec<NoiseSpan> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(NoiseSpan {
                line: line_number,
                start_byte: start,
                end_byte: i,
                kind: NoiseKind::StringLiteral,
            });
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            spans.push(NoiseSpan {
                line: line_number,
                start_byte: i,
                end_byte: bytes.len(),
                kind: NoiseKind::Comment,
            });
            break;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            let end = if i + 1 < bytes.len() {
                i += 2;
                i
            } else {
                i = bytes.len();
                bytes.len()
            };
            spans.push(NoiseSpan {
                line: line_number,
                start_byte: start,
                end_byte: end,
                kind: NoiseKind::Comment,
            });
            continue;
        }
        i += 1;
    }
    spans
}

impl AstAnalyzer for MockAstAnalyzer {
    fn is_supported_path(&self, path: &Path) -> bool {
        path.extension().and_then(|e| e.to_str()) == Some("rs")
    }

    fn extract_symbols(&self, _path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut out = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            let code_head = trimmed
                .strip_prefix("/*")
                .and_then(|s| s.split_once("*/").map(|(_, rest)| rest.trim_start()))
                .unwrap_or(trimmed);
            if let Some(rest) = code_head.strip_prefix("fn ")
                && let Some(name) = rest.split('(').next()
            {
                let start_line = idx + 1;
                let mut end_line = start_line;
                for (j, l) in lines.iter().enumerate().skip(idx) {
                    if l.trim() == "}" {
                        end_line = j + 1;
                        break;
                    }
                }
                out.push(OutlineSymbol {
                    name: name.trim().to_string(),
                    kind: "fn".to_string(),
                    start_line,
                    end_line,
                    decl_line: start_line,
                    exported: false,
                    inline_test: false,
                    name_position: None,
                    detail: None,
                    fields: Vec::new(),
                    children: Vec::new(),
                });
            } else if let Some(rest) = code_head.strip_prefix("const ")
                && let Some(name) = rest.split(':').next()
            {
                let ln = idx + 1;
                out.push(OutlineSymbol {
                    name: name.trim().to_string(),
                    kind: "const".to_string(),
                    start_line: ln,
                    end_line: ln,
                    decl_line: ln,
                    exported: false,
                    inline_test: false,
                    name_position: None,
                    detail: None,
                    fields: Vec::new(),
                    children: Vec::new(),
                });
            }
        }
        out
    }

    fn extract_noise_spans(&self, _path: &Path, source: &str) -> Vec<NoiseSpan> {
        self.noise_calls.fetch_add(1, Ordering::Relaxed);
        let mut spans = Vec::new();
        for (idx, raw_line) in source.split('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            spans.extend(mock_extract_line_noise_spans(idx + 1, line));
        }
        spans
    }
}
