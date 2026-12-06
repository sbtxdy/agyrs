//! Parallel `with_stats` file line-count and size annotation for `glob` queries.

use crate::parse::types::QueryBudget;
use agyrs_core::encoding::{Utf16BomKind, detect_utf16_bom, is_likely_binary_text_buffer};
use rayon::prelude::*;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_STATS_LINE_SCAN_BYTES: usize = 2 * 1024 * 1024;
const STATS_SCAN_CHUNK_BYTES: usize = 64 * 1024;

pub struct StatItem {
    pub display: String,
    pub abs: PathBuf,
}

struct ScannableStat {
    index: usize,
    display: String,
    abs: PathBuf,
    size: usize,
}

fn format_compact_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn count_utf16_chunk(
    chunk: &[u8],
    kind: Utf16BomKind,
    carry_byte: &mut Option<u8>,
    newlines: &mut usize,
    last_unit: &mut Option<u16>,
) {
    let mut slice = chunk;
    if let Some(prev) = carry_byte.take()
        && let Some((&first, rest)) = slice.split_first()
    {
        let unit = match kind {
            Utf16BomKind::Le => u16::from_le_bytes([prev, first]),
            Utf16BomKind::Be => u16::from_be_bytes([prev, first]),
        };
        if unit == 0x000A {
            *newlines += 1;
        }
        *last_unit = Some(unit);
        slice = rest;
    }
    let (pairs, rem) = slice.as_chunks::<2>();
    for &pair in pairs {
        let unit = match kind {
            Utf16BomKind::Le => u16::from_le_bytes(pair),
            Utf16BomKind::Be => u16::from_be_bytes(pair),
        };
        if unit == 0x000A {
            *newlines += 1;
        }
        *last_unit = Some(unit);
    }
    if let Some(&b) = rem.first() {
        *carry_byte = Some(b);
    }
}

fn count_lines_within_deadline(abs_path: &Path, size: usize, deadline: Instant) -> String {
    let size_label = format_compact_bytes(size as u64);
    if Instant::now() >= deadline {
        return format!(" (? lines, {size_label})");
    }
    let Ok(mut file) = File::open(abs_path) else {
        return format!(" (unreadable, {size_label})");
    };
    let mut buf = vec![0u8; size.min(STATS_SCAN_CHUNK_BYTES)];
    let mut offset = 0usize;
    let mut newlines = 0usize;
    let mut checked_header = false;
    let mut utf16_kind: Option<Utf16BomKind> = None;
    let mut last_byte: Option<u8> = None;
    let mut last_utf16_unit: Option<u16> = None;
    let mut carry_byte: Option<u8> = None;

    while offset < size {
        if offset > 0 && Instant::now() >= deadline {
            return format!(" (? lines, {size_label})");
        }
        let to_read = buf.len().min(size - offset);
        let Ok(n) = file.read(&mut buf[..to_read]) else {
            return format!(" (unreadable, {size_label})");
        };
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if !checked_header {
            checked_header = true;
            let head = &chunk[..n.min(8192)];
            if is_likely_binary_text_buffer(head, None, Some(size)) {
                return format!(" (binary, {size_label})");
            }
            utf16_kind = detect_utf16_bom(head);
            if let Some(kind) = utf16_kind {
                count_utf16_chunk(
                    &chunk[2..],
                    kind,
                    &mut carry_byte,
                    &mut newlines,
                    &mut last_utf16_unit,
                );
                offset += n;
                continue;
            }
        }

        if let Some(kind) = utf16_kind {
            count_utf16_chunk(
                chunk,
                kind,
                &mut carry_byte,
                &mut newlines,
                &mut last_utf16_unit,
            );
        } else {
            for &b in chunk {
                if b == b'\n' {
                    newlines += 1;
                }
            }
            last_byte = Some(chunk[n - 1]);
        }
        offset += n;
    }

    let lines = if utf16_kind.is_some() {
        match last_utf16_unit {
            None => 0,
            Some(0x000A) => newlines,
            Some(_) => newlines + 1,
        }
    } else {
        match last_byte {
            None => 0,
            Some(b'\n') => newlines,
            Some(_) => newlines + 1,
        }
    };
    let noun = if lines == 1 { "line" } else { "lines" };
    format!(" ({lines} {noun}, {size_label})")
}

pub fn annotate_items_with_stats(items: &[StatItem], budget: &QueryBudget) -> Vec<String> {
    let mut results: Vec<String> = items.iter().map(|it| it.display.clone()).collect();
    enum StatMeta {
        File(u64),
        Dir,
        Skip,
        Unreadable,
    }

    let metas: Vec<StatMeta> = items
        .par_iter()
        .map(|item| match std::fs::metadata(&item.abs) {
            Ok(m) if m.is_file() => StatMeta::File(m.len()),
            Ok(m) if m.is_dir() => StatMeta::Dir,
            Ok(_) => StatMeta::Skip,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StatMeta::Skip,
            Err(_) => StatMeta::Unreadable,
        })
        .collect();

    let mut scannable = Vec::new();
    for (idx, (item, meta)) in items.iter().zip(metas).enumerate() {
        let size_u64 = match meta {
            StatMeta::File(sz) => sz,
            StatMeta::Dir => {
                results[idx] = format!("{} (dir)", item.display);
                continue;
            }
            StatMeta::Skip => continue,
            StatMeta::Unreadable => {
                results[idx] = format!("{} (unreadable)", item.display);
                continue;
            }
        };
        let size_label = format_compact_bytes(size_u64);
        if size_u64 == 0 {
            results[idx] = format!("{} (0 lines, {size_label})", item.display);
            continue;
        }
        if size_u64 > MAX_STATS_LINE_SCAN_BYTES as u64 {
            results[idx] = format!("{} (>2 MB, {size_label})", item.display);
            continue;
        }
        scannable.push(ScannableStat {
            index: idx,
            display: item.display.clone(),
            abs: item.abs.clone(),
            size: size_u64 as usize,
        });
    }

    scannable.sort_by_key(|entry| (entry.size, entry.index));
    let mut remaining_bytes = budget.with_stats_max_scan_bytes;
    let mut to_scan = Vec::new();
    for entry in scannable {
        if entry.size <= remaining_bytes {
            remaining_bytes -= entry.size;
            to_scan.push(entry);
        } else {
            results[entry.index] = format!(
                "{} (? lines, {})",
                entry.display,
                format_compact_bytes(entry.size as u64)
            );
        }
    }

    let deadline = budget.deadline;
    let cancel = budget.cancel.as_ref();
    let scanned: Vec<(usize, String)> = to_scan
        .par_iter()
        .map(|entry| {
            if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return (
                    entry.index,
                    format!(
                        "{} (? lines, {})",
                        entry.display,
                        format_compact_bytes(entry.size as u64)
                    ),
                );
            }
            let suffix = count_lines_within_deadline(&entry.abs, entry.size, deadline);
            (entry.index, format!("{}{suffix}", entry.display))
        })
        .collect();
    for (idx, formatted) in scanned {
        results[idx] = formatted;
    }

    results
}
