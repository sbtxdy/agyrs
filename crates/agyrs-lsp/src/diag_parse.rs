use crate::position::{
    PositionEncoding, byte_col_to_lsp_col, lsp_pos_to_one_based_utf8, nth_line_without_eol,
};
use crate::types::{LspDiagnostic, LspDiagnosticSeverity, LspLocation};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{canonicalize_best_effort, file_uri_to_path};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) fn parse_pos(val: Option<&Value>) -> Option<(u32, u32)> {
    let obj = val?;
    let line = u32::try_from(obj.get("line")?.as_u64()?).ok()?;
    let col = u32::try_from(obj.get("character")?.as_u64()?).ok()?;
    Some((line, col))
}

pub(crate) fn parse_diagnostics_for_file(
    path: &Path,
    items: &[Value],
    raw_content: Option<&str>,
    encoding: PositionEncoding,
) -> Vec<LspDiagnostic> {
    let canon = canonicalize_best_effort(path);
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(range) = item.get("range") else {
            continue;
        };
        let (sl, sc) = parse_pos(range.get("start")).unwrap_or((0, 0));
        let (el, ec) = parse_pos(range.get("end")).unwrap_or((sl, sc));
        let (line, column) = lsp_pos_to_one_based_utf8(raw_content, sl, sc, encoding);
        let (end_line, end_column) = lsp_pos_to_one_based_utf8(raw_content, el, ec, encoding);
        let severity =
            LspDiagnosticSeverity::from_lsp_code(item.get("severity").and_then(|v| v.as_u64()));
        let code = item.get("code").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = item
            .get("source")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let message = item
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(LspDiagnostic {
            path: canon.clone(),
            line,
            column,
            end_line,
            end_column,
            severity,
            code,
            source,
            message,
        });
    }
    out.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
    });
    out
}

pub(crate) fn parse_reference_locations(
    items: &[Value],
    position_encoding: PositionEncoding,
    max_file_bytes: u64,
) -> Vec<LspLocation> {
    let mut out = Vec::with_capacity(items.len());
    let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    for item in items {
        let Some(loc_uri) = item.get("uri").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(loc_path) = file_uri_to_path(loc_uri) else {
            continue;
        };
        let canon = canonicalize_best_effort(&loc_path);
        let Some(range) = item.get("range") else {
            continue;
        };
        let (Some((sl, sc)), Some((el, ec))) =
            (parse_pos(range.get("start")), parse_pos(range.get("end")))
        else {
            continue;
        };
        let text_opt = file_cache
            .entry(canon.clone())
            .or_insert_with(|| {
                read_text_file_bounded_auto_gb_with_meta(
                    &canon,
                    max_file_bytes,
                    RequestedEncoding::Auto,
                    false,
                )
                .ok()
                .and_then(|r| match r {
                    BoundedTextReadWithMeta::Ok(d, _) => Some(d.raw_content),
                    _ => None,
                })
            })
            .as_deref();
        let (line, column) = lsp_pos_to_one_based_utf8(text_opt, sl, sc, position_encoding);
        let (end_line, end_column) = lsp_pos_to_one_based_utf8(text_opt, el, ec, position_encoding);
        out.push(LspLocation {
            path: canon,
            line,
            column,
            end_line,
            end_column,
        });
    }
    out
}

pub(crate) fn to_lsp_col(
    raw_content: &str,
    line0: u32,
    utf8_byte_col0: u32,
    encoding: PositionEncoding,
) -> u32 {
    match nth_line_without_eol(raw_content, line0) {
        Some(line) => byte_col_to_lsp_col(line, utf8_byte_col0 as usize, encoding),
        None => utf8_byte_col0,
    }
}
