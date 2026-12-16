//! One path, one leading window. Keep the full end in PendingPage so the
//! continuation and read journal reflect exactly the rows actually returned.

use super::{
    Caps, Entry, NoteTier, Page, PendingPage, Renderer, Writer, render_first_prefix,
    render_whole_lines, wire_bytes,
};
use crate::ReadPreview;
use agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES;

impl Renderer<'_> {
    pub(in crate::slices) fn preview(
        &self,
        chars: usize,
        bytes: usize,
        preview: &ReadPreview<'_>,
    ) -> Page {
        let entries = self.entries.as_slice();
        let [Entry::Slice(file, window, _, _)] = entries else {
            return self.render(chars, bytes, false);
        };
        let caps = Caps {
            chars,
            bytes: bytes.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 2),
        };
        if window.unchanged || file.lines == 0 {
            let page = self.render(chars, bytes, false);
            if !page.progressed && !window.unchanged && caps.fits("[0L]") {
                return Page::new("[0L]".to_owned(), PendingPage::default());
            }
            return page;
        }
        if file.lines <= preview.limit
            && let Some(full) = render_whole_lines(entries, caps, self.scope, &[])
        {
            return full;
        }
        let mut writer = Writer {
            output: String::new(),
            room: caps,
            boundaries: Vec::new(),
        };
        for (i, row) in window.rows.iter().take(preview.limit).enumerate() {
            let line = i + 1;
            if window.clipped_first || !writer.append(&format!("\n{line}:{row}")) {
                break;
            }
            if line < file.lines {
                writer.commit(0, line + 1);
            } else {
                // A short file may fit in full once we drop the long path.
                for header in [
                    format!("[rev:{}, {}L]", file.rev, file.lines),
                    format!("[{}L]", file.lines),
                ] {
                    if writer.room.fits(&header) {
                        return Page::new(header + &writer.output, PendingPage::default());
                    }
                }
            }
        }
        // Prefer at least one declaration over a few more source rows. All
        // samples from a longer prefix remain valid if the body has to shrink.
        let mut sampled = None;
        for tier in [NoteTier::Rich, NoteTier::Full, NoteTier::Compact] {
            let compact = matches!(tier, NoteTier::Compact);
            for point in writer.boundaries.iter().rev() {
                let shown = point.line - 1;
                let omitted = file.lines - shown;
                let unit = if omitted == 1 { "line" } else { "lines" };
                let header = if compact {
                    format!("[L1-{shown}/{}, {omitted} omitted]", file.lines)
                } else {
                    format!(
                        "{} [rev:{}, showing L1-{shown} of {}, {omitted} {unit} omitted]",
                        file.display, file.rev, file.lines
                    )
                };
                let resume = if compact {
                    "\n[resume: cursor.arguments]".to_owned()
                } else {
                    format!(
                        "\nContinue with read_slices by symbol, start_line={} or cursor.arguments.",
                        point.line
                    )
                };
                if !point.room.fits(&format!("{header}{resume}")) {
                    continue;
                }
                let mut note = String::new();
                if matches!(tier, NoteTier::Rich) {
                    let hints = sampled.get_or_insert_with(|| preview.declarations(shown));
                    if let [notice] = hints.as_slice()
                        && notice.starts_with('[')
                        && notice.ends_with(']')
                    {
                        note = format!("\n{notice}");
                        if !point.room.fits(&format!("{header}{note}{resume}")) {
                            continue;
                        }
                    } else if let Some(first) = hints.first() {
                        note = format!(
                            "\nOmitted declarations sampled through L{}\n{first}",
                            preview.through
                        );
                        if !point.room.fits(&format!("{header}{note}{resume}")) {
                            continue;
                        }
                        for hint in &hints[1..] {
                            if !point.room.fits(&format!("{header}{note}\n{hint}{resume}")) {
                                break;
                            }
                            note.push('\n');
                            note.push_str(hint);
                        }
                    }
                }
                let pending = PendingPage::new(entries, point.line, 0);
                let body = &writer.output[..point.len];
                let hint = format!("\n{}", pending.hint(self.scope));
                let extra = if point.room.fits(&format!("{header}{note}{resume}{hint}")) {
                    hint.as_str()
                } else {
                    ""
                };
                return Page::new(format!("{header}{body}{note}{resume}{extra}"), pending);
            }
        }
        // A single very long line may need a Unicode-safe character cursor.
        // The first line is itself unfinished. Counting only subsequent
        // rows would misleadingly say "0 omitted" on a one-line file.
        let notice = if file.lines == 1 {
            "[partial L1/1]\n".to_owned()
        } else {
            format!("[partial L1/{}, {} omitted]\n", file.lines, file.lines - 1)
        };
        let reduced = Caps {
            chars: caps.chars.saturating_sub(notice.len()),
            bytes: caps.bytes.saturating_sub(wire_bytes(&notice)),
        };
        if let Some(mut fragment) = render_first_prefix(entries, reduced, self.scope) {
            fragment.text.insert_str(0, &notice);
            return fragment;
        }
        // Under a tight limit keep the partial marker and the cursor, even
        // if the generic prefix renderer's extra budget advice will not fit.
        let resume = "\n[resume: cursor.arguments]";
        let room = Caps {
            chars: reduced.chars.saturating_sub(2 + resume.len()),
            bytes: reduced.bytes.saturating_sub(2 + wire_bytes(resume)),
        };
        if let Some(row) = window.rows.first() {
            let prefix = room.prefix(row);
            let taken = prefix.chars().count();
            if taken > 0 && taken < window.first_line_total_chars {
                return Page::new(
                    format!("{notice}1:{prefix}{resume}"),
                    PendingPage::new(entries, 1, taken),
                );
            }
        }
        Page {
            text: String::new(),
            pending: PendingPage::new(entries, 0, 0),
            progressed: false,
        }
    }
}
