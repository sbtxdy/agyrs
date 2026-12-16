use super::fallback::{SkeletonCaps, SkeletonSource, render_symbol_skeleton};
use super::window::Window;
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, compute_floored_water_fill_budgets,
    json_string_encoded_len, slice_prefix_for_json_budget, slice_safe_chars,
};
mod page;
mod preview;
use page::{Page, PendingPage};
pub(super) use page::{PageError, Scope};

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
    Error(&'a PageError<'a>),
}

impl Entry<'_> {
    fn order(self) -> usize {
        match self {
            Self::Slice(_, w, _, _) => w.order,
            Self::Error(e) => e.order,
        }
    }
}

#[derive(Clone, Copy)]
struct Caps {
    chars: usize,
    bytes: usize,
}

impl Caps {
    fn fits(self, text: &str) -> bool {
        text.chars().count() <= self.chars && wire_bytes(text) <= self.bytes
    }

    fn prefix(self, text: &str) -> &str {
        slice_safe_chars(wire_prefix(text, self.bytes), self.chars)
    }
}

#[derive(Clone, Copy)]
enum NoteTier {
    Rich,
    Full,
    Compact,
    Cursor,
}

impl NoteTier {
    fn hint(self, pending: &PendingPage, scope: Scope<'_>) -> String {
        match self {
            Self::Rich | Self::Full => pending.hint(scope),
            Self::Compact => pending.compact_hint(scope),
            Self::Cursor => "[resume: cursor.arguments]".to_owned(),
        }
    }
}

// A boundary is committed only after a whole row, diagnostic or empty file.
// Rolling back to it cannot leave a dangling header or a partially delivered item.
struct Boundary {
    len: usize,
    room: Caps,
    entry: usize,
    line: usize,
}

struct Writer {
    output: String,
    room: Caps,
    boundaries: Vec<Boundary>,
}

impl Writer {
    fn append(&mut self, text: &str) -> bool {
        let chars = text.chars().count();
        let bytes = wire_bytes(text);
        if chars > self.room.chars || bytes > self.room.bytes {
            return false;
        }
        self.output.push_str(text);
        self.room.chars -= chars;
        self.room.bytes -= bytes;
        true
    }

    fn commit(&mut self, entry: usize, line: usize) {
        self.boundaries.push(Boundary {
            len: self.output.len(),
            room: self.room,
            entry,
            line,
        });
    }

    fn truncate(
        mut self,
        entries: &[Entry<'_>],
        scope: Scope<'_>,
        tiers: &[NoteTier],
    ) -> Option<Page> {
        for &tier in tiers {
            for point in self.boundaries.iter().rev() {
                let tail = &entries[point.entry..];
                let pending = PendingPage::new(tail, point.line, 0);
                let mut note = String::new();
                if pending.len() != 0 {
                    note.push('\n');
                    if let NoteTier::Rich = tier {
                        let Entry::Slice(file, _, _, _) = tail[0] else {
                            continue;
                        };
                        if point.line == 0 {
                            note.push_str(&format!("[{} omitted for budget] ", file.display));
                        } else {
                            note.push_str(&format!(
                                "[{} truncated at L{}/{}] ",
                                file.display,
                                point.line - 1,
                                file.lines
                            ));
                        }
                    }
                    note.push_str(&tier.hint(&pending, scope));
                }
                if point.room.fits(&note) {
                    self.output.truncate(point.len);
                    self.output.push_str(&note);
                    return Some(Page::new(self.output, pending));
                }
            }
        }
        None
    }
}

const NOTES: &[NoteTier] = &[
    NoteTier::Rich,
    NoteTier::Full,
    NoteTier::Compact,
    NoteTier::Cursor,
];

pub(super) struct Renderer<'a> {
    entries: Vec<Entry<'a>>,
    skeletons: &'a [Option<SkeletonSource>],
    scope: Scope<'a>,
}

impl<'a> Renderer<'a> {
    pub fn new(
        files: &'a [FileResult],
        skeletons: &'a [Option<SkeletonSource>],
        errors: &'a [PageError<'a>],
        input_indices: &[usize],
        scope: Scope<'a>,
    ) -> Self {
        let mut entries: Vec<_> = files
            .iter()
            .enumerate()
            .flat_map(|(file_idx, file)| {
                file.windows
                    .iter()
                    .map(move |w| Entry::Slice(file, w, input_indices[w.order], file_idx))
            })
            .chain(errors.iter().map(Entry::Error))
            .collect();
        entries.sort_by_key(|entry| entry.order());
        Self {
            entries,
            skeletons,
            scope,
        }
    }

    pub fn render(&self, chars: usize, bytes: usize, skeleton_fallback: bool) -> Page {
        let caps = Caps {
            chars,
            bytes: bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 2),
        };
        let entries = &self.entries;
        if let Some(page) = render_whole_lines(entries, caps, self.scope, &[]) {
            return page;
        }
        // A mixed page is sequential so a diagnostic can cross a boundary exactly once.
        if entries.len() > 1
            && !entries.iter().any(|entry| matches!(entry, Entry::Error(_)))
            && let Some(fair) = self.render_fair(caps, skeleton_fallback)
        {
            return fair;
        }
        if entries.len() == 1
            && skeleton_fallback
            && let Some(page) = self.skeleton(entries, caps)
        {
            return page;
        }
        render_whole_lines(entries, caps, self.scope, NOTES)
            .or_else(|| render_first_prefix(entries, caps, self.scope))
            .unwrap_or_else(|| Page {
                text: caps
                    .prefix("Output budget too small; increase max_chars or the inline byte limit.")
                    .to_owned(),
                pending: PendingPage::new(entries, 0, 0),
                progressed: false,
            })
    }

    fn skeleton(&self, one: &[Entry<'_>], caps: Caps) -> Option<Page> {
        let Entry::Slice(file, window, _, file_idx) = one[0] else {
            return None;
        };
        if window.unchanged || !window.has_symbol() {
            return None;
        }
        let pending = PendingPage::new(one, 0, 0);
        let skeleton = self.skeletons.get(file_idx).and_then(Option::as_ref);
        for tier in [NoteTier::Full, NoteTier::Compact] {
            if let Some(text) = render_symbol_skeleton(
                file,
                window,
                skeleton,
                &single_header(file, window),
                &tier.hint(&pending, self.scope),
                SkeletonCaps {
                    chars: caps.chars,
                    bytes: caps.bytes,
                },
            ) {
                return Some(Page::new(text, pending));
            }
        }
        None
    }

    /// Finish short selections first. Keep one combined continuation when several
    /// oversized windows survive the fair allocation.
    fn render_fair(&self, caps: Caps, skeleton_fallback: bool) -> Option<Page> {
        let entries = &self.entries;
        let available_chars = caps.chars.checked_sub((entries.len() - 1) * 2)?;
        let available_bytes = caps
            .bytes
            .checked_sub((entries.len() - 1) * wire_bytes("\n\n"))?;
        let mut raw_chars = Vec::new();
        let mut raw_bytes = Vec::new();
        let mut char_floors = Vec::new();
        let mut byte_floors = Vec::new();
        let mut full = Vec::new();
        for entry in entries {
            let one = std::slice::from_ref(entry);
            let page = render_whole_lines(one, caps, self.scope, &[]);
            let chars = page.as_ref().map_or(caps.chars, |p| p.text.chars().count());
            let bytes = page.as_ref().map_or(caps.bytes, |p| wire_bytes(&p.text));
            let hint = PendingPage::new(one, 0, 0).compact_hint(self.scope);
            char_floors.push(hint.chars().count().min(chars));
            byte_floors.push(wire_bytes(&hint).min(bytes));
            raw_chars.push(chars);
            raw_bytes.push(bytes);
            full.push(page);
        }
        if char_floors.iter().sum::<usize>() > available_chars
            || byte_floors.iter().sum::<usize>() > available_bytes
        {
            return None;
        }
        let char_shares =
            compute_floored_water_fill_budgets(&raw_chars, &char_floors, available_chars);
        let byte_shares =
            compute_floored_water_fill_budgets(&raw_bytes, &byte_floors, available_bytes);
        let mut sections = Vec::new();
        let mut pending = PendingPage::default();
        let mut first_omitted = None;
        let mut room = Caps {
            chars: available_chars,
            bytes: available_bytes,
        };
        for (index, entry) in entries.iter().enumerate() {
            let cap = Caps {
                chars: char_shares[index],
                bytes: byte_shares[index],
            };
            if let Some(page) = full[index].take().filter(|page| cap.fits(&page.text)) {
                room.chars -= page.text.chars().count();
                room.bytes -= wire_bytes(&page.text);
                sections.push(page.text);
            } else {
                first_omitted.get_or_insert(index);
                pending.extend(PendingPage::new(std::slice::from_ref(entry), 0, 0));
            }
        }
        let index = first_omitted?;
        if sections.is_empty() {
            return None;
        }
        if sections.len() + 1 == entries.len() {
            let one = std::slice::from_ref(&entries[index]);
            let partial = if skeleton_fallback {
                self.skeleton(one, room)
            } else {
                None
            };
            let partial = partial
                .or_else(|| render_whole_lines(one, room, self.scope, &NOTES[..2]))
                .or_else(|| render_fair_prefix(one, room, self.scope));
            if let Some(page) = partial {
                sections.insert(index, page.text);
                return Some(Page::new(sections.join("\n\n"), page.pending));
            }
        }
        if pending.len() == 0 {
            return None;
        }
        for tier in [NoteTier::Full, NoteTier::Compact, NoteTier::Cursor] {
            let note = tier.hint(&pending, self.scope);
            if !note.is_empty() && room.fits(&note) {
                sections.insert(index, note);
                return Some(Page::new(sections.join("\n\n"), pending));
            }
        }
        None
    }
}

#[cfg(test)]
pub(super) fn render(
    files: &[FileResult],
    errors: Vec<SliceError>,
    input_indices: &[usize],
    chars: usize,
    bytes: usize,
) -> String {
    let slices: Vec<_> = input_indices
        .iter()
        .map(|_| serde_json::json!({"path":"test"}))
        .collect();
    let request =
        super::parse_read_slices_from_json(&serde_json::json!({"slices":slices})).unwrap();
    let errors: Vec<_> = errors
        .into_iter()
        .map(|error| {
            let slice = &request.slices[error.order];
            PageError::new(error, slice).unwrap()
        })
        .collect();
    let encoding = files
        .iter()
        .find_map(|f| f.encoded_source.as_ref().map(|pair| pair.1.as_str()));
    let scope = Scope {
        encoding,
        ..Scope::default()
    };
    Renderer::new(files, &[], &errors, input_indices, scope)
        .render(chars, bytes, false)
        .text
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

fn render_fair_prefix(one: &[Entry<'_>], caps: Caps, scope: Scope<'_>) -> Option<Page> {
    let Entry::Slice(file, window, _, _) = one[0] else {
        return None;
    };
    let row = window.rows.first()?;
    if window.clipped_first || !caps.fits(row) {
        return render_first_prefix(one, caps, scope);
    }
    // A short complete row may still fit with just the revision and path.
    if window.unchanged || window.start == window.end {
        return None;
    }
    let pending = PendingPage::new(one, window.start + 1, 0);
    let marker = row_prefix(window, window.start);
    let text = format!(
        "{} [rev:{}]\n{marker}{row}\n{}",
        file.display,
        file.rev,
        pending.hint(scope)
    );
    caps.fits(&text).then(|| Page::new(text, pending))
}

/// Only split a row when there is no whole-row boundary to use. Reserve the
/// maximum offset width, then generate both continuations from the actual cut.
fn render_first_prefix(entries: &[Entry<'_>], caps: Caps, scope: Scope<'_>) -> Option<Page> {
    let first = entries
        .iter()
        .position(|entry| !matches!(entry, Entry::Slice(_, w, _, _) if w.unchanged));
    let Some(index) = first else {
        return caps
            .fits("Unchanged")
            .then(|| Page::new("Unchanged".into(), PendingPage::default()));
    };
    let entries = &entries[index..];
    let (header, marker, row, line, offset, remaining) = match entries[0] {
        Entry::Slice(file, w, _, _) if file.lines == 0 => {
            let pending = PendingPage::new(&entries[1..], 0, 0);
            let header = single_header(file, w);
            let compact = format!("[rev:{}, 0L]", file.rev);
            // The empty header is the entire item. Commit it only with its continuation.
            for tier in [NoteTier::Full, NoteTier::Cursor] {
                let note = if pending.len() == 0 {
                    String::new()
                } else {
                    format!("\n{}", tier.hint(&pending, scope))
                };
                for prefix in [&header, &compact] {
                    let text = format!("{prefix}{note}");
                    if caps.fits(&text) {
                        return Some(Page::new(text, pending));
                    }
                }
            }
            return None;
        }
        Entry::Slice(file, w, _, _) => {
            let header = format!("{} [rev:{}, {}L]\n", file.display, file.rev, file.lines);
            (
                header,
                row_prefix(w, w.start),
                w.rows.first()?.as_str(),
                w.start,
                w.start_char.unwrap_or(0),
                w.first_line_total_chars,
            )
        }
        Entry::Error(error) => (
            String::new(),
            String::new(),
            error.text.as_str(),
            0,
            0,
            error.text.chars().count(),
        ),
    };
    let total = offset + remaining;
    let worst = PendingPage::new(entries, line, remaining);
    for &tier in NOTES {
        let prefix = if matches!(tier, NoteTier::Cursor) {
            marker.clone()
        } else {
            format!("{header}{marker}")
        };
        let suffix = |taken: usize, pending: &PendingPage| {
            let mut note = String::new();
            if line > 0 && matches!(tier, NoteTier::Rich) && taken < remaining {
                note.push_str(&format!(
                    "\n[L{line}: chars {}-{} of {total}; clipped to output budget]",
                    offset + 1,
                    offset + taken
                ));
            }
            if line > 0 && matches!(tier, NoteTier::Full) && taken < remaining {
                note.push_str("\n[clipped to budget]");
            }
            if pending.len() != 0 {
                note.push('\n');
                // When a source line cannot fit the first page, keep the
                // budget remedy alongside the smallest replayable hint.
                if matches!(tier, NoteTier::Cursor)
                    && line > 0
                    && offset == 0
                    && remaining > caps.chars
                    && caps.bytes >= caps.chars
                {
                    note.push_str("Raise max_chars or ");
                }
                note.push_str(&tier.hint(pending, scope));
            }
            note
        };
        let reserve = suffix(remaining.saturating_sub(1), &worst);
        let fixed_chars = prefix.chars().count() + reserve.chars().count();
        let fixed_bytes = wire_bytes(&prefix) + wire_bytes(&reserve);
        if fixed_chars > caps.chars || fixed_bytes > caps.bytes {
            continue;
        }
        let room = Caps {
            chars: caps.chars - fixed_chars,
            bytes: caps.bytes - fixed_bytes,
        };
        let fitted = room.prefix(row);
        let taken = fitted.chars().count();
        if taken == 0 && remaining > 0 {
            continue;
        }
        // Avoid spending an entire page on a hint for one or two characters.
        if taken < remaining.min(16)
            && scope.encoding.is_some()
            && !matches!(tier, NoteTier::Cursor)
        {
            continue;
        }
        let pending = if taken < remaining {
            PendingPage::new(entries, line, taken)
        } else if line > 0 {
            PendingPage::new(entries, line + 1, 0)
        } else {
            PendingPage::new(&entries[1..], 0, 0)
        };
        let note = suffix(taken, &pending);
        let text = format!("{prefix}{fitted}{note}");
        if caps.fits(&text) {
            return Some(Page::new(text, pending));
        }
    }
    None
}

fn render_whole_lines(
    entries: &[Entry<'_>],
    caps: Caps,
    scope: Scope<'_>,
    tiers: &[NoteTier],
) -> Option<Page> {
    let mut writer = Writer {
        output: String::new(),
        room: caps,
        boundaries: Vec::new(),
    };
    let mut previous_slice_file: Option<&str> = None;
    for (entry_idx, entry) in entries.iter().enumerate() {
        let separator = if entry_idx == 0 { "" } else { "\n\n" };
        match entry {
            Entry::Slice(file, w, _, _) => {
                let mut header = String::new();
                if entries.len() == 1 {
                    header = single_header(file, w);
                } else {
                    if previous_slice_file != Some(file.display.as_str()) {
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
                if !writer.append(&header) {
                    return writer.truncate(entries, scope, tiers);
                }
                if !w.unchanged {
                    for (index, row) in w.rows.iter().enumerate() {
                        let number = w.start + index;
                        let line = format!("\n{}{row}", row_prefix(w, number));
                        if (index == 0 && w.clipped_first) || !writer.append(&line) {
                            return writer.truncate(entries, scope, tiers);
                        }
                        if number < w.end {
                            writer.commit(entry_idx, number + 1);
                        }
                    }
                    if w.start + w.rows.len() <= w.end {
                        return writer.truncate(entries, scope, tiers);
                    }
                }
            }
            Entry::Error(error) => {
                if !writer.append(separator) || !writer.append(&error.text) {
                    return writer.truncate(entries, scope, tiers);
                }
                previous_slice_file = None;
            }
        }
        writer.commit(entry_idx + 1, 0);
    }
    Some(Page::new(writer.output, PendingPage::default()))
}
