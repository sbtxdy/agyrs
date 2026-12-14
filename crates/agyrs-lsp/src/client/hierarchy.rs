use super::{
    LspClient, LspError, PositionEncoding, content_rev, indexing_timeout, open_doc_key, to_lsp_col,
};
use crate::diag_parse::parse_pos;
use agyrs_core::paths::{canonicalize_best_effort, file_uri_to_path};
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

fn item_uri_matches_target(item_uri: &str, target_path: &Path) -> bool {
    let Some(item_path) = file_uri_to_path(item_uri).filter(|path| path.is_absolute()) else {
        return false;
    };
    open_doc_key(&canonicalize_best_effort(&item_path))
        == open_doc_key(&canonicalize_best_effort(target_path))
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
            .filter(|path| path.is_absolute())
            .map(|path| canonicalize_best_effort(&path));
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
        let target_path = canonicalize_best_effort(path);
        let (uri, version, source, _) = self.sync_document_inner(&target_path).await?;
        if content_rev(&source) != expected_rev {
            return Err(invalid("source changed while tracing; retry"));
        }
        self.resync_other_open_docs_inner(&target_path).await;
        drop(_guard);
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
        if !item["uri"]
            .as_str()
            .is_some_and(|item_uri| item_uri_matches_target(item_uri, &target_path))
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
        if !self.document_is_current(&target_path, version, expected_rev) {
            return Err(invalid("source changed while tracing; retry"));
        }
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

    #[test]
    fn item_uri_matching_handles_vscode_encoded_windows_drive_and_rejects_other_files() {
        let dir = std::env::temp_dir().join(format!("agyrs-hierarchy-uri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join("app.ts");
        let other = dir.join("other.ts");
        std::fs::write(&app, "export function run() {}\n").unwrap();
        std::fs::write(&other, "export function other() {}\n").unwrap();

        let canon_app = canonicalize_best_effort(&app);
        let canon_other = canonicalize_best_effort(&other);
        let app_uri = path_to_file_uri(&canon_app).unwrap();
        let other_uri = path_to_file_uri(&canon_other).unwrap();

        assert!(item_uri_matches_target(&app_uri, &canon_app));
        assert!(!item_uri_matches_target(&other_uri, &canon_app));
        assert!(!item_uri_matches_target("", &canon_app));
        assert!(!item_uri_matches_target(
            "https://example.invalid/app.ts",
            &canon_app
        ));

        let to_vscode_uri = |uri: &str, pct: &str| -> Option<String> {
            let rest = uri.strip_prefix("file:///")?;
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'/'
            {
                let drive = (bytes[0] as char).to_ascii_lowercase();
                Some(format!("file:///{drive}{pct}{}", &rest[2..]))
            } else {
                None
            }
        };

        if let Some(vscode_upper) = to_vscode_uri(&app_uri, "%3A") {
            assert_ne!(vscode_upper, app_uri);
            assert!(item_uri_matches_target(&vscode_upper, &canon_app));
            let vscode_lower = to_vscode_uri(&app_uri, "%3a").unwrap();
            assert!(item_uri_matches_target(&vscode_lower, &canon_app));
            let localhost_uri = vscode_upper.replacen("file:///", "file://localhost/", 1);
            assert!(item_uri_matches_target(&localhost_uri, &canon_app));

            let other_vscode = to_vscode_uri(&other_uri, "%3A").unwrap();
            assert!(!item_uri_matches_target(&other_vscode, &canon_app));

            let calls = json!([{
                "from": {
                    "uri": vscode_upper,
                    "selectionRange": { "start": { "line": 0, "character": 16 } }
                }
            }]);
            let parsed = parse_calls(&calls, true, PositionEncoding::Utf16).unwrap();
            assert!(!parsed.partial);
            assert_eq!(parsed.targets.len(), 1);
            assert_eq!(parsed.targets[0].path, canon_app);
        } else if cfg!(windows) {
            panic!("expected Windows drive URI: {app_uri}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
