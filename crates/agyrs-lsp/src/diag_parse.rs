use crate::position::{PositionEncoding, lsp_pos_to_one_based_utf8};
use crate::types::{LspDiagnostic, LspDiagnosticSeverity};
use agyrs_core::paths::canonicalize_best_effort;
use serde_json::Value;
use std::path::Path;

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
