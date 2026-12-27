//! Lightweight scanners for SQL, Diff/Patch, CSV/TSV, Makefile, and Dockerfile.

use agyrs_core::OutlineSymbol;
use agyrs_core::budget::slice_safe_chars;
use regex::Regex;
use std::sync::OnceLock;

use crate::ts::extract::{clean_name, leaf_symbol};

// ---------- SQL ----------

fn sql_create_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:(?:GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|MATERIALIZED|UNLOGGED|EXTERNAL)\s+)*(TABLE|VIEW|INDEX|FUNCTION|PROCEDURE|TRIGGER|TYPE|SCHEMA)\s+(?:CONCURRENTLY\s+)?(?:IF\s+NOT\s+EXISTS\s+)?((?:(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][\w$]*)\s*\.\s*)*(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][\w$]*))"#,
        )
        .expect("valid sql regex")
    })
}

fn dollar_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\$(?:[A-Za-z_]\w*)?\$").expect("valid dollar tag regex"))
}

struct SqlScanState {
    in_block_comment: bool,
    in_single_quote: bool,
    dollar_tag: Option<String>,
}

fn scan_sql_line(line: &str, state: &mut SqlScanState) -> (String, bool, bool) {
    let started_inside =
        state.in_block_comment || state.in_single_quote || state.dollar_tag.is_some();
    let bytes = line.as_bytes();
    let mut code = String::new();
    let mut has_semi = false;
    let mut k = 0usize;

    while k < bytes.len() {
        let b = bytes[k];
        let next = bytes.get(k + 1).copied();
        if state.in_block_comment {
            if b == b'*' && next == Some(b'/') {
                state.in_block_comment = false;
                k += 2;
            } else {
                k += 1;
            }
            continue;
        }
        if let Some(ref tag) = state.dollar_tag {
            if b == b'$' && line[k..].starts_with(tag.as_str()) {
                k += tag.len();
                state.dollar_tag = None;
            } else {
                k += 1;
            }
            continue;
        }
        if state.in_single_quote {
            if b == b'\'' {
                if next == Some(b'\'') {
                    k += 2;
                } else {
                    state.in_single_quote = false;
                    k += 1;
                }
            } else {
                k += 1;
            }
            continue;
        }
        if line.is_char_boundary(k)
            && let Some(len) = quoted_identifier(&line[k..])
        {
            code.push_str(&line[k..k + len]);
            k += len;
            continue;
        }
        if b == b'-' && next == Some(b'-') {
            break;
        }
        if b == b'/' && next == Some(b'*') {
            code.push(' ');
            state.in_block_comment = true;
            k += 2;
            continue;
        }
        if b == b'\'' {
            state.in_single_quote = true;
            k += 1;
            continue;
        }
        if b == b'$'
            && (k == 0 || !(bytes[k - 1].is_ascii_alphanumeric() || bytes[k - 1] == b'_'))
            && let Some(m) = dollar_tag_re().find(&line[k..])
        {
            state.dollar_tag = Some(m.as_str().to_string());
            k += m.end();
            continue;
        }
        if b == b';' {
            has_semi = true;
        }
        if line.is_char_boundary(k)
            && let Some(ch) = line[k..].chars().next()
        {
            code.push(ch);
            k += ch.len_utf8();
        } else {
            k += 1;
        }
    }
    (code, has_semi, started_inside)
}

fn trim_trailing_blank_or_comment(
    lines: &[&str],
    start_line: usize,
    mut end_line: usize,
    comment_prefix: &str,
) -> usize {
    while end_line > start_line {
        let t = lines.get(end_line - 1).map_or("", |l| l.trim());
        if !t.is_empty() && !t.starts_with(comment_prefix) {
            break;
        }
        end_line -= 1;
    }
    end_line.max(start_line)
}

fn clean_sql_name(raw: &str) -> String {
    raw.split('.')
        .map(|seg| {
            let t = seg.trim();
            t.trim_start_matches(['"', '`', '['])
                .trim_end_matches(['"', '`', ']'])
        })
        .collect::<Vec<_>>()
        .join(".")
}

// Return the end of a quoted identifier, including doubled delimiters.
fn quoted_identifier(text: &str) -> Option<usize> {
    let end = match *text.as_bytes().first()? {
        b'"' | b'`' => text.as_bytes()[0],
        b'[' => b']',
        _ => return None,
    };
    let bytes = text.as_bytes();
    let mut at = 1;
    while at < bytes.len() {
        if bytes[at] == end {
            at += 1;
            if bytes.get(at) != Some(&end) {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

#[derive(Default)]
struct TableColumns {
    depth: usize,
    done: bool,
    expecting_column: bool,
}

impl TableColumns {
    fn scan(&mut self, mut code: &str, line: usize, table: &mut OutlineSymbol) {
        while !self.done {
            code = code.trim_start();
            let Some(first) = code.chars().next() else {
                break;
            };
            if self.depth == 0 && first != '(' {
                // CREATE TABLE AS SELECT and LIKE have no column list.
                self.done = true;
                return;
            }
            if let Some(end) = quoted_identifier(code) {
                if self.expecting_column {
                    let delimiter = &code[end - 1..end];
                    let name = code[1..end - 1].replace(&delimiter.repeat(2), delimiter);
                    self.add_column(table, name, line);
                }
                code = &code[end..];
                continue;
            }
            match first {
                '(' => {
                    self.depth += 1;
                    self.expecting_column = self.depth == 1;
                }
                ')' => {
                    self.depth -= 1;
                    self.done = self.depth == 0;
                }
                ',' if self.depth == 1 => {
                    self.expecting_column = true;
                }
                _ if self.expecting_column => {
                    let end = code
                        .find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
                        .unwrap_or(code.len());
                    let name = &code[..end];
                    let keyword = name.to_ascii_uppercase();
                    if matches!(
                        keyword.as_str(),
                        "PRIMARY"
                            | "UNIQUE"
                            | "CHECK"
                            | "FOREIGN"
                            | "CONSTRAINT"
                            | "INDEX"
                            | "KEY"
                            | "EXCLUDE"
                            | "LIKE"
                            | "FULLTEXT"
                            | "SPATIAL"
                            | "PERIOD"
                    ) {
                        self.expecting_column = false;
                    } else {
                        self.add_column(table, name.into(), line);
                    }
                }
                _ => {}
            }
            code = &code[first.len_utf8()..];
        }
    }

    fn add_column(&mut self, table: &mut OutlineSymbol, name: String, line: usize) {
        self.expecting_column = false;
        if name.is_empty() {
            return;
        }
        if table.fields.len() < 256 {
            table.fields.push(name.clone());
        }
        if table.children.len() < 256 {
            table
                .children
                .push(leaf_symbol("column", name, (line, line), true));
        }
    }
}
pub(crate) fn extract_sql_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut symbols: Vec<OutlineSymbol> = Vec::new();
    let mut state = SqlScanState {
        in_block_comment: false,
        in_single_quote: false,
        dollar_tag: None,
    };
    let mut active_idx: Option<usize> = None;
    let mut columns = TableColumns::default();

    for (i, &line) in lines.iter().enumerate() {
        let (code, has_semi, started_inside) = scan_sql_line(line, &mut state);
        let mut body = code.as_str();
        if !started_inside && let Some(caps) = sql_create_re().captures(&code) {
            if let Some(prev) = active_idx.take() {
                let start = symbols[prev].start_line;
                symbols[prev].end_line = trim_trailing_blank_or_comment(lines, start, i, "--");
            }
            let kind = caps[1].to_ascii_lowercase();
            let name = clean_sql_name(&caps[2]);
            body = &code[caps.get(2).expect("SQL name capture").end()..];
            columns = TableColumns::default();
            symbols.push(leaf_symbol(kind, name, (i + 1, i + 1), true));
            active_idx = Some(symbols.len() - 1);
        }
        if let Some(idx) = active_idx
            && symbols[idx].kind == "table"
        {
            columns.scan(body, i + 1, &mut symbols[idx]);
        }
        if let Some(idx) = active_idx
            && has_semi
        {
            symbols[idx].end_line = i + 1;
            active_idx = None;
        }
    }

    if let Some(idx) = active_idx {
        let start = symbols[idx].start_line;
        symbols[idx].end_line = trim_trailing_blank_or_comment(lines, start, lines.len(), "--");
    }
    symbols
}

// ---------- Diff / Patch ----------

fn diff_hunk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)$").expect("valid hunk regex")
    })
}

fn strip_git_prefix(raw: &str) -> String {
    let mut cleaned = raw.trim().to_string();
    if cleaned.starts_with('"') && cleaned.ends_with('"') && cleaned.len() >= 2 {
        cleaned = cleaned[1..cleaned.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
    }
    if let Some(rest) = cleaned
        .strip_prefix("a/")
        .or_else(|| cleaned.strip_prefix("b/"))
    {
        rest.to_string()
    } else {
        cleaned
    }
}

fn parse_diff_git_target(rest: &str) -> String {
    let trimmed = rest.trim();
    if let Some(pos) = trimmed.rfind(" b/") {
        return strip_git_prefix(&trimmed[pos + 1..]);
    }
    let last = trimmed.split_whitespace().next_back().unwrap_or(trimmed);
    strip_git_prefix(last)
}

fn parse_diff_header_path(rest: &str) -> String {
    let trimmed = rest.trim();
    let candidate = trimmed.split('\t').next().unwrap_or(trimmed);
    strip_git_prefix(candidate)
}

fn format_hunk_name(range_part: &str, raw_ctx: &str) -> String {
    let ctx = raw_ctx.trim();
    if ctx.is_empty() {
        return range_part.to_string();
    }
    if ctx.chars().count() > 80 {
        format!("{range_part} {}...", slice_safe_chars(ctx, 77))
    } else {
        format!("{range_part} {ctx}")
    }
}

struct ActiveHunk {
    file_idx: Option<usize>,
    hunk_idx: usize,
    rem_old: usize,
    rem_new: usize,
}

pub(crate) fn extract_diff_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut symbols: Vec<OutlineSymbol> = Vec::new();
    let mut current_file_idx: Option<usize> = None;
    let mut has_git_header = false;
    let mut pending_minus: Option<(usize, String)> = None;
    let mut active_hunk: Option<ActiveHunk> = None;

    for (i, &line) in lines.iter().enumerate() {
        let line_no = i + 1;

        if let Some(mut hunk) = active_hunk.take() {
            let mut consumed = false;
            if line.starts_with('\\') {
                consumed = true;
            } else if line.starts_with(' ') || line.is_empty() {
                hunk.rem_old = hunk.rem_old.saturating_sub(1);
                hunk.rem_new = hunk.rem_new.saturating_sub(1);
                consumed = true;
            } else if line.starts_with('-') && !line.starts_with("--- ") {
                hunk.rem_old = hunk.rem_old.saturating_sub(1);
                consumed = true;
            } else if line.starts_with('+') && !line.starts_with("+++ ") {
                hunk.rem_new = hunk.rem_new.saturating_sub(1);
                consumed = true;
            }
            if consumed {
                if let Some(fi) = hunk.file_idx {
                    symbols[fi].children[hunk.hunk_idx].end_line = line_no;
                    symbols[fi].end_line = symbols[fi].end_line.max(line_no);
                } else {
                    symbols[hunk.hunk_idx].end_line = line_no;
                }
                if hunk.rem_old > 0 || hunk.rem_new > 0 {
                    active_hunk = Some(hunk);
                }
                continue;
            }
        }

        if let Some(rest) = line.strip_prefix("diff --git ") {
            pending_minus = None;
            has_git_header = true;
            symbols.push(leaf_symbol(
                "file",
                parse_diff_git_target(rest),
                (line_no, line_no),
                true,
            ));
            current_file_idx = Some(symbols.len() - 1);
            continue;
        }

        if let Some(rest) = line.strip_prefix("--- ") {
            pending_minus = Some((i, parse_diff_header_path(rest)));
            if let Some(fi) = current_file_idx
                && has_git_header
                && symbols[fi].children.is_empty()
            {
                symbols[fi].end_line = line_no;
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let plus = parse_diff_header_path(rest);
            let minus = pending_minus
                .as_ref()
                .map(|(_, p)| p.as_str())
                .unwrap_or("");
            let resolved = if !plus.is_empty() && plus != "/dev/null" {
                plus
            } else if !minus.is_empty() && minus != "/dev/null" {
                minus.to_string()
            } else {
                rest.trim().to_string()
            };
            if let Some(fi) = current_file_idx
                && has_git_header
                && symbols[fi].children.is_empty()
            {
                if !resolved.is_empty() {
                    symbols[fi].name = resolved;
                }
                symbols[fi].end_line = line_no;
            } else {
                let start = match pending_minus {
                    Some((mi, _)) if mi + 1 == i => mi + 1,
                    _ => line_no,
                };
                symbols.push(leaf_symbol("file", resolved, (start, line_no), true));
                current_file_idx = Some(symbols.len() - 1);
                has_git_header = false;
            }
            pending_minus = None;
            continue;
        }

        if let Some(caps) = diff_hunk_re().captures(line) {
            let old_cnt = caps
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1);
            let new_cnt = caps
                .get(4)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1);
            let range_end = line[2..].find("@@").map_or(line.len(), |p| p + 4);
            let name = format_hunk_name(&line[..range_end], &caps[5]);
            let sym = leaf_symbol("hunk", name, (line_no, line_no), true);
            let hunk_idx = if let Some(fi) = current_file_idx {
                symbols[fi].end_line = symbols[fi].end_line.max(line_no);
                symbols[fi].children.push(sym);
                symbols[fi].children.len() - 1
            } else {
                symbols.push(sym);
                symbols.len() - 1
            };
            if old_cnt > 0 || new_cnt > 0 {
                active_hunk = Some(ActiveHunk {
                    file_idx: current_file_idx,
                    hunk_idx,
                    rem_old: old_cnt,
                    rem_new: new_cnt,
                });
            }
            continue;
        }

        if line == "-- " {
            current_file_idx = None;
            has_git_header = false;
        }
    }

    symbols
}

// ---------- CSV / TSV ----------

fn parse_csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    fields.push(cur.trim().to_string());
    fields
}

pub(crate) fn extract_delimited_symbols(
    lines: &[&str],
    kind: &str,
    delimiter: char,
) -> Vec<OutlineSymbol> {
    let Some((header_idx, &header_line)) =
        lines.iter().enumerate().find(|(_, l)| !l.trim().is_empty())
    else {
        return Vec::new();
    };
    let raw_cols: Vec<String> = if delimiter == ',' {
        parse_csv_fields(header_line)
    } else {
        header_line
            .split(delimiter)
            .map(|c| {
                let t = c.trim();
                t.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(t)
                    .to_string()
            })
            .collect()
    };
    let cols: Vec<String> = raw_cols
        .into_iter()
        .enumerate()
        .map(|(idx, c)| {
            let cleaned = clean_name(&c, 28);
            if cleaned.is_empty() {
                format!("col_{}", idx + 1)
            } else if c.chars().count() > 28 {
                format!("{}…", slice_safe_chars(&cleaned, 27))
            } else {
                cleaned
            }
        })
        .collect();
    if cols.is_empty() {
        return Vec::new();
    }

    let row_count = lines
        .iter()
        .skip(header_idx + 1)
        .filter(|l| !l.trim().is_empty())
        .count();

    let mut shown = Vec::new();
    let mut preview_len = 0usize;
    for col in &cols {
        if shown.len() >= 10 {
            break;
        }
        let col_chars = col.chars().count();
        let add = if shown.is_empty() {
            col_chars
        } else {
            col_chars + 2
        };
        if !shown.is_empty() && preview_len + add > 120 {
            break;
        }
        shown.push(col.as_str());
        preview_len += add;
    }
    let omitted = cols.len().saturating_sub(shown.len());
    let preview = if omitted > 0 {
        format!("{}, ... (+{omitted} more)", shown.join(", "))
    } else {
        shown.join(", ")
    };

    vec![leaf_symbol(
        kind,
        format!("columns ({}): {preview} [{row_count} rows]", cols.len()),
        (1, lines.len()),
        true,
    )]
}

// ---------- Makefile ----------

const MAKE_SPECIAL_TARGETS: &[&str] = &[
    ".PHONY",
    ".SUFFIXES",
    ".DEFAULT",
    ".PRECIOUS",
    ".INTERMEDIATE",
    ".SECONDARY",
    ".SECONDEXPANSION",
    ".DELETE_ON_ERROR",
    ".IGNORE",
    ".LOW_RESOLUTION_TIME",
    ".SILENT",
    ".EXPORT_ALL_VARIABLES",
    ".NOTPARALLEL",
    ".ONESHELL",
    ".POSIX",
];

fn is_make_define(line: &str) -> bool {
    let mut words = line.split_ascii_whitespace();
    let keyword = words.find(|w| !matches!(*w, "override" | "export" | "private" | "unexport"));
    keyword == Some("define")
        && words.next().is_some_and(|name| {
            !name.starts_with([':', '='])
                && !name.starts_with("+=")
                && !name.starts_with("?=")
                && !name.starts_with("!=")
        })
}

fn make_line_continues(line: &str) -> bool {
    // A backslash followed by spaces or tabs escapes whitespace, not the newline.
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

pub(crate) fn extract_makefile_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut symbols = Vec::new();
    let mut define_starts = Vec::new();
    let mut active_rule: Option<&mut OutlineSymbol> = None;
    let mut i = 0;
    while let Some(&line) = lines.get(i) {
        let start = i + 1;
        i += 1;
        while i < lines.len() && make_line_continues(lines[i - 1]) {
            i += 1;
        }
        if line.starts_with('\t') {
            if let Some(rule) = active_rule.as_mut() {
                rule.end_line = i;
            }
            continue;
        }
        let code = line.split('#').next().unwrap_or_default().trim();
        if code.is_empty() {
            continue;
        }
        active_rule = None;
        // Discard provisional rules only on a matching endef. An unfinished
        // outer define must not hide later rules or undo a closed inner block.
        if is_make_define(code) {
            define_starts.push(symbols.len());
            continue;
        }
        if code == "endef" {
            if let Some(start) = define_starts.pop() {
                symbols.truncate(start);
            }
            continue;
        }
        let Some((target, suffix)) = code.split_once(':') else {
            continue;
        };
        if suffix.starts_with('=') || suffix.starts_with(":=") || suffix.starts_with("::=") {
            continue;
        }
        let target = target.trim_end();
        let valid_target = !target.is_empty()
            && target.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'%' | b'-')
            });
        if !valid_target || MAKE_SPECIAL_TARGETS.contains(&target) {
            continue;
        }
        symbols.push(leaf_symbol("target", target, (start, i), true));
        active_rule = symbols.last_mut();
    }
    symbols
}

// ---------- Dockerfile ----------

fn docker_from_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*FROM\s+(?:--platform=\S+\s+)?(\S+)(?:\s+AS\s+([A-Za-z0-9_.-]+))?")
            .expect("valid docker FROM regex")
    })
}

pub(crate) fn extract_dockerfile_symbols(lines: &[&str]) -> Vec<OutlineSymbol> {
    let mut stages = Vec::new();
    for (i, &line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(caps) = docker_from_re().captures(line) {
            let image = &caps[1];
            let name = match caps.get(2) {
                Some(stage) => format!("{image} AS {}", stage.as_str()),
                None => image.to_string(),
            };
            stages.push(leaf_symbol("stage", name, (i + 1, lines.len()), true));
        }
    }

    for idx in 0..stages.len() {
        let start = stages[idx].start_line;
        let raw_end = if idx + 1 < stages.len() {
            stages[idx + 1].start_line.saturating_sub(1)
        } else {
            lines.len()
        };
        stages[idx].end_line = trim_trailing_blank_or_comment(lines, start, raw_end, "#");
    }
    stages
}
