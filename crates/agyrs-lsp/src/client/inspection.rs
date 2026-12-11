use super::{LspClient, LspError, PositionEncoding, content_rev, indexing_timeout, to_lsp_col};
use crate::diag_parse::parse_pos;
use crate::position::lsp_col_to_byte_col;
use agyrs_core::paths::file_uri_to_path;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug)]
pub struct LspInspection {
    pub server: String,
    pub definitions: Result<Option<Vec<InspectionSite>>, LspError>,
    pub hover: Result<Option<String>, LspError>,
    pub implementations: Result<Option<Vec<InspectionSite>>, LspError>,
    pub references: Result<Option<Vec<InspectionSite>>, LspError>,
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

impl LspClient {
    pub(crate) async fn inspect(
        &self,
        path: &Path,
        ((line0, column0), expected_rev): ((u32, u32), &str),
        timeout: Duration,
    ) -> Result<LspInspection, LspError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let _guard = self.doc_sync_lock.lock().await;
        let (uri, _, source, _) = self.sync_document_inner(path).await?;
        if content_rev(&source) != expected_rev {
            return Err(LspError::Protocol {
                method: "inspect".to_string(),
                message: "source changed after resolving target; retry".to_string(),
            });
        }
        self.resync_other_open_docs_inner(path).await;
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
        let (definitions, hover, implementations, references) = tokio::join!(
            query("textDocument/definition", params.clone()),
            query("textDocument/hover", params.clone()),
            query("textDocument/implementation", params),
            query("textDocument/references", refs_params),
        );
        Ok(LspInspection {
            server: self.detected.server_name.clone(),
            definitions: definitions
                .and_then(|value| sites(value, "textDocument/definition", encoding)),
            hover: hover.and_then(hover_text),
            implementations: implementations
                .and_then(|value| sites(value, "textDocument/implementation", encoding)),
            references: references
                .and_then(|value| sites(value, "textDocument/references", encoding)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::path_to_file_uri;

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
