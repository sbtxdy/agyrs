use super::decode::{DecodeError, decode_chunks, read_normalized};
use super::render::{FileResult, SliceError, render};
use super::request::Selector;
use super::window::{Scan, merge_selectors};
use agyrs_core::budget::{MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, json_string_encoded_len};
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use encoding_rs::{GB18030, UTF_8};
use proptest::prelude::*;
use std::fs::File;
use std::io::{BufRead, Cursor, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct ChunkedBufReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk_sizes: &'a [usize],
    idx: usize,
}

impl<'a> ChunkedBufReader<'a> {
    fn new(data: &'a [u8], chunk_sizes: &'a [usize]) -> Self {
        Self {
            data,
            pos: 0,
            chunk_sizes,
            idx: 0,
        }
    }
}

impl Read for ChunkedBufReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = self.fill_buf()?;
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChunkedBufReader<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.pos >= self.data.len() {
            return Ok(&[]);
        }
        let step = self.chunk_sizes[self.idx % self.chunk_sizes.len()].max(1);
        let end = (self.pos + step).min(self.data.len());
        Ok(&self.data[self.pos..end])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.data.len());
        if amt > 0 {
            self.idx = self.idx.wrapping_add(1);
        }
    }
}

struct TempDecodeFile {
    path: PathBuf,
}

impl TempDecodeFile {
    fn write(bytes: &[u8]) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agyrs-outline-decode-prop-{}-{id}.txt",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write temp decode test file");
        Self { path }
    }
}

impl Drop for TempDecodeFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn text_token_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            3 => Just("\r".to_string()),
            3 => Just("\n".to_string()),
            3 => Just("\r\n".to_string()),
            3 => Just("ascii_token".to_string()),
            2 => Just("中文片段".to_string()),
            2 => Just("🚀".to_string()),
            1 => "[A-Za-z0-9_ \t\"\\\\]{1,12}",
        ],
        0..=28,
    )
    .prop_map(|parts| parts.concat())
}

fn gb18030_cjk_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            2 => Just("中文".to_string()),
            2 => Just("编码测试".to_string()),
            2 => Just("\r\n".to_string()),
            2 => Just("\r".to_string()),
            2 => Just("\n".to_string()),
            2 => Just("line_part".to_string()),
        ],
        1..=20,
    )
    .prop_map(|parts| {
        let joined = parts.concat();
        if joined.is_ascii() {
            format!("中文_{joined}")
        } else {
            joined
        }
    })
}

fn render_text_line_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            2 => Just("fn alpha() {}".to_string()),
            2 => Just("中文注释".to_string()),
            2 => Just("🚀".to_string()),
            2 => Just("\"quoted\\path\"\tval".to_string()),
            1 => "[A-Za-z0-9_ ./:;\\\\\"\\t]{1,24}",
        ],
        0..=6,
    )
    .prop_map(|parts| parts.concat())
}

fn make_file_result(
    display: String,
    lines_vec: &[String],
    selectors: Vec<(usize, Selector)>,
) -> Option<FileResult> {
    let text = lines_vec.join("\n");
    let merged = merge_selectors(&selectors, &[], None, usize::MAX);
    if merged.windows.is_empty() {
        return None;
    }
    let mut scan = Scan::new(merged.windows);
    scan.push(&text);
    let out = scan.finish();
    (!out.windows.is_empty()).then_some(FileResult {
        source: None,
        display,
        encoded_source: None,
        rev: out.rev,
        lines: out.lines,
        windows: out.windows,
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn decode_chunks_matches_normalize_crlf_across_chunk_boundaries(
        text in text_token_strategy(),
        cjk_text in gb18030_cjk_strategy(),
        chunks in prop::collection::vec(1usize..=17usize, 1..=16),
    ) {
        let expected_utf8 = normalize_crlf_cow(&text);
        let mut utf8_reader = ChunkedBufReader::new(text.as_bytes(), &chunks);
        let mut actual_utf8 = String::new();
        decode_chunks(&mut utf8_reader, UTF_8, |piece| {
            actual_utf8.push_str(piece);
            Ok(())
        })
        .map_err(|e| match e {
            DecodeError::Malformed => TestCaseError::fail("unexpected Malformed UTF-8"),
            DecodeError::Other(msg) => TestCaseError::fail(msg),
        })?;
        prop_assert_eq!(actual_utf8, expected_utf8.as_ref());

        let (gb_bytes, _, had_unmappable) = GB18030.encode(&cjk_text);
        prop_assert!(!had_unmappable);
        let expected_gb = normalize_crlf_cow(&cjk_text);
        let mut gb_reader = ChunkedBufReader::new(gb_bytes.as_ref(), &chunks);
        let mut actual_gb = String::new();
        decode_chunks(&mut gb_reader, GB18030, |piece| {
            actual_gb.push_str(piece);
            Ok(())
        })
        .map_err(|e| match e {
            DecodeError::Malformed => TestCaseError::fail("unexpected Malformed GB18030"),
            DecodeError::Other(msg) => TestCaseError::fail(msg),
        })?;
        prop_assert_eq!(actual_gb, expected_gb.as_ref());

        // `Auto` mode falls back to GB18030 on the same file handle when UTF-8 fails.
        if std::str::from_utf8(gb_bytes.as_ref()).is_err() {
            let tmp = TempDecodeFile::write(gb_bytes.as_ref());
            let file = File::open(&tmp.path).expect("reopen temp gb18030 file");
            let auto_decoded = read_normalized(
                file,
                RequestedEncoding::Auto,
                String::new,
                |buf, piece| {
                    buf.push_str(piece);
                    Ok(())
                },
            )
            .map_err(TestCaseError::fail)?;
            prop_assert_eq!(auto_decoded, expected_gb.as_ref());
        } else {
            let mut single = Cursor::new(text.as_bytes());
            let mut single_out = String::new();
            decode_chunks(&mut single, UTF_8, |piece| {
                single_out.push_str(piece);
                Ok(())
            })
            .map_err(|e| match e {
                DecodeError::Malformed => TestCaseError::fail("unexpected Malformed UTF-8"),
                DecodeError::Other(msg) => TestCaseError::fail(msg),
            })?;
            prop_assert_eq!(single_out, expected_utf8.as_ref());
        }
    }

    #[test]
    fn slices_render_enforces_char_and_json_wire_byte_caps(
        file_lines_a in prop::collection::vec(render_text_line_strategy(), 1..=12),
        file_lines_b in prop::collection::vec(render_text_line_strategy(), 1..=10),
        err_msg in render_text_line_strategy(),
        max_chars in 0usize..=2000usize,
        max_bytes in 0usize..=2000usize,
    ) {
        let len_a = file_lines_a.len();
        let len_b = file_lines_b.len();
        let mut files = Vec::new();
        if let Some(f1) = make_file_result(
            "src/a\"b\\c.rs".to_string(),
            &file_lines_a,
            vec![(0, Selector::Range(1, len_a))],
        ) {
            files.push(f1);
        }
        if let Some(f2) = make_file_result(
            "src/中文.ts".to_string(),
            &file_lines_b,
            vec![
                (1, Selector::Around { line: 1, radius: 2 }),
                (2, Selector::From(len_b)),
            ],
        ) {
            files.push(f2);
        }
        let errors = vec![SliceError {
            order: 3,
            display: "missing\\file\".rs".to_string(),
            message: err_msg,
        }];
        let input_indices = [0usize, 1, 2, 3];

        let out = render(&files, errors, &input_indices, max_chars, max_bytes);

        prop_assert!(
            out.chars().count() <= max_chars,
            "char cap exceeded: {} > {} for out={out:?}",
            out.chars().count(),
            max_chars
        );
        if max_bytes >= MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 2 {
            let wire_total = json_string_encoded_len(&out) + MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES;
            prop_assert!(
                wire_total <= max_bytes,
                "wire byte cap exceeded: {wire_total} > {max_bytes} for out={out:?}"
            );
        } else {
            prop_assert!(
                out.is_empty(),
                "expected empty output below envelope minimum ({} bytes), got {out:?}",
                max_bytes
            );
        }
    }
}

#[test]
fn writer_truncate_falls_back_to_compact_encoded_hint_under_tight_budget() {
    let lines_vec: Vec<String> = (1..=30).map(|i| format!("row_{i:02}")).collect();
    let mut file = make_file_result(
        "deep/file.txt".to_string(),
        &lines_vec,
        vec![(0, Selector::Range(1, 30))],
    )
    .expect("file result");
    let deep_abs = format!("C:/repo/{}file.txt", "nested_dir/".repeat(16));
    file.encoded_source = Some((deep_abs, "gb18030".to_string()));

    // Tight char budget (140): full [resume request: {...}] exceeds budget (~260 chars),
    // while header + first rows + [slices[0]: L...-L30; top-level encoding=gb18030] fits cleanly.
    let out = render(&[file], Vec::new(), &[0], 140, 300);
    assert!(out.chars().count() <= 140, "out={out}");
    assert!(
        out.contains("[slices[0]: L") && out.contains("-L30; top-level encoding=gb18030]"),
        "expected complete compact_encoded_hint fallback, got:\n{out}"
    );
    assert!(
        !out.contains("[resume request:"),
        "clipped long resume_hint must not leak:\n{out}"
    );
}
