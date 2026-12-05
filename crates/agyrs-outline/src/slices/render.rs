use super::window::Window;
use agyrs_core::budget::{slice_safe_chars, slice_utf8_bytes};

pub(super) struct FileResult {
    pub display: String,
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
    Slice(&'a FileResult, &'a Window),
    Error(&'a SliceError),
}

impl Entry<'_> {
    fn order(self) -> usize {
        match self {
            Self::Slice(_, w) => w.order,
            Self::Error(e) => e.order,
        }
    }
}

#[derive(Clone, Copy)]
enum LocKind {
    SliceMid { line: usize, total_lines: usize },
    SliceOmitted { line: usize },
    ErrorOmitted,
    ErrorMid,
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

struct Boundary<'a> {
    bytes: usize,
    chars: usize,
    loc: Location<'a>,
    is_dangling_header: bool,
}

struct Writer<'a> {
    output: String,
    chars: usize,
    byte_cap: usize,
    char_cap: usize,
    boundaries: Vec<Boundary<'a>>,
}

fn format_truncation_notes(loc: Location<'_>, prefix: &str) -> Vec<String> {
    let rem = loc.remaining_after;
    let plural = if rem == 1 { "" } else { "s" };
    match loc.kind {
        LocKind::SliceMid { line, total_lines } => {
            let last = line.saturating_sub(1);
            if rem == 0 {
                vec![
                    format!(
                        "{prefix}[{} truncated at L{last}/{total_lines}; continue from startLine={line}]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}]",
                        loc.order
                    ),
                ]
            } else {
                vec![
                    format!(
                        "{prefix}[{} truncated at L{last}/{total_lines}; continue from startLine={line}; {rem} more slice{plural} omitted]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[{} truncated at L{last}/{total_lines}; continue from startLine={line}; +{rem} more]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}; +{rem} more]",
                        loc.order
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}]",
                        loc.order
                    ),
                ]
            }
        }
        LocKind::SliceOmitted { line } => {
            if rem == 0 {
                vec![
                    format!(
                        "{prefix}[{} omitted for budget; continue from startLine={line}]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}]",
                        loc.order
                    ),
                ]
            } else {
                vec![
                    format!(
                        "{prefix}[{} omitted for budget; continue from startLine={line}; {rem} more slice{plural} omitted]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[{} omitted for budget; continue from startLine={line}; +{rem} more]",
                        loc.path
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}; +{rem} more]",
                        loc.order
                    ),
                    format!(
                        "{prefix}[slices[{}]: continue from startLine={line}]",
                        loc.order
                    ),
                ]
            }
        }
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
    }
}

impl<'a> Writer<'a> {
    fn append(&mut self, text: &str, loc: Location<'a>, is_dangling_header: bool) -> bool {
        let chars = text.chars().count();
        if self.chars + chars > self.char_cap || self.output.len() + text.len() > self.byte_cap {
            return false;
        }
        self.boundaries.push(Boundary {
            bytes: self.output.len(),
            chars: self.chars,
            loc,
            is_dangling_header,
        });
        self.output.push_str(text);
        self.chars += chars;
        true
    }

    fn truncate(mut self, mut loc: Location<'a>) -> Option<String> {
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
                    self.chars = boundary.chars;
                }
            }
            // A retry from the first requested entry would reproduce the same page.
            if loc.entry_idx == 0 && loc.kind.is_omitted() {
                return None;
            }
            let prefix = if self.output.is_empty() { "" } else { "\n" };
            let notes = format_truncation_notes(loc, prefix);
            for note in &notes {
                if self.output.len() + note.len() <= self.byte_cap
                    && self.chars + note.chars().count() <= self.char_cap
                {
                    self.output.push_str(note);
                    return Some(self.output);
                }
            }
            let Some(boundary) = self.boundaries.pop() else {
                let fallback = notes.last().map(String::as_str).unwrap_or("");
                return Some(
                    slice_utf8_bytes(slice_safe_chars(fallback, self.char_cap), self.byte_cap)
                        .to_owned(),
                );
            };
            self.output.truncate(boundary.bytes);
            self.chars = boundary.chars;
            loc = boundary.loc;
        }
    }
}

pub(super) fn render(
    files: &[FileResult],
    errors: &[SliceError],
    chars: usize,
    bytes: usize,
) -> String {
    let mut entries: Vec<Entry<'_>> = files
        .iter()
        .flat_map(|f| f.windows.iter().map(move |w| Entry::Slice(f, w)))
        .chain(errors.iter().map(Entry::Error))
        .collect();
    entries.sort_by_key(|entry| entry.order());
    render_whole_lines(&entries, chars, bytes)
        .unwrap_or_else(|| render_first_prefix(&entries, chars, bytes))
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

fn render_first_prefix(entries: &[Entry<'_>], chars: usize, bytes: usize) -> String {
    let Some(&first) = entries.first() else {
        return String::new();
    };
    let remaining = entries.len().saturating_sub(1);
    let more_suffix = if remaining > 0 {
        let plural = if remaining == 1 { "" } else { "s" };
        Some(format!("; {remaining} more slice{plural} omitted"))
    } else {
        None
    };
    let (prefix, content, notes) = match first {
        Entry::Slice(file, window) => {
            let line = window.start;
            let prefix = format!(
                "{} [rev:{}, {}L]\n{}",
                file.display,
                file.rev,
                file.lines,
                row_prefix(window, line)
            );
            let base =
                format!("\n[L{line} clipped to output budget ({bytes} bytes, {chars} chars)");
            let mut notes = Vec::new();
            if line < window.end {
                if let Some(more) = &more_suffix {
                    notes.push(format!(
                        "{base}; continue from startLine={}{more}]",
                        line + 1
                    ));
                }
                notes.push(format!("{base}; continue from startLine={}]", line + 1));
            } else if let Some(next) = entries.get(1) {
                match next {
                    Entry::Slice(_, next_win) => {
                        let extra = entries.len().saturating_sub(2);
                        if extra > 0 {
                            notes.push(format!(
                                "{base}; continue slices[{}] from startLine={} (+{extra} more)]",
                                next_win.order, next_win.start
                            ));
                        }
                        notes.push(format!(
                            "{base}; continue slices[{}] from startLine={}]",
                            next_win.order, next_win.start
                        ));
                    }
                    Entry::Error(_) => {
                        if let Some(more) = &more_suffix {
                            notes.push(format!("{base}{more}]"));
                        }
                        notes.push(format!("{base}]"));
                    }
                }
            } else {
                notes.push(format!("{base}]"));
            }
            (prefix, window.rows.first().map(String::as_str), notes)
        }
        Entry::Error(err) => {
            let prefix = format!("== {} ==\nERROR: ", err.display);
            let base = format!(
                "\n[slices[{}] clipped to output budget ({bytes} bytes, {chars} chars)",
                err.order
            );
            let mut notes = Vec::new();
            if let Some(Entry::Slice(_, next_win)) = entries.get(1) {
                let extra = entries.len().saturating_sub(2);
                if extra > 0 {
                    notes.push(format!(
                        "{base}; continue slices[{}] from startLine={} (+{extra} more)]",
                        next_win.order, next_win.start
                    ));
                }
                notes.push(format!(
                    "{base}; continue slices[{}] from startLine={}]",
                    next_win.order, next_win.start
                ));
            } else if let Some(more) = &more_suffix {
                notes.push(format!("{base}{more}]"));
                notes.push(format!("{base}]"));
            } else {
                notes.push(format!("{base}]"));
            }
            (prefix, Some(err.message.as_str()), notes)
        }
    };
    if let Some(row) = content {
        for note in &notes {
            let header_bytes = prefix.len() + note.len();
            let header_chars = prefix.chars().count() + note.chars().count();
            if header_bytes <= bytes && header_chars <= chars {
                let row = slice_safe_chars(
                    slice_utf8_bytes(row, bytes - header_bytes),
                    chars - header_chars,
                );
                return format!("{prefix}{row}{note}");
            }
        }
    }
    let hint = format!(
        "Output budget too small ({bytes} bytes, {chars} chars); increase maxChars or the inline byte limit."
    );
    slice_safe_chars(slice_utf8_bytes(&hint, bytes), chars).to_owned()
}

fn render_whole_lines(entries: &[Entry<'_>], chars: usize, bytes: usize) -> Option<String> {
    let mut writer = Writer {
        output: String::new(),
        chars: 0,
        byte_cap: bytes,
        char_cap: chars,
        boundaries: Vec::new(),
    };
    let mut has_output = false;
    let mut previous_slice_file: Option<&str> = None;
    for (entry_idx, entry) in entries.iter().enumerate() {
        let remaining_after = entries.len() - 1 - entry_idx;
        match entry {
            Entry::Slice(file, w) => {
                let base_loc = Location {
                    path: &file.display,
                    order: w.order,
                    entry_idx,
                    remaining_after,
                    kind: LocKind::SliceOmitted { line: w.start },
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
                if !writer.append(&header, base_loc, file.lines > 0) {
                    return writer.truncate(base_loc);
                }
                has_output = true;
                for (index, row) in w.rows.iter().enumerate() {
                    let number = w.start + index;
                    let line = format!("\n{}{row}", row_prefix(w, number));
                    let kind = if index == 0 {
                        LocKind::SliceOmitted { line: number }
                    } else {
                        LocKind::SliceMid {
                            line: number,
                            total_lines: file.lines,
                        }
                    };
                    let loc = Location { kind, ..base_loc };
                    if (index == 0 && w.clipped_first) || !writer.append(&line, loc, false) {
                        return writer.truncate(loc);
                    }
                }
                let next = w.start + w.rows.len();
                if next <= w.end {
                    let kind = if w.rows.is_empty() {
                        LocKind::SliceOmitted { line: next }
                    } else {
                        LocKind::SliceMid {
                            line: next,
                            total_lines: file.lines,
                        }
                    };
                    return writer.truncate(Location { kind, ..base_loc });
                }
            }
            Entry::Error(err) => {
                let base_loc = Location {
                    path: &err.display,
                    order: err.order,
                    entry_idx,
                    remaining_after,
                    kind: LocKind::ErrorOmitted,
                };
                let separator = if has_output { "\n\n" } else { "" };
                let header = format!("{separator}== {} ==", err.display);
                if !writer.append(&header, base_loc, true) {
                    return writer.truncate(base_loc);
                }
                has_output = true;
                previous_slice_file = None;
                let mut lines = err.message.split('\n');
                let first = lines.next().unwrap_or("");
                let first_line = format!("\nERROR: {first}");
                if !writer.append(&first_line, base_loc, false) {
                    return writer.truncate(base_loc);
                }
                let cont_loc = Location {
                    kind: LocKind::ErrorMid,
                    ..base_loc
                };
                for extra in lines {
                    let line = format!("\n{extra}");
                    if !writer.append(&line, cont_loc, false) {
                        return writer.truncate(cont_loc);
                    }
                }
            }
        }
    }
    Some(writer.output)
}
