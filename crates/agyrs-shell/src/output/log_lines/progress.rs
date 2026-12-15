//! Keep CR-delimited progress frames bounded even when the physical line spans many reads.

use super::LineScanCtx;
use crate::output::ansi::{AnsiState, scan_ansi};
use crate::output::encoding::{StreamEncoding, decode_bytes_with_fallback};
use crate::output::line_scan::{MAX_RAW_LINE_BYTES, exceeds_regex_limit, strip_line_ending};
use crate::output::log_lines_fast::{DecodeSpec, SelectionState};
use crate::output::sanitize::detect_binary_decoded_text;
use crate::output::terminal_line::ProgressRenderer;

/// Leave the last code unit pending: a CR immediately before the next block may be CRLF.
fn frame_boundary(bytes: &[u8], encoding: StreamEncoding) -> Option<usize> {
    let unit = encoding.unit_bytes();
    let prefix = &bytes[..bytes.len() - unit];
    if !encoding.is_utf16() {
        return memchr::memrchr(b'\r', prefix).map(|i| i + 1);
    }
    let cr = if encoding == StreamEncoding::Utf16Be {
        [0, b'\r']
    } else {
        [b'\r', 0]
    };
    prefix
        .as_chunks::<2>()
        .0
        .iter()
        .rposition(|pair| *pair == cr)
        .map(|i| (i + 1) * 2)
}

pub(super) struct ProgressLine {
    spec: DecodeSpec,
    pos: u64,
    offset: Option<u64>,
    full: ProgressRenderer,
    // A manual offset changes what is returned, but the regex still sees the whole line.
    suffix: Option<(u64, ProgressRenderer)>,
}

impl ProgressLine {
    pub(super) fn new(spec: DecodeSpec, start: u64, offset: u64, ansi: AnsiState) -> Self {
        Self {
            spec,
            pos: start,
            offset: (offset > start).then_some(offset),
            full: ProgressRenderer::new(ansi),
            suffix: None,
        }
    }

    pub(super) fn write(&mut self, raw: &[u8], text: &str) -> bool {
        if text.contains('\0') || detect_binary_decoded_text(text).is_some() {
            return false;
        }

        let end = self.pos + raw.len() as u64;
        let mut from = 0;
        if let Some(offset) = self.offset.filter(|pos| (self.pos..end).contains(pos)) {
            let (idx, begin) = self.spec.align_at(raw, text, self.pos, offset);
            from = idx;
            let mut ansi = self.full.ansi;
            scan_ansi(&text[..from], &mut ansi, |_, _| {});
            self.suffix = Some((begin, ProgressRenderer::new(ansi)));
        }
        if let Some((_, suffix)) = &mut self.suffix
            && !suffix.write(&text[from..])
        {
            return false;
        }
        self.pos = end;
        self.full.write(text)
    }

    pub(super) fn finish(
        self,
        start: u64,
        selection: &mut SelectionState<'_>,
    ) -> Option<AnsiState> {
        if !self.full.saw_cr() {
            return None;
        }
        let (target, ansi) = self.full.finish();
        let body = strip_line_ending(&target);
        if exceeds_regex_limit(body) {
            return None;
        }
        if let Some(matched) = selection.match_line(body, self.pos) {
            let (begin, text) = match self.suffix {
                Some((begin, suffix)) => {
                    let text = suffix.finish().0;
                    if exceeds_regex_limit(strip_line_ending(&text)) {
                        return None;
                    }
                    (begin, text)
                }
                None => (start, target),
            };
            selection.collect_progress(text, start, self.pos, begin, matched);
        }
        Some(ansi)
    }
}

impl LineScanCtx<'_> {
    /// Reduce only complete frames. A true oversized frame keeps the normal skip warning.
    pub(super) fn buffer_segment(
        &self,
        pending: &mut Vec<u8>,
        mut segment: &[u8],
        start: u64,
        progress: &mut Option<ProgressLine>,
    ) -> bool {
        while pending.len() + segment.len() > MAX_RAW_LINE_BYTES {
            if !self.selection.params.strip_ansi {
                return false;
            }
            let take = MAX_RAW_LINE_BYTES - pending.len();
            pending.reserve_exact(take);
            pending.extend_from_slice(&segment[..take]);
            segment = &segment[take..];
            let spec = self.selection.decode_spec();
            let Some(cut) = frame_boundary(pending, spec.encoding) else {
                return false;
            };
            let line = progress.get_or_insert_with(|| {
                ProgressLine::new(spec, start, self.selection.start, self.ansi_at(start))
            });
            let raw = &pending[..cut];
            let decoded =
                decode_bytes_with_fallback(raw, spec.encoding, line.pos == 0, spec.fallback);
            if !line.write(raw, &decoded) {
                return false;
            }
            pending.drain(..cut);
        }
        pending.extend_from_slice(segment);
        true
    }
}
