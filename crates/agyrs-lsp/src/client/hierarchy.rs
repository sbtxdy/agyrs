use super::{LspClient, LspError, PositionEncoding, content_rev, indexing_timeout, to_lsp_col};
use crate::diag_parse::parse_pos;
use agyrs_core::paths::file_uri_to_path;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_TARGETS: usize = 512;
const PREPARE: &str = "textDocument/prepareCallHierarchy";

#[derive(Debug)]
pub struct CallTarget {
    pub path: PathBuf,
    pub line: usize,
    pub column0: usize,
    pub utf16: bool,
}

#[derive(Debug, Default)]
pub struct CallHierarchy {
    pub targets: Vec<CallTarget>,
    pub partial: bool,
}

fn invalid(message: &str) -> LspError {
    LspError::Protocol {
        method: PREPARE.to_owned(),
        message: message.into(),
    }
}

fn parse_calls(
    result: &Value,
    incoming: bool,
    encoding: PositionEncoding,
) -> Result<CallHierarchy, LspError> {
    let items = result.as_array().ok_or_else(|| invalid("missing calls"))?;
    let mut output = CallHierarchy {
        targets: Vec::with_capacity(items.len().min(MAX_TARGETS)),
        partial: items.len() > MAX_TARGETS,
    };
    for call in items.iter().take(MAX_TARGETS) {
        let item = &call[if incoming { "from" } else { "to" }];
        let path = item["uri"]
            .as_str()
            .and_then(file_uri_to_path)
            .filter(|path| path.is_absolute());
        let start = parse_pos(item.pointer("/selectionRange/start"));
        if let (Some(path), Some((line0, column0))) = (path, start) {
            output.targets.push(CallTarget {
                path,
                line: line0 as usize + 1,
                column0: column0 as usize,
                utf16: encoding == PositionEncoding::Utf16,
            });
        } else {
            output.partial = true;
        }
    }
    Ok(output)
}

impl LspClient {
    pub(crate) async fn call_hierarchy(
        &self,
        path: &Path,
        ((line0, column0), expected_rev): ((u32, u32), &str),
        incoming: bool,
        timeout: Duration,
    ) -> Result<CallHierarchy, LspError> {
        if !self.caps.supports_call_hierarchy {
            return Err(invalid("Call Hierarchy is not supported"));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let _guard = self.doc_sync_lock.lock().await;
        let (uri, _, source, _) = self.sync_document_inner(path).await?;
        if content_rev(&source) != expected_rev {
            return Err(invalid("source changed while tracing; retry"));
        }
        self.resync_other_open_docs_inner(path).await;
        if !self.wait_for_initial_ready(deadline).await? {
            return Err(indexing_timeout(PREPARE, timeout));
        }
        let encoding = self.caps.position_encoding;
        let position = (line0, to_lsp_col(&source, line0, column0, encoding));
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line0, "character": position.1 },
        });
        let prepared = self
            .request_with_retry(PREPARE, params, deadline, timeout)
            .await?;
        let Some([item]) = prepared.as_array().map(Vec::as_slice) else {
            return Err(invalid("missing or ambiguous declaration"));
        };
        if item["uri"].as_str() != Some(uri.as_str())
            || parse_pos(item.pointer("/selectionRange/start")) != Some(position)
        {
            return Err(invalid("Call Hierarchy returned a different declaration"));
        }
        let method = if incoming {
            "callHierarchy/incomingCalls"
        } else {
            "callHierarchy/outgoingCalls"
        };
        let result = self
            .request_with_retry(method, json!({ "item": item }), deadline, timeout)
            .await?;
        parse_calls(&result, incoming, encoding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::path_to_file_uri;

    #[test]
    fn trace_validates_incoming_outgoing_and_malformed_calls() {
        let path = std::env::temp_dir().join("trace.ts");
        let uri = path_to_file_uri(&path).unwrap();
        let target = json!({"uri":uri,"selectionRange":{"start":{"line":5,"character":9}}});
        let calls = json!([{"from":target}, {"to":target}, {}]);
        for incoming in [true, false] {
            let parsed = parse_calls(&calls, incoming, PositionEncoding::Utf16).unwrap();
            assert!(parsed.partial);
            assert_eq!(parsed.targets.len(), 1);
            assert_eq!(parsed.targets[0].line, 6);
            assert_eq!(parsed.targets[0].column0, 9);
            assert!(parsed.targets[0].utf16);
        }
        assert!(parse_calls(&Value::Null, false, PositionEncoding::Utf8).is_err());
        let empty = parse_calls(&json!([]), false, PositionEncoding::Utf8).unwrap();
        assert!(!empty.partial && empty.targets.is_empty());
    }
}
