use super::fallback::{SkeletonCaps, SkeletonSource, render_symbol_skeleton};
use super::window::Window;
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, compute_floored_water_fill_budgets,
    json_string_encoded_len, slice_prefix_for_json_budget, slice_safe_chars,
};
mod page;
pub(super) use page::Page;

// The MCP adapter charges JSON escaping before sending the text. Count only the
// string contents here; the single pair of quotes is reserved once in render().
pub(super) fn wire_bytes(s: &str) -> usize {
    json_string_encoded_len(s) - 2
}

fn wire_prefix(s: &str, content_budget: usize) -> &str {
    slice_prefix_for_json_budget(s, content_budget.saturating_add(2))
}

pub(super) struct FileResult {
    pub source: Option<std::sync::Arc<str>>,
    pub display: String,
    /// Absolute path and explicitly requested decoding for standalone continuations.
    pub encoded_source: Option<(String, String)>,
    pub rev: String,
    pub lines: usize,
    pub windows: Vec<Window>,
}

pub(super) struct SliceError {
    pub order: usize,
    pub display: String,
    pub message: String,
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Slice(&'a FileResult, &'a Window, usize, usize),
    Error(&'a SliceError, usize),
}

impl Entry<'_> {
    fn order(self) -> usize {
        match self {
            Self::Slice(_, w, _, _) => w.order,
            Self::Error(e, _) => e.order,
        }
    }
}

#[derive(Clone, Copy)]
enum LocKind {
    SliceMid {
        line: usize,
        total_lines: usize,
        range_end: Option<usize>,
    },
    SliceOmitted {
        line: usize,
        range_end: Option<usize>,
    },
    ErrorOmitted,
    ErrorMid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TruncationMode {
    None,
    FullHintOnly,
    AllowCompact,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoteTier {
    Rich,
    FullHint,
    Compact,
}

impl LocKind {
    fn is_omitted(self) -> bool {
        matches!(self, Self::SliceOmitted { .. } | Self::ErrorOmitted)
    }
}

#[derive(Clone, Copy)]
struct Location<'a> {
    path: &'a str,
    order: usize,
    entry_idx: usize,
    remaining_after: usize,
    kind: LocKind,
}

#[derive(Clone)]
struct Boundary<'a> {
    bytes: usize,
    wire_bytes: usize,
    chars: usize,
    loc: Location<'a>,
    is_dangling_header: bool,
}

#[derive(Clone)]
struct Writer<'a> {
    output: String,
    chars: usize,
    wire_bytes: usize,
    byte_cap: usize,
    char_cap: usize,
    boundaries: Vec<Boundary<'a>>,
    truncation: TruncationMode,
}

impl FileResult {
    pub(super) fn resume_hint(&self, start: usize, end: usize) -> String {
        let format_slice = |path: &str| {
            let quoted = serde_json::to_string(path).unwrap_or_else(|_| format!("{path:?}"));
            format!(r#"{{"path":{quoted},"start_line":{start},"end_line":{end}}}"#)
        };
        if let Some((path, encoding)) = &self.encoded_source {
            let quoted_enc =
                serde_json::to_string(encoding).unwrap_or_else(|_| format!("{encoding:?}"));
            let slice = format_slice(path);
            format!(r#"[resume request: {{"encoding":{quoted_enc},"slices":[{slice}]}}]"#)
        } else {
            format!("[resume slice: {}]", format_slice(&self.display))
        }
    }

    pub(super) fn compact_encoded_hint(
        &self,
        input: usize,
        start: usize,
        end: usize,
    ) -> Option<String> {
        self.encoded_source.as_ref().map(|(_, encoding)| {
            format!("[slices[{input}]: L{start}-L{end}; top-level encoding={encoding}]")
        })
    }
}

fn format_compact_slice_notes(
    file: &FileResult,
    order: usize,
    rem: usize,
    line: usize,
    resume_end: usize,
    prefix: &str,
) -> Vec<String> {
    if let Some(compact) = file.compact_encoded_hint(order, line, resume_end) {
        vec![format!("{prefix}{compact}")]
    } else if rem == 0 {
        vec![format!("{prefix}[slices[{order}]: L{line}-L{resume_end}]")]
    } else {
        vec![
            format!("{prefix}[slices[{order}]: L{line}-L{resume_end}; +{rem} more]"),
            format!("{prefix}[slices[{order}]: L{line}-L{resume_end}]"),
        ]
    }
}

fn format_slice_notes(
    file: &FileResult,
    loc: Location<'_>,
    prefix: &str,
    tier: NoteTier,
) -> Vec<String> {
    let rem = loc.remaining_after;
    let plural = if rem == 1 { "" } else { "s" };
    match loc.kind {
        LocKind::SliceMid {
            line,
            total_lines,
            range_end,
        } => {
            let last = line.saturating_sub(1);
            let resume_end = range_end.unwrap_or(total_lines);
            match tier {
                NoteTier::Rich => {
                    let resume = file.resume_hint(line, resume_end);
                    if rem == 0 {
                        vec![format!(
                            "{prefix}[{} truncated at L{last}/{total_lines}] {resume}",
                            file.display
                        )]
                    } else {
                        vec![
                            format!(
                                "{prefix}[{} truncated at L{last}/{total_lines}; {rem} more slice{plural} omitted] {resume}",
                                file.display
                            ),
                            format!(
                                "{prefix}[{} truncated at L{last}/{total_lines}; +{rem} more] {resume}",
                                file.display
                            ),
                            format!(
                                "{prefix}[{} truncated at L{last}/{total_lines}] {resume}",
                                file.display
                            ),
                        ]
                    }
                }
                NoteTier::FullHint => {
                    vec![format!("{prefix}{}", file.resume_hint(line, resume_end))]
                }
                NoteTier::Compact => {
                    format_compact_slice_notes(file, loc.order, rem, line, resume_end, prefix)
                }
            }
        }
        LocKind::SliceOmitted { line, range_end } => {
            let resume_end = range_end.unwrap_or(file.lines);
            match tier {
                NoteTier::Rich => {
                    let resume = file.resume_hint(line, resume_end);
                    if rem == 0 {
                        vec![
                            format!("{prefix}[{} omitted for budget] {resume}", file.display),
                            format!("{prefix}{resume}"),
                        ]
                    } else {
                        vec![
                            format!(
                                "{prefix}[{} omitted for budget; {rem} more slice{plural} omitted] {resume}",
                                file.display
                            ),
                            format!(
                                "{prefix}[{} omitted for budget; +{rem} more] {resume}",
                                file.display
                            ),
                            format!("{prefix}{resume}"),
                        ]
                    }
                }
                NoteTier::FullHint => {
                    vec![format!("{prefix}{}", file.resume_hint(line, resume_end))]
                }
                NoteTier::Compact => {
                    format_compact_slice_notes(file, loc.order, rem, line, resume_end, prefix)
                }
            }
        }
        LocKind::ErrorOmitted | LocKind::ErrorMid => Vec::new(),
    }
}

fn format_error_notes(loc: Location<'_>, prefix: &str) -> Vec<String> {
    let rem = loc.remaining_after;
    let plural = if rem == 1 { "" } else { "s" };
    match loc.kind {
        LocKind::ErrorOmitted => {
            if rem == 0 {
                vec![
                    format!(
                        "{prefix}[slices[{}] ({}) omitted for budget]",
                        loc.order, loc.path
                    ),
                    format!("{prefix}[slices[{}] omitted for budget]", loc.order),
                ]
            } else {
                vec![
                    format!(
                        "{prefix}[slices[{}] ({}) omitted for budget; {rem} more slice{plural} omitted]",
                        loc.order, loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}] omitted for budget; +{rem} more]",
                        loc.order
                    ),
                    format!("{prefix}[slices[{}] omitted for budget]", loc.order),
                ]
            }
        }
        LocKind::ErrorMid => {
            if rem == 0 {
                vec![
                    format!(
                        "{prefix}[slices[{}] ({}) error truncated for budget]",
                        loc.order, loc.path
                    ),
                    format!("{prefix}[slices[{}] truncated for budget]", loc.order),
                ]
            } else {
                vec![
                    format!(
                        "{prefix}[slices[{}] ({}) error truncated for budget; {rem} more slice{plural} omitted]",
                        loc.order, loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}] truncated for budget; +{rem} more]",
                        loc.order
                    ),
                    format!("{prefix}[slices[{}] truncated for budget]", loc.order),
                ]
            }
        }
        LocKind::SliceMid { .. } | LocKind::SliceOmitted { .. } => Vec::new(),
    }
}

impl<'a> Writer<'a> {
    fn append(&mut self, text: &str, loc: Location<'a>, is_dangling_header: bool) -> bool {
        let chars = text.chars().count();
        let added_bytes = wire_bytes(text);
        if self.chars + chars > self.char_cap || self.wire_bytes + added_bytes > self.byte_cap {
            return false;
        }
        self.boundaries.push(Boundary {
            bytes: self.output.len(),
            wire_bytes: self.wire_bytes,
            chars: self.chars,
            loc,
            is_dangling_header,
        });
        self.output.push_str(text);
        self.wire_bytes += added_bytes;
        self.chars += chars;
        true
    }

    fn truncate(self, entries: &[Entry<'_>], loc: Location<'a>) -> Option<Page> {
        if self.truncation == TruncationMode::None {
            return None;
        }
        if let Some(rich) = self.clone().truncate_pass(entries, loc, NoteTier::Rich) {
            return Some(rich);
        }
        if let Some(full) = self.clone().truncate_pass(entries, loc, NoteTier::FullHint) {
            return Some(full);
        }
        if self.truncation == TruncationMode::AllowCompact {
            return self.truncate_pass(entries, loc, NoteTier::Compact);
        }
        None
    }

    fn truncate_pass(
        mut self,
        entries: &[Entry<'_>],
        mut loc: Location<'a>,
        tier: NoteTier,
    ) -> Option<Page> {
        loop {
            if loc.kind.is_omitted() {
                while self
                    .boundaries
                    .last()
                    .is_some_and(|top| top.is_dangling_header && top.loc.entry_idx == loc.entry_idx)
                {
                    let Some(boundary) = self.boundaries.pop() else {
                        break;
                    };
                    self.output.truncate(boundary.bytes);
                    self.wire_bytes = boundary.wire_bytes;
                    self.chars = boundary.chars;
                }
            }
            // A retry from the first requested entry would reproduce the same page.
            if loc.entry_idx == 0 && loc.kind.is_omitted() {
                return None;
            }
            let prefix = if self.output.is_empty() { "" } else { "\n" };
            let notes = match entries[loc.entry_idx] {
                Entry::Slice(file, _, _, _) => format_slice_notes(file, loc, prefix, tier),
                Entry::Error(_, _) => format_error_notes(loc, prefix),
            };
            let next_hint = format_remaining_slices_hint(entries, loc.entry_idx);
            let next_hint_chars = next_hint.as_deref().map_or(0, |h| h.chars().count());
            // Prefer keeping the compact `[next: ...]` target list on normal budgets without
            // popping source lines; on tiny budgets (<350 chars) keep the richest single-line note.
            if self.char_cap >= 350
                && let Some(ref hint) = next_hint
            {
                for note in &notes {
                    let note_chars = note.chars().count();
                    if self.wire_bytes + wire_bytes(note) + wire_bytes(hint) <= self.byte_cap
                        && self.chars + note_chars + next_hint_chars <= self.char_cap
                    {
                        self.output.push_str(note);
                        self.output.push_str(hint);
                        return Some(Page::at_boundary(self.output, entries, loc));
                    }
                }
            }
            for note in &notes {
                let note_chars = note.chars().count();
                if self.wire_bytes + wire_bytes(note) <= self.byte_cap
                    && self.chars + note_chars <= self.char_cap
                {
                    self.output.push_str(note);
                    self.chars += note_chars;
                    self.wire_bytes += wire_bytes(note);
                    if let Some(ref hint) = next_hint
                        && self.wire_bytes + wire_bytes(hint) <= self.byte_cap
                        && self.chars + next_hint_chars <= self.char_cap
                    {
                        self.output.push_str(hint);
                    }
                    return Some(Page::at_boundary(self.output, entries, loc));
                }
            }
            let Some(boundary) = self.boundaries.pop() else {
                if tier != NoteTier::Compact {
                    return None;
                }
                let fallback = notes.last().map(String::as_str).unwrap_or("");
                return Some(Page::at_boundary(
                    wire_prefix(slice_safe_chars(fallback, self.char_cap), self.byte_cap)
                        .to_owned(),
                    entries,
                    loc,
                ));
            };
            self.output.truncate(boundary.bytes);
            self.wire_bytes = boundary.wire_bytes;
            self.chars = boundary.chars;
            loc = boundary.loc;
        }
    }
}

fn format_remaining_slices_hint(entries: &[Entry<'_>], current_idx: usize) -> Option<String> {
    const MAX_LISTED_NEXT_SLICES: usize = 4;
    let tail = entries.get(current_idx.saturating_add(1)..)?;
    if tail.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut omitted_total = 0usize;
    let mut encoding = None;
    for entry in tail {
        if let Entry::Slice(file, win, _, _) = entry {
            omitted_total += 1;
            encoding = file
                .encoded_source
                .as_ref()
                .map(|(_, label)| label.as_str());
            if parts.len() < MAX_LISTED_NEXT_SLICES {
                parts.push(format!("{}:L{}", file.display, win.start));
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let extra = omitted_total.saturating_sub(parts.len());
    if extra > 0 {
        parts.push(format!("+{extra} more"));
    }
    if let Some(label) = encoding {
        parts.push(format!("top-level encoding={label}"));
    }
    Some(format!("\n[next: {}]", parts.join(", ")))
}

#[cfg(test)]
pub(super) fn render(
    files: &[FileResult],
    errors: &[SliceError],
    input_indices: &[usize],
    chars: usize,
    bytes: usize,
) -> String {
    render_with_options(files, &[], errors, input_indices, chars, bytes, false)
        .0
        .text
}

pub(super) fn render_with_options(
    files: &[FileResult],
    file_skeletons: &[Option<SkeletonSource>],
    errors: &[SliceError],
    input_indices: &[usize],
    chars: usize,
    bytes: usize,
    skeleton_fallback: bool,
) -> (Page, bool) {
    let mut entries: Vec<Entry<'_>> = files
        .iter()
        .enumerate()
        .flat_map(|(file_idx, f)| {
            f.windows
                .iter()
                .map(move |w| Entry::Slice(f, w, input_indices[w.order], file_idx))
        })
        .chain(
            errors
                .iter()
                .map(|e| Entry::Error(e, input_indices[e.order])),
        )
        .collect();
    entries.sort_by_key(|entry| entry.order());
    let bytes = bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 2);
    if entries.len() > 1 {
        if let Some(full) = render_whole_lines(&entries, chars, bytes, TruncationMode::None) {
            return (full, false);
        }
        if let Some(fair) = render_fair(&entries, file_skeletons, chars, bytes, skeleton_fallback) {
            return (fair, true);
        }
        return (render_page(&entries, chars, bytes), true);
    }
    if entries.len() == 1 {
        if let Some(full) = render_whole_lines(&entries, chars, bytes, TruncationMode::None) {
            return (full, false);
        }
        if skeleton_fallback
            && let Entry::Slice(file, w, input, file_idx) = entries[0]
            && !w.unchanged
            && w.has_symbol()
        {
            let skel = file_skeletons.get(file_idx).and_then(Option::as_ref);
            if let Some(out) = render_symbol_skeleton(
                file,
                w,
                input,
                skel,
                &single_header(file, w),
                SkeletonCaps { chars, bytes },
            ) {
                return (Page::resume(out, &entries, 0, 0, 0), true);
            }
        }
    }
    (render_page(&entries, chars, bytes), true)
}

fn render_page(entries: &[Entry<'_>], chars: usize, bytes: usize) -> Page {
    render_whole_lines(entries, chars, bytes, TruncationMode::AllowCompact)
        .or_else(|| render_first_prefix(entries, chars, bytes, true))
        .unwrap_or_else(|| {
            let hint = format!("Output budget too small ({bytes} bytes, {chars} chars); increase max_chars or the inline byte limit.");
            Page::resume(slice_safe_chars(wire_prefix(&hint, bytes), chars).to_owned(), entries, 0, 0, 0)
        })
}

/// Reserve a continuation for every window; surplus goes first to entries that can
/// finish within their share. Very small budgets still page the leading entry.
fn render_fair(
    entries: &[Entry<'_>],
    file_skeletons: &[Option<SkeletonSource>],
    chars: usize,
    bytes: usize,
    skeleton_fallback: bool,
) -> Option<Page> {
    let separators = entries.len().saturating_sub(1) * 2;
    let available_chars = chars.checked_sub(separators)?;
    let available_bytes = bytes.checked_sub((entries.len() - 1) * wire_bytes("\n\n"))?;
    let mut raw_chars = Vec::new();
    let mut raw_bytes = Vec::new();
    let mut hints = Vec::new();
    for entry in entries {
        let one = std::slice::from_ref(entry);
        let complete = render_whole_lines(one, chars, bytes, TruncationMode::None);
        raw_chars.push(
            complete
                .as_ref()
                .map_or(chars, |page| page.text.chars().count()),
        );
        raw_bytes.push(
            complete
                .as_ref()
                .map_or(bytes, |page| wire_bytes(&page.text)),
        );
        let hint = match entry {
            Entry::Slice(file, w, _, _) => file.resume_hint(w.start, w.end),
            Entry::Error(err, _) => format!("[{}: error omitted for budget]", err.display),
        };
        hints.push(hint);
    }
    let char_floors: Vec<_> = hints
        .iter()
        .zip(&raw_chars)
        .map(|(h, r)| h.chars().count().min(*r))
        .collect();
    let byte_floors: Vec<_> = hints
        .iter()
        .zip(&raw_bytes)
        .map(|(h, r)| wire_bytes(h).min(*r))
        .collect();
    if char_floors.iter().sum::<usize>() > available_chars
        || byte_floors.iter().sum::<usize>() > available_bytes
    {
        return None;
    }
    let char_shares = compute_floored_water_fill_budgets(&raw_chars, &char_floors, available_chars);
    let byte_shares = compute_floored_water_fill_budgets(&raw_bytes, &byte_floors, available_bytes);
    let mut sections = Vec::with_capacity(entries.len());
    let mut pending = Vec::new();
    let mut has_content = false;
    for (((entry, hint), char_cap), byte_cap) in
        entries.iter().zip(hints).zip(char_shares).zip(byte_shares)
    {
        let one = std::slice::from_ref(entry);
        let page = if skeleton_fallback
            && let Entry::Slice(file, w, input, file_idx) = *entry
            && !w.unchanged
            && w.has_symbol()
        {
            if let Some(full) = render_whole_lines(one, char_cap, byte_cap, TruncationMode::None) {
                Some(full)
            } else {
                let skel = file_skeletons.get(file_idx).and_then(Option::as_ref);
                render_symbol_skeleton(
                    file,
                    w,
                    input,
                    skel,
                    &single_header(file, w),
                    SkeletonCaps {
                        chars: char_cap,
                        bytes: byte_cap,
                    },
                )
                .map(|text| Page::resume(text, one, 0, 0, 0))
                .or_else(|| {
                    render_whole_lines(one, char_cap, byte_cap, TruncationMode::FullHintOnly)
                })
                .or_else(|| render_first_prefix(one, char_cap, byte_cap, false))
            }
        } else {
            render_whole_lines(one, char_cap, byte_cap, TruncationMode::FullHintOnly)
                .or_else(|| render_first_prefix(one, char_cap, byte_cap, false))
        };
        has_content |= page.is_some();
        let page = page.unwrap_or_else(|| Page::resume(hint, one, 0, 0, 0));
        pending.extend(page.pending);
        let section = page.text;
        if wire_bytes(&section) > byte_cap || section.chars().count() > char_cap {
            return None;
        }
        sections.push(section);
    }
    has_content.then(|| Page {
        text: sections.join("\n\n"),
        pending,
    })
}

fn row_prefix(window: &Window, line: usize) -> String {
    if window.hits.is_empty() {
        format!("{line}:")
    } else {
        let marker = if window.hits.contains(&line) {
            '>'
        } else {
            ' '
        };
        format!("{marker}{line} | ")
    }
}

fn single_header(file: &FileResult, w: &Window) -> String {
    if file.lines == 0 {
        return format!("{} [rev:{}, 0L]", file.display, file.rev);
    }
    let range = format!("L{}-L{}", w.start, w.end);
    let mut header = format!(
        "{} {range} [rev:{}, {}L]",
        file.display, file.rev, file.lines
    );
    if !(w.labels.len() == 1
        && (w.labels[0] == range || w.labels[0] == format!("from L{}", w.start)))
    {
        header.push_str(&format!(" ({})", w.labels.join(", ")));
    }
    header
}

fn next_slice_suffixes(
    file: &FileResult,
    window: &Window,
    input: usize,
    extra: usize,
    allow_compact: bool,
) -> Vec<String> {
    let resume = file.resume_hint(window.start, window.end);
    let mut suffixes = Vec::new();
    if extra > 0 {
        suffixes.push(format!("; +{extra} more]\n{resume}"));
    }
    suffixes.push(format!("]\n{resume}"));
    if allow_compact {
        if let Some(compact) = file.compact_encoded_hint(input, window.start, window.end) {
            suffixes.push(format!("]\n{compact}"));
        } else {
            if extra > 0 {
                suffixes.push(format!(
                    "; +{extra} more]\n[slices[{input}]: L{}-L{}]",
                    window.start, window.end
                ));
            }
            suffixes.push(format!(
                "]\n[slices[{input}]: L{}-L{}]",
                window.start, window.end
            ));
        }
    }
    suffixes
}

fn render_first_prefix(
    entries: &[Entry<'_>],
    chars: usize,
    bytes: usize,
    allow_compact: bool,
) -> Option<Page> {
    let (first_index, &first) = entries
        .iter()
        .enumerate()
        .find(|(_, entry)| !matches!(entry, Entry::Slice(_, window, _, _) if window.unchanged))?;
    let entries = &entries[first_index..];
    let remaining = entries.len().saturating_sub(1);
    let more_suffix = if remaining > 0 {
        let plural = if remaining == 1 { "" } else { "s" };
        Some(format!("; {remaining} more slice{plural} omitted"))
    } else {
        None
    };
    let (prefix, content, slice_line_meta, suffixes) = match first {
        Entry::Slice(file, window, input, _) => {
            let line = window.start;
            let prefix = format!(
                "{} [rev:{}, {}L]\n{}",
                file.display,
                file.rev,
                file.lines,
                row_prefix(window, line)
            );
            let row = window.rows.first().map(String::as_str);
            let total_chars = window
                .first_line_total_chars
                .max(row.map_or(0, |r| r.chars().count()));
            let mut suffixes = Vec::new();
            if line < window.end {
                let resume = file.resume_hint(line + 1, window.end);
                if let Some(more) = &more_suffix {
                    suffixes.push(format!("{more}]\n{resume}"));
                }
                suffixes.push(format!("]\n{resume}"));
                if allow_compact {
                    if let Some(compact) = file.compact_encoded_hint(input, line + 1, window.end) {
                        suffixes.push(format!("]\n{compact}"));
                    } else {
                        suffixes.push(format!(
                            "]\n[slices[{input}]: L{}-L{}]",
                            line + 1,
                            window.end
                        ));
                    }
                }
            } else if let Some(next) = entries.get(1) {
                match next {
                    Entry::Slice(next_file, next_win, next_input, _) => {
                        suffixes = next_slice_suffixes(
                            next_file,
                            next_win,
                            *next_input,
                            entries.len() - 2,
                            allow_compact,
                        );
                    }
                    Entry::Error(_, _) => {
                        if let Some(more) = &more_suffix {
                            suffixes.push(format!("{more}]"));
                        }
                        suffixes.push("]".to_string());
                    }
                }
            } else {
                suffixes.push("]".to_string());
            }
            (
                prefix,
                row,
                Some((line, window.start_char, total_chars)),
                suffixes,
            )
        }
        Entry::Error(err, _) => {
            let prefix = format!("== {} ==\nERROR: ", err.display);
            let mut suffixes = Vec::new();
            if let Some(Entry::Slice(next_file, next_win, next_input, _)) = entries.get(1) {
                suffixes = next_slice_suffixes(
                    next_file,
                    next_win,
                    *next_input,
                    entries.len() - 2,
                    allow_compact,
                );
            } else if let Some(more) = &more_suffix {
                suffixes.push(format!("{more}]"));
                suffixes.push("]".to_string());
            } else {
                suffixes.push("]".to_string());
            }
            (prefix, Some(err.message.as_str()), None, suffixes)
        }
    };
    if let Some(row) = content {
        let prefix_chars = prefix.chars().count();
        for suffix in &suffixes {
            let make_note = |shown_chars: usize| -> String {
                match slice_line_meta {
                    Some((line, offset, remaining)) => {
                        let total_chars = offset + remaining;
                        let range_label = if shown_chars == 0 {
                            format!("chars 0 of {total_chars}")
                        } else {
                            format!(
                                "chars {}-{} of {total_chars}",
                                offset + 1,
                                offset + shown_chars
                            )
                        };
                        format!(
                            "\n[L{line}: {range_label}; clipped to output budget ({bytes} bytes, {chars} chars){suffix}"
                        )
                    }
                    None => match first {
                        Entry::Error(_, index) => format!(
                            "\n[slices[{}] clipped to output budget ({bytes} bytes, {chars} chars){suffix}",
                            index
                        ),
                        Entry::Slice(_, _, _, _) => String::new(),
                    },
                }
            };
            // Reserve worst-case digit width for `shown_chars` using `total_chars`, then fit exact.
            let max_note = make_note(slice_line_meta.map_or(0, |(_, _, remaining)| remaining));
            let header_bytes = wire_bytes(&prefix) + wire_bytes(&max_note);
            let header_chars = prefix_chars + max_note.chars().count();
            if header_bytes <= bytes && header_chars <= chars {
                let fitted_row =
                    slice_safe_chars(wire_prefix(row, bytes - header_bytes), chars - header_chars);
                let note = make_note(fitted_row.chars().count());
                let taken = fitted_row.chars().count();
                let line = slice_line_meta.map_or(0, |(number, _, remaining)| {
                    number + usize::from(taken == remaining)
                });
                return Some(Page::resume(
                    format!("{prefix}{fitted_row}{note}"),
                    entries,
                    0,
                    line,
                    taken,
                ));
            }
        }
    }
    None
}

fn render_whole_lines(
    entries: &[Entry<'_>],
    chars: usize,
    bytes: usize,
    truncation: TruncationMode,
) -> Option<Page> {
    let mut writer = Writer {
        output: String::new(),
        chars: 0,
        wire_bytes: 0,
        byte_cap: bytes,
        char_cap: chars,
        boundaries: Vec::new(),
        truncation,
    };
    let mut has_output = false;
    let mut previous_slice_file: Option<&str> = None;
    for (entry_idx, entry) in entries.iter().enumerate() {
        let remaining_after = entries.len() - 1 - entry_idx;
        match entry {
            Entry::Slice(file, w, input, _) => {
                let range_end = (w.end < file.lines).then_some(w.end);
                let base_loc = Location {
                    path: &file.display,
                    order: *input,
                    entry_idx,
                    remaining_after,
                    kind: LocKind::SliceOmitted {
                        line: w.start,
                        range_end,
                    },
                };
                let mut header = String::new();
                if entries.len() == 1 {
                    header = single_header(file, w);
                } else {
                    if previous_slice_file != Some(file.display.as_str()) {
                        let separator = if has_output { "\n\n" } else { "" };
                        header = format!(
                            "{separator}== {} [rev:{}, {}L] ==",
                            file.display, file.rev, file.lines
                        );
                        previous_slice_file = Some(file.display.as_str());
                    }
                    if file.lines > 0 {
                        header.push_str(&format!(
                            "\n--- L{}-L{} ({}) ---",
                            w.start,
                            w.end,
                            w.labels.join(", ")
                        ));
                    }
                }
                if w.unchanged {
                    header.push_str(" Unchanged");
                }
                if !writer.append(&header, base_loc, file.lines > 0 && !w.unchanged) {
                    return writer.truncate(entries, base_loc);
                }
                has_output = true;
                if w.unchanged {
                    continue;
                }
                for (index, row) in w.rows.iter().enumerate() {
                    let number = w.start + index;
                    let line = format!("\n{}{row}", row_prefix(w, number));
                    let kind = if index == 0 {
                        LocKind::SliceOmitted {
                            line: number,
                            range_end,
                        }
                    } else {
                        LocKind::SliceMid {
                            line: number,
                            total_lines: file.lines,
                            range_end,
                        }
                    };
                    let loc = Location { kind, ..base_loc };
                    if (index == 0 && w.clipped_first) || !writer.append(&line, loc, false) {
                        return writer.truncate(entries, loc);
                    }
                }
                let next = w.start + w.rows.len();
                if next <= w.end {
                    let kind = if w.rows.is_empty() {
                        LocKind::SliceOmitted {
                            line: next,
                            range_end,
                        }
                    } else {
                        LocKind::SliceMid {
                            line: next,
                            total_lines: file.lines,
                            range_end,
                        }
                    };
                    return writer.truncate(entries, Location { kind, ..base_loc });
                }
            }
            Entry::Error(err, input) => {
                let base_loc = Location {
                    path: &err.display,
                    order: *input,
                    entry_idx,
                    remaining_after,
                    kind: LocKind::ErrorOmitted,
                };
                let separator = if has_output { "\n\n" } else { "" };
                let header = format!("{separator}== {} ==", err.display);
                if !writer.append(&header, base_loc, true) {
                    return writer.truncate(entries, base_loc);
                }
                has_output = true;
                previous_slice_file = None;
                let mut lines = err.message.split('\n');
                let first = lines.next().unwrap_or("");
                let first_line = format!("\nERROR: {first}");
                if !writer.append(&first_line, base_loc, false) {
                    return writer.truncate(entries, base_loc);
                }
                let cont_loc = Location {
                    kind: LocKind::ErrorMid,
                    ..base_loc
                };
                for extra in lines {
                    let line = format!("\n{extra}");
                    if !writer.append(&line, cont_loc, false) {
                        return writer.truncate(entries, cont_loc);
                    }
                }
            }
        }
    }
    Some(Page {
        text: writer.output,
        pending: Vec::new(),
    })
}
