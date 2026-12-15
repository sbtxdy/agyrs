//! Observe only pack bodies visible after analyze applies its final wire budget.
use crate::output::{PARTIAL_PREFIX, STATIC_PREFIX};
use agyrs_core::ToolOutput;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

tokio::task_local! {
    static READS: RefCell<Vec<Body>>;
}

pub(super) struct Body {
    pub path: PathBuf,
    pub start: usize,
    pub lines: usize,
    pub rendered: String,
    pub numbered: bool,
}

impl Body {
    fn deliver(&self, text: &str, observe: &mut impl FnMut(&Path, &str, usize)) {
        let Some(tail) = text.get(self.start..) else {
            return;
        };
        // The renderer records byte offsets, so source text resembling a pack
        // header cannot create evidence. Only complete matching lines count.
        let end = self
            .rendered
            .lines()
            .take(self.lines)
            .zip(tail.lines())
            .take_while(|(expected, sent)| expected == sent)
            .count();
        if end == 0 {
            return;
        }
        if self.numbered {
            // Invert format_with_line_numbers, preserving a final newline.
            let source = self
                .rendered
                .split('\n')
                .filter_map(|line| line.split_once(" | ").map(|(_, body)| body))
                .collect::<Vec<_>>()
                .join("\n");
            observe(&self.path, &source, end);
        } else {
            observe(&self.path, &self.rendered, end);
        }
    }
}

pub(super) fn enabled() -> bool {
    READS.try_with(|_| ()).is_ok()
}

pub(super) fn stage(bodies: Vec<Body>) {
    let _ = READS.try_with(|reads| reads.replace(bodies));
}

/// Scope observations to a single request, including any final analyze spill
/// or truncation. The caller owns session resolution and history storage.
pub fn with_pack_reads(
    future: impl Future<Output = ToolOutput>,
    mut observe: impl FnMut(&Path, &str, usize),
) -> impl Future<Output = ToolOutput> {
    // Keep the nested analyze future off the caller's async stack.
    let future = Box::pin(future);
    READS.scope(RefCell::default(), async move {
        let output = future.await;
        if !output.is_error {
            let mut text = output.text.as_str();
            // The spill footer and preview notice are not source rows.
            if let Some(start) = output.structured_content.as_ref().and_then(|metadata| {
                metadata["cursor"]["arguments"]["slices"][0]["start_line"].as_u64()
            }) {
                let shown = text
                    .split_inclusive('\n')
                    .take((start as usize).saturating_sub(1))
                    .map(str::len)
                    .sum::<usize>();
                text = &text[..shown];
            }
            let text = text
                .strip_prefix(PARTIAL_PREFIX)
                .or_else(|| text.strip_prefix(STATIC_PREFIX))
                .unwrap_or(text);
            for body in READS.with(RefCell::take) {
                body.deliver(text, &mut observe);
            }
        }
        output
    })
}
