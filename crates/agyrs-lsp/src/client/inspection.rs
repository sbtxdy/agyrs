use super::{LspClient, LspError, PositionEncoding, content_rev, indexing_timeout, to_lsp_col};
use crate::diag_parse::parse_pos;
use crate::position::{byte_col_to_lsp_col, lsp_col_to_byte_col};
use agyrs_core::paths::file_uri_to_path;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InspectionSite {
    pub path: PathBuf,
    pub line: usize,
    column0: u32,
    encoding: PositionEncoding,
}

impl InspectionSite {
    pub fn from_utf16(path: PathBuf, line0: u32, column0: u32) -> Self {
        Self {
            path,
            line: line0 as usize + 1,
            column0,
            encoding: PositionEncoding::Utf16,
        }
    }

    pub fn byte_column0(&self, line_text: &str) -> usize {
        lsp_col_to_byte_col(line_text, self.column0, self.encoding)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct TypeHint {
    pub line: usize,
    pub character: u32,
    pub label: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct LspInspection {
    pub server: String,
    pub definitions: Result<Option<Vec<InspectionSite>>, LspError>,
    pub hover: Result<Option<String>, LspError>,
    pub implementations: Result<Option<Vec<InspectionSite>>, LspError>,
    pub references: Result<Option<Vec<InspectionSite>>, LspError>,
    pub type_hints: Result<Option<Vec<TypeHint>>, LspError>,
}

fn invalid_response(method: &str) -> LspError {
    LspError::Protocol {
        method: method.to_string(),
        message: "malformed or unsupported response".to_string(),
    }
}

fn sites(
    result: Value,
    method: &str,
    encoding: PositionEncoding,
) -> Result<Option<Vec<InspectionSite>>, LspError> {
    let items = match result {
        Value::Null => return Ok(None),
        Value::Array(items) => items,
        item => vec![item],
    };
    let mut locations = Vec::with_capacity(items.len());
    for item in items {
        let uri = item.get("targetUri").or_else(|| item.get("uri"));
        let path = uri
            .and_then(Value::as_str)
            .and_then(file_uri_to_path)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid_response(method))?;
        let range = item
            .get("targetSelectionRange")
            .or_else(|| item.get("range"));
        let (line0, column0) = parse_pos(range.and_then(|range| range.get("start")))
            .ok_or_else(|| invalid_response(method))?;
        locations.push(InspectionSite {
            path,
            line: line0 as usize + 1,
            column0,
            encoding,
        });
    }
    locations.sort_by(|left, right| {
        (&left.path, left.line, left.column0).cmp(&(&right.path, right.line, right.column0))
    });
    locations.dedup();
    Ok(Some(locations))
}

fn hover_text(result: Value) -> Result<Option<String>, LspError> {
    if result.is_null() {
        return Ok(None);
    }
    let contents = &result["contents"];
    let items = contents
        .as_array()
        .map_or_else(|| std::slice::from_ref(contents), Vec::as_slice);
    let mut text = String::new();
    for item in items {
        let part = item
            .as_str()
            .or_else(|| item["value"].as_str())
            .ok_or_else(|| invalid_response("textDocument/hover"))?;
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(part.trim());
    }
    Ok((!text.is_empty()).then_some(text))
}

fn parse_type_hints(
    value: Value,
    lines: &[&str],
    start: usize,
    encoding: PositionEncoding,
) -> Result<Option<Vec<TypeHint>>, LspError> {
    if value.is_null() {
        return Ok(None);
    }
    let malformed = || invalid_response("textDocument/inlayHint");
    let mut hints = Vec::new();
    for hint in value.as_array().ok_or_else(malformed)? {
        // Only InlayHintKind.Type has type semantics. Parameter labels and
        // unclassified hints must not be presented as inferred types.
        if hint["kind"] != 1 {
            continue;
        }
        let (row, col) = parse_pos(hint.get("position")).ok_or_else(malformed)?;
        let index = (row as usize).checked_sub(start).ok_or_else(malformed)?;
        let line = lines.get(index).ok_or_else(malformed)?;
        let byte = lsp_col_to_byte_col(line, col, encoding);
        if byte_col_to_lsp_col(line, byte, encoding) != col {
            return Err(malformed());
        }
        let label = match &hint["label"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts
                .iter()
                .map(|part| part["value"].as_str())
                .collect::<Option<String>>()
                .ok_or_else(malformed)?,
            _ => return Err(malformed()),
        };
        hints.push(TypeHint {
            line: row as usize + 1,
            character: byte_col_to_lsp_col(line, byte, PositionEncoding::Utf16),
            label,
        });
    }
    Ok(Some(hints))
}

impl LspClient {
    pub(crate) async fn inspect(
        &self,
        path: &Path,
        ((line0, column0), expected_rev): ((u32, u32), &str),
        timeout: Duration,
        hint_lines: Option<(usize, usize)>,
    ) -> Result<LspInspection, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let _guard = self.doc_sync_lock.lock().await;
        let (uri, version, source, _) = self.sync_document_inner(path).await?;
        if content_rev(&source) != expected_rev {
            return Err(LspError::Protocol {
                method: "inspect".to_string(),
                message: "source changed after resolving target; retry".to_string(),
            });
        }
        self.resync_other_open_docs_inner(path).await;
        drop(_guard);
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout("inspect", timeout));
        }
        let encoding = self.caps.position_encoding;
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line0, "character": to_lsp_col(&source, line0, column0, encoding) },
        });
        let mut refs_params = params.clone();
        refs_params["context"] = json!({"includeDeclaration":false});
        let query = |method, params| self.request_with_retry(method, params, deadline, timeout);
        let hints = async {
            let Some((start, end)) = hint_lines.filter(|_| self.caps.supports_inlay_hints) else {
                return Ok(None);
            };
            let start = start.saturating_sub(1);
            let lines: Vec<_> = source
                .lines()
                .skip(start)
                .take(end.saturating_sub(start))
                .collect();
            let last = lines
                .last()
                .ok_or_else(|| invalid_response("textDocument/inlayHint"))?;
            let params = json!({
                "textDocument":{"uri":uri},
                "range":{
                    "start":{"line":start,"character":0},
                    "end":{"line":start+lines.len()-1,"character":byte_col_to_lsp_col(last, last.len(), encoding)}
                }
            });
            let result = query("textDocument/inlayHint", params).await?;
            parse_type_hints(result, &lines, start, encoding)
        };
        let (definitions, hover, implementations, references, type_hints) = tokio::join!(
            query("textDocument/definition", params.clone()),
            query("textDocument/hover", params.clone()),
            query("textDocument/implementation", params),
            query("textDocument/references", refs_params),
            hints,
        );
        if !self.document_is_current(path, version, expected_rev) {
            return Err(LspError::Protocol {
                method: "inspect".into(),
                message: "source changed during inspection; retry".into(),
            });
        }
        Ok(LspInspection {
            server: self.detected.server_name.clone(),
            definitions: definitions
                .and_then(|value| sites(value, "textDocument/definition", encoding)),
            hover: hover.and_then(hover_text),
            implementations: implementations
                .and_then(|value| sites(value, "textDocument/implementation", encoding)),
            references: references
                .and_then(|value| sites(value, "textDocument/references", encoding)),
            type_hints,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::path_to_file_uri;

    #[test]
    fn inlay_types_preserve_utf16_coordinates_and_ignore_parameter_labels() {
        let input = json!([
            {"kind":1,"position":{"line":3,"character":5},"label":[{"value":": "},{"value":"u8"}]},
            {"kind":2,"position":{"line":3,"character":0},"label":"argument:"}
        ]);
        let hints = parse_type_hints(input, &["🦀x"], 3, PositionEncoding::Utf8)
            .unwrap()
            .unwrap();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].label, ": u8");
        assert_eq!((hints[0].line, hints[0].character), (4, 3));
    }

    #[test]
    fn supports_location_links_single_locations_and_utf16() {
        let path = std::env::temp_dir().join("test.ts");
        let uri = path_to_file_uri(&path).unwrap();
        let range = json!({"start":{"line":4,"character":2}});
        let location = json!({"uri":uri,"range":range});
        let link = json!({"targetUri":uri,"targetSelectionRange":range});
        let parse = |value| sites(value, "definition", PositionEncoding::Utf16).unwrap();
        assert_eq!(parse(Value::Null), None);
        assert_eq!(parse(json!([])), Some(Vec::new()));
        let hits = parse(json!([link, location])).unwrap();
        assert_eq!(hits, parse(location).unwrap());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 5);
        assert_eq!(hits[0].byte_column0("🦀foo"), 4);
        assert!(sites(json!({}), "definition", PositionEncoding::Utf8).is_err());
    }

    #[test]
    fn supports_all_hover_content_forms_without_inventing_types() {
        let parse = |contents| hover_text(json!({"contents":contents})).unwrap().unwrap();
        assert_eq!(parse(json!("foo")), "foo");
        assert_eq!(
            parse(json!({"kind":"markdown","value":"**foo**"})),
            "**foo**"
        );
        assert_eq!(
            parse(json!([{"language":"rs","value":"fn foo()"},"Docs"])),
            "fn foo()\nDocs"
        );
        assert_eq!(hover_text(Value::Null).unwrap(), None);
        assert!(hover_text(json!({"contents":true})).is_err());
    }
}
