use crate::position::{PositionEncoding, RawTextEdit, apply_text_edits_to_string};
use crate::types::{LspError, LspLanguage, LspRenamePlan, LspWorkspaceFileOp};
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow, read_text_file_bounded};
use agyrs_core::paths::{canonicalize_best_effort, file_uri_to_path, rel_posix_under};
use agyrs_core::rev::content_rev;
use serde_json::Value;
use similar::TextDiff;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

const MAX_EDIT_FILE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
struct PendingEditState {
    original_disk_lf: Option<String>,
    expected_rev: Option<String>,
    current_text: String,
    edit_count: usize,
    is_created: bool,
    overwrite: bool,
    is_deleted: bool,
}

#[derive(Debug)]
enum DocChangeOp {
    TextEdits {
        path: PathBuf,
        edits: Vec<RawTextEdit>,
    },
    CreateFile {
        path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    RenameFile {
        old_path: PathBuf,
        new_path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    DeleteFile {
        path: PathBuf,
    },
}

/// Converts an LSP `WorkspaceEdit` JSON payload into CAS-ready file operations bounded to `allowed_roots`.
pub fn workspace_edit_to_plan(
    workspace_edit: &Value,
    encoding: PositionEncoding,
    allowed_roots: &[PathBuf],
    server_name: &str,
    language: LspLanguage,
) -> Result<LspRenamePlan, LspError> {
    if workspace_edit.is_null() {
        return Ok(LspRenamePlan {
            server_name: server_name.to_string(),
            language,
            ops: Vec::new(),
            total_edits: 0,
            file_count: 0,
        });
    }

    let raw_ops = extract_workspace_edit_ops(workspace_edit, allowed_roots)?;
    if raw_ops.is_empty() {
        return Ok(LspRenamePlan {
            server_name: server_name.to_string(),
            language,
            ops: Vec::new(),
            total_edits: 0,
            file_count: 0,
        });
    }

    let mut file_states: HashMap<PathBuf, PendingEditState> = HashMap::new();
    let mut final_ops_order: Vec<PathBuf> = Vec::new();
    let mut extra_renames_deletes: Vec<LspWorkspaceFileOp> = Vec::new();
    let mut total_edits = 0usize;

    for op in raw_ops {
        match op {
            DocChangeOp::CreateFile {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                if path.exists() && !overwrite && ignore_if_exists {
                    continue;
                }
                if !file_states.contains_key(&path) {
                    final_ops_order.push(path.clone());
                }
                file_states.insert(
                    path,
                    PendingEditState {
                        original_disk_lf: None,
                        expected_rev: None,
                        current_text: String::new(),
                        edit_count: 0,
                        is_created: true,
                        overwrite,
                        is_deleted: false,
                    },
                );
            }
            DocChangeOp::TextEdits { path, edits } => {
                total_edits = total_edits.saturating_add(edits.len());
                let entry = match file_states.get_mut(&path) {
                    Some(existing) if !existing.is_deleted => existing,
                    _ => {
                        let disk = read_text_file_bounded(
                            &path,
                            MAX_EDIT_FILE_BYTES,
                            RequestedEncoding::Auto,
                            false,
                        )
                        .map_err(|err| LspError::Protocol {
                            method: "workspace_edit".into(),
                            message: format!("Cannot read {}: {err}", path.display()),
                        })?;
                        let decoded = match disk {
                            agyrs_core::encoding::BoundedTextRead::Ok(d) => d,
                            agyrs_core::encoding::BoundedTextRead::TooLarge(len) => {
                                return Err(LspError::Protocol {
                                    method: "workspace_edit".into(),
                                    message: format!(
                                        "Target file {} exceeds {} bytes ({len})",
                                        path.display(),
                                        MAX_EDIT_FILE_BYTES
                                    ),
                                });
                            }
                            agyrs_core::encoding::BoundedTextRead::NotRegularFile => {
                                return Err(LspError::Protocol {
                                    method: "workspace_edit".into(),
                                    message: format!(
                                        "Target {} is not a regular file",
                                        path.display()
                                    ),
                                });
                            }
                        };
                        let disk_lf = normalize_crlf_cow(&decoded.raw_content).into_owned();
                        let rev = content_rev(&disk_lf);
                        if !file_states.contains_key(&path) {
                            final_ops_order.push(path.clone());
                        }
                        file_states.insert(
                            path.clone(),
                            PendingEditState {
                                original_disk_lf: Some(disk_lf),
                                expected_rev: Some(rev),
                                current_text: decoded.raw_content,
                                edit_count: 0,
                                is_created: false,
                                overwrite: false,
                                is_deleted: false,
                            },
                        );
                        file_states
                            .get_mut(&path)
                            .ok_or_else(|| LspError::Protocol {
                                method: "workspace_edit".into(),
                                message: "Internal state lookup failure".into(),
                            })?
                    }
                };
                let next_text = apply_text_edits_to_string(&entry.current_text, &edits, encoding)?;
                entry.current_text = next_text;
                entry.edit_count = entry.edit_count.saturating_add(edits.len());
            }
            DocChangeOp::RenameFile {
                old_path,
                new_path,
                overwrite,
                ignore_if_exists,
            } => {
                if new_path.exists() && !overwrite && ignore_if_exists {
                    continue;
                }
                if let Some(prev) = file_states.remove(&old_path) {
                    if !file_states.contains_key(&new_path) {
                        final_ops_order.push(new_path.clone());
                    }
                    file_states.insert(new_path.clone(), prev);
                }
                extra_renames_deletes.push(LspWorkspaceFileOp::Rename {
                    path: old_path,
                    rename_to: new_path,
                });
            }
            DocChangeOp::DeleteFile { path } => {
                if let Some(prev) = file_states.get_mut(&path) {
                    prev.is_deleted = true;
                }
                extra_renames_deletes.push(LspWorkspaceFileOp::Delete { path });
            }
        }
    }

    let mut ops: Vec<LspWorkspaceFileOp> = Vec::new();
    for path in final_ops_order {
        let Some(state) = file_states.remove(&path) else {
            continue;
        };
        if state.is_deleted {
            continue;
        }
        let new_lf = normalize_crlf_cow(&state.current_text).into_owned();
        if state.is_created {
            ops.push(LspWorkspaceFileOp::Create {
                path,
                content: new_lf,
                overwrite: state.overwrite,
            });
            continue;
        }
        let Some(old_lf) = state.original_disk_lf else {
            continue;
        };
        if old_lf == new_lf {
            continue;
        }
        let Some(expected_rev) = state.expected_rev else {
            continue;
        };
        if old_lf.is_empty() {
            ops.push(LspWorkspaceFileOp::Create {
                path,
                content: new_lf,
                overwrite: true,
            });
            continue;
        }
        let rel_label = display_label(&path, allowed_roots);
        let patch = TextDiff::from_lines(old_lf.as_str(), new_lf.as_str())
            .unified_diff()
            .context_radius(3)
            .missing_newline_hint(true)
            .header(&format!("a/{rel_label}"), &format!("b/{rel_label}"))
            .to_string();
        ops.push(LspWorkspaceFileOp::Modify {
            path,
            expected_rev,
            patch,
            edit_count: state.edit_count,
        });
    }
    ops.extend(extra_renames_deletes);

    let file_count = ops.len();
    Ok(LspRenamePlan {
        server_name: server_name.to_string(),
        language,
        ops,
        total_edits,
        file_count,
    })
}

fn extract_workspace_edit_ops(
    edit: &Value,
    allowed_roots: &[PathBuf],
) -> Result<Vec<DocChangeOp>, LspError> {
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|v| v.as_array()) {
        let mut ops = Vec::with_capacity(doc_changes.len());
        for item in doc_changes {
            if let Some(kind) = item.get("kind").and_then(|k| k.as_str()) {
                match kind {
                    "create" => {
                        let uri = req_str(item, "uri", "create.uri")?;
                        let path = resolve_allowed_uri(uri, allowed_roots)?;
                        let opts = item.get("options");
                        let overwrite = opts
                            .and_then(|o| o.get("overwrite"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let ignore_if_exists = opts
                            .and_then(|o| o.get("ignoreIfExists"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        ops.push(DocChangeOp::CreateFile {
                            path,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    "rename" => {
                        let old_uri = req_str(item, "oldUri", "rename.oldUri")?;
                        let new_uri = req_str(item, "newUri", "rename.newUri")?;
                        let old_path = resolve_allowed_uri(old_uri, allowed_roots)?;
                        let new_path = resolve_allowed_uri(new_uri, allowed_roots)?;
                        let opts = item.get("options");
                        let overwrite = opts
                            .and_then(|o| o.get("overwrite"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let ignore_if_exists = opts
                            .and_then(|o| o.get("ignoreIfExists"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        ops.push(DocChangeOp::RenameFile {
                            old_path,
                            new_path,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    "delete" => {
                        let uri = req_str(item, "uri", "delete.uri")?;
                        let path = resolve_allowed_uri(uri, allowed_roots)?;
                        ops.push(DocChangeOp::DeleteFile { path });
                    }
                    other => {
                        return Err(LspError::Protocol {
                            method: "workspace_edit".into(),
                            message: format!("Unsupported resource operation kind: {other}"),
                        });
                    }
                }
                continue;
            }
            let uri = item
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(|u| u.as_str())
                .ok_or_else(|| LspError::Protocol {
                    method: "workspace_edit".into(),
                    message: "TextDocumentEdit missing textDocument.uri".into(),
                })?;
            let path = resolve_allowed_uri(uri, allowed_roots)?;
            let raw_edits = item
                .get("edits")
                .and_then(|e| e.as_array())
                .ok_or_else(|| LspError::Protocol {
                    method: "workspace_edit".into(),
                    message: "TextDocumentEdit missing edits array".into(),
                })?;
            let edits = parse_text_edits(raw_edits)?;
            if !edits.is_empty() {
                ops.push(DocChangeOp::TextEdits { path, edits });
            }
        }
        return Ok(ops);
    }

    let Some(changes) = edit.get("changes").and_then(|v| v.as_object()) else {
        return Ok(Vec::new());
    };
    let ordered: BTreeMap<&String, &Value> = changes.iter().collect();
    let mut ops = Vec::with_capacity(ordered.len());
    for (uri, edits_val) in ordered {
        let path = resolve_allowed_uri(uri, allowed_roots)?;
        let raw_edits = edits_val.as_array().ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: format!("WorkspaceEdit.changes[{uri}] is not an array"),
        })?;
        let edits = parse_text_edits(raw_edits)?;
        if !edits.is_empty() {
            ops.push(DocChangeOp::TextEdits { path, edits });
        }
    }
    Ok(ops)
}

fn parse_text_edits(items: &[Value]) -> Result<Vec<RawTextEdit>, LspError> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let range = item.get("range").ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: "TextEdit missing range".into(),
        })?;
        let start = range.get("start").ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: "TextEdit range missing start".into(),
        })?;
        let end = range.get("end").ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: "TextEdit range missing end".into(),
        })?;
        let new_text = item
            .get("newText")
            .and_then(|v| v.as_str())
            .ok_or_else(|| LspError::Protocol {
                method: "workspace_edit".into(),
                message: "TextEdit missing newText".into(),
            })?;
        out.push(RawTextEdit {
            start_line: parse_u32(start, "line")?,
            start_char: parse_u32(start, "character")?,
            end_line: parse_u32(end, "line")?,
            end_char: parse_u32(end, "character")?,
            new_text: new_text.to_string(),
        });
    }
    Ok(out)
}

fn parse_u32(obj: &Value, key: &str) -> Result<u32, LspError> {
    let raw = obj
        .get(key)
        .and_then(|v| v.as_u64())
        .ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: format!("Position missing unsigned integer field {key}"),
        })?;
    u32::try_from(raw).map_err(|_| LspError::Protocol {
        method: "workspace_edit".into(),
        message: format!("Position field {key} overflows u32: {raw}"),
    })
}

fn req_str<'a>(obj: &'a Value, key: &str, label: &str) -> Result<&'a str, LspError> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| LspError::Protocol {
            method: "workspace_edit".into(),
            message: format!("Missing string field {label}"),
        })
}

fn resolve_allowed_uri(uri: &str, allowed_roots: &[PathBuf]) -> Result<PathBuf, LspError> {
    let raw_path =
        file_uri_to_path(uri).ok_or_else(|| LspError::OutOfWorkspace(uri.to_string()))?;
    let canon = canonicalize_best_effort(&raw_path);
    if allowed_roots.iter().any(|root| {
        let canon_root = canonicalize_best_effort(root);
        rel_posix_under(&canon_root, &canon).is_some()
    }) {
        Ok(canon)
    } else {
        Err(LspError::OutOfWorkspace(canon.display().to_string()))
    }
}

fn display_label(path: &Path, allowed_roots: &[PathBuf]) -> String {
    for root in allowed_roots {
        let canon_root = canonicalize_best_effort(root);
        if let Some(rel) = rel_posix_under(&canon_root, path)
            && !rel.is_empty()
        {
            return rel;
        }
    }
    agyrs_core::paths::to_posix_path(&path.to_string_lossy())
}
