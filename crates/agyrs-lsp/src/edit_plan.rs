use crate::position::{PositionEncoding, RawTextEdit, apply_text_edits_to_string};
use crate::types::{LspError, LspLanguage, LspRenamePlan, LspWorkspaceFileOp};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, RequestedEncoding, normalize_crlf_cow,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, has_windows_ntfs_ads,
    is_windows_reserved_device_path, is_windows_unc_path, normalize_lexical, rel_posix_under,
    to_posix_path,
};
use agyrs_core::rev::content_rev;
use serde_json::Value;
use similar::TextDiff;
use std::collections::{BTreeMap, HashMap, HashSet};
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
    renamed_from: Option<PathBuf>,
}

impl PendingEditState {
    fn from_disk(
        path: &Path,
        revisions: &HashMap<PathBuf, DocumentRevision>,
    ) -> Result<Self, PlanError> {
        let (disk_lf, rev, raw) = read_disk_state(path, revisions)?;
        Ok(Self {
            original_disk_lf: Some(disk_lf),
            expected_rev: Some(rev),
            current_text: raw,
            edit_count: 0,
            is_created: false,
            overwrite: false,
            renamed_from: None,
        })
    }
}

#[derive(Debug)]
enum DocChangeOp {
    TextEdits {
        path: PathBuf,
        version: Option<i64>,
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
        ignore_if_not_exists: bool,
    },
}

/// Converts an LSP `WorkspaceEdit` JSON payload into CAS-ready file operations bounded to `allowed_roots`.
pub(crate) struct WorkspaceEdit(Vec<DocChangeOp>);

impl WorkspaceEdit {
    pub fn parse(value: &Value, allowed_roots: &[PathBuf]) -> Result<Self, LspError> {
        extract_workspace_edit_ops(value, allowed_roots).map(Self)
    }

    pub fn is_text_only(&self) -> bool {
        self.0
            .iter()
            .all(|op| matches!(op, DocChangeOp::TextEdits { .. }))
    }

    // Resource operations may introduce a new URI; only pre-existing files
    // supply text to an edit. Read them before asking for the final ranges.
    pub fn existing_inputs(&self) -> Vec<&PathBuf> {
        let mut introduced: HashSet<&Path> = HashSet::new();
        let mut inputs = Vec::new();
        for op in &self.0 {
            match op {
                DocChangeOp::CreateFile { path, .. } => {
                    if !introduced.contains(path.as_path()) && path.is_file() {
                        inputs.push(path);
                    }
                    introduced.insert(path.as_path());
                }
                DocChangeOp::RenameFile {
                    old_path, new_path, ..
                } => {
                    if !introduced.contains(old_path.as_path()) && old_path.is_file() {
                        inputs.push(old_path);
                    }
                    if !is_windows_case_only_rename(old_path, new_path)
                        && !introduced.contains(new_path.as_path())
                        && new_path.is_file()
                    {
                        inputs.push(new_path);
                    }
                    introduced.insert(old_path.as_path());
                    introduced.insert(new_path.as_path());
                }
                DocChangeOp::TextEdits { path, .. } | DocChangeOp::DeleteFile { path, .. } => {
                    if !introduced.contains(path.as_path()) && path.is_file() {
                        inputs.push(path);
                    }
                }
            }
        }
        inputs
    }
}

pub(crate) struct DocumentRevision {
    pub version: i64,
    pub raw_rev: String,
}

// Document conflicts need operation-specific guidance at the request boundary.
// Keep the path typed until we know whether this is a rename or a quick fix.
#[derive(Debug)]
pub(crate) enum PlanError {
    Changed(PathBuf),
    Lsp(LspError),
}

impl From<LspError> for PlanError {
    fn from(error: LspError) -> Self {
        Self::Lsp(error)
    }
}

impl PlanError {
    pub(crate) fn into_lsp(self, changed: fn(&Path) -> LspError) -> LspError {
        match self {
            Self::Changed(path) => changed(&path),
            Self::Lsp(error) => error,
        }
    }
}

pub(crate) fn workspace_edit_to_plan(
    workspace_edit: WorkspaceEdit,
    encoding: PositionEncoding,
    allowed_roots: &[PathBuf],
    revisions: &HashMap<PathBuf, DocumentRevision>,
    server_name: &str,
    language: LspLanguage,
) -> Result<LspRenamePlan, PlanError> {
    let raw_ops = workspace_edit.0;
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
    let mut total_edits = 0usize;
    // Resource operations are ordered. A vacated source may still exist on disk until commit.
    let mut vacated = HashSet::new();
    let mut deletes = BTreeMap::new();

    for op in raw_ops {
        match op {
            DocChangeOp::CreateFile {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                let exists =
                    file_states.contains_key(&path) || (!vacated.contains(&path) && path.exists());
                if exists && !overwrite {
                    if ignore_if_exists {
                        continue;
                    }
                    return Err(LspError::CannotRename(format!(
                        "Create target already exists: {}",
                        path.display()
                    ))
                    .into());
                }
                if exists {
                    let prior = match file_states.remove(&path) {
                        Some(state) => state,
                        None => PendingEditState::from_disk(&path, revisions)?,
                    };
                    if let Some(rev) = prior.expected_rev {
                        deletes.insert(prior.renamed_from.unwrap_or_else(|| path.clone()), rev);
                    }
                }
                vacated.remove(&path);
                final_ops_order.retain(|prior| prior != &path);
                final_ops_order.push(path.clone());
                file_states.insert(
                    path,
                    PendingEditState {
                        original_disk_lf: None,
                        expected_rev: None,
                        current_text: String::new(),
                        edit_count: 0,
                        is_created: true,
                        overwrite,
                        renamed_from: None,
                    },
                );
            }
            DocChangeOp::TextEdits {
                path,
                version,
                edits,
            } => {
                total_edits = total_edits.saturating_add(edits.len());
                let entry = match file_states.get_mut(&path) {
                    Some(existing) => existing,
                    None => {
                        if vacated.contains(&path) {
                            return Err(PlanError::Changed(path));
                        }
                        let state = PendingEditState::from_disk(&path, revisions)?;
                        if !file_states.contains_key(&path) {
                            final_ops_order.push(path.clone());
                        }
                        file_states.insert(path.clone(), state);
                        file_states
                            .get_mut(&path)
                            .ok_or_else(|| LspError::Protocol {
                                method: "workspace_edit".into(),
                                message: "Internal state lookup failure".into(),
                            })?
                    }
                };
                if let Some(version) = version {
                    let original_path = entry.renamed_from.as_ref().unwrap_or(&path);
                    if !lookup_revision(revisions, original_path)
                        .is_some_and(|doc| doc.version == version)
                    {
                        return Err(PlanError::Changed(original_path.to_owned()));
                    }
                }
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
                let case_only_rename = is_windows_case_only_rename(&old_path, &new_path);
                if old_path == new_path {
                    continue;
                }
                if vacated.contains(&old_path) {
                    return Err(PlanError::Changed(old_path));
                }
                let dest_exists = !case_only_rename
                    && (file_states.contains_key(&new_path)
                        || (!vacated.contains(&new_path) && new_path.exists()));
                if dest_exists {
                    if !overwrite {
                        if ignore_if_exists {
                            continue;
                        }
                        return Err(LspError::CannotRename(format!(
                            "Rename target already exists: {}",
                            new_path.display()
                        ))
                        .into());
                    }
                    let dest = match file_states.remove(&new_path) {
                        Some(state) => state,
                        None => PendingEditState::from_disk(&new_path, revisions)?,
                    };
                    if let Some(rev) = dest.expected_rev {
                        deletes.insert(dest.renamed_from.unwrap_or_else(|| new_path.clone()), rev);
                    }
                }
                let mut state = match file_states.remove(&old_path) {
                    Some(prev) => prev,
                    None => PendingEditState::from_disk(&old_path, revisions)?,
                };
                final_ops_order.retain(|path| path != &old_path && path != &new_path);
                vacated.insert(old_path.clone());
                vacated.remove(&new_path);
                if state.renamed_from.is_none() {
                    state.renamed_from = Some(old_path);
                }
                state.overwrite = overwrite;
                final_ops_order.push(new_path.clone());
                file_states.insert(new_path, state);
            }
            DocChangeOp::DeleteFile {
                path,
                ignore_if_not_exists,
            } => {
                if ignore_if_not_exists
                    && (vacated.contains(&path)
                        || (!file_states.contains_key(&path)
                            && path.try_exists().is_ok_and(|exists| !exists)))
                {
                    continue;
                }
                if !vacated.insert(path.clone()) {
                    return Err(PlanError::Changed(path));
                }
                final_ops_order.retain(|prior| prior != &path);
                let prev = match file_states.remove(&path) {
                    Some(state) => state,
                    None => PendingEditState::from_disk(&path, revisions)?,
                };
                if let Some(rev) = prev.expected_rev {
                    deletes.insert(prev.renamed_from.unwrap_or(path), rev);
                }
            }
        }
    }

    let mut ops: Vec<LspWorkspaceFileOp> = Vec::new();
    for path in final_ops_order {
        let Some(state) = file_states.remove(&path) else {
            continue;
        };
        let new_lf = normalize_crlf_cow(&state.current_text).into_owned();
        if state.is_created {
            let expected_rev = deletes.remove(&path);
            ops.push(LspWorkspaceFileOp::Create {
                path,
                content: new_lf,
                overwrite: expected_rev.is_some() || state.overwrite,
                expected_rev,
            });
            continue;
        }
        if let Some(orig_path) = state.renamed_from.filter(|p| p != &path) {
            let Some(old_lf) = state.original_disk_lf else {
                ops.push(LspWorkspaceFileOp::Rename {
                    path: orig_path,
                    rename_to: path,
                    overwrite: state.overwrite,
                    expected_rev: state.expected_rev,
                    patch: None,
                });
                continue;
            };
            if old_lf == new_lf {
                ops.push(LspWorkspaceFileOp::Rename {
                    path: orig_path,
                    rename_to: path,
                    overwrite: state.overwrite,
                    expected_rev: state.expected_rev,
                    patch: None,
                });
            } else if old_lf.is_empty() {
                ops.push(LspWorkspaceFileOp::Delete {
                    path: orig_path,
                    expected_rev: state.expected_rev,
                });
                ops.push(LspWorkspaceFileOp::Create {
                    path,
                    content: new_lf,
                    overwrite: state.overwrite,
                    expected_rev: None,
                });
            } else {
                let Some(expected_rev) = state.expected_rev else {
                    continue;
                };
                let rel_label = display_label(&orig_path, allowed_roots);
                let patch = TextDiff::from_lines(old_lf.as_str(), new_lf.as_str())
                    .unified_diff()
                    .context_radius(3)
                    .missing_newline_hint(true)
                    .header(&format!("a/{rel_label}"), &format!("b/{rel_label}"))
                    .to_string();
                ops.push(LspWorkspaceFileOp::Rename {
                    path: orig_path,
                    rename_to: path,
                    overwrite: state.overwrite,
                    expected_rev: Some(expected_rev),
                    patch: Some(patch),
                });
            }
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
                expected_rev: Some(expected_rev),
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

    ops.splice(
        0..0,
        deletes
            .into_iter()
            .map(|(path, rev)| LspWorkspaceFileOp::Delete {
                path,
                expected_rev: Some(rev),
            }),
    );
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
        let mut tracked_paths: HashMap<String, PathBuf> = HashMap::new();
        for item in doc_changes {
            if let Some(kind) = item.get("kind").and_then(|k| k.as_str()) {
                match kind {
                    "create" => {
                        let uri = req_str(item, "uri", "create.uri")?;
                        let path = resolve_tracked_uri(uri, allowed_roots, &tracked_paths)?;
                        let opts = item.get("options");
                        let overwrite = opts
                            .and_then(|o| o.get("overwrite"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let ignore_if_exists = opts
                            .and_then(|o| o.get("ignoreIfExists"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        tracked_paths.insert(path_case_key(&path), path.clone());
                        ops.push(DocChangeOp::CreateFile {
                            path,
                            overwrite,
                            ignore_if_exists,
                        });
                    }
                    "rename" => {
                        let old_uri = req_str(item, "oldUri", "rename.oldUri")?;
                        let new_uri = req_str(item, "newUri", "rename.newUri")?;
                        let old_path = resolve_tracked_uri(old_uri, allowed_roots, &tracked_paths)?;
                        let new_path =
                            resolve_allowed_rename_target_uri(&old_path, new_uri, allowed_roots)?;
                        let new_path = if !is_windows_case_only_rename(&old_path, &new_path) {
                            tracked_paths
                                .get(&path_case_key(&new_path))
                                .cloned()
                                .unwrap_or(new_path)
                        } else {
                            new_path
                        };
                        tracked_paths.insert(path_case_key(&old_path), old_path.clone());
                        tracked_paths.insert(path_case_key(&new_path), new_path.clone());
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
                        let path = resolve_tracked_uri(uri, allowed_roots, &tracked_paths)?;
                        tracked_paths.insert(path_case_key(&path), path.clone());
                        let ignore_if_not_exists = item
                            .pointer("/options/ignoreIfNotExists")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        ops.push(DocChangeOp::DeleteFile {
                            path,
                            ignore_if_not_exists,
                        });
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
            let path = resolve_tracked_uri(uri, allowed_roots, &tracked_paths)?;
            let raw_edits = item
                .get("edits")
                .and_then(|e| e.as_array())
                .ok_or_else(|| LspError::Protocol {
                    method: "workspace_edit".into(),
                    message: "TextDocumentEdit missing edits array".into(),
                })?;
            let edits = parse_text_edits(raw_edits)?;
            if !edits.is_empty() {
                let version = item["textDocument"]["version"].as_i64();
                ops.push(DocChangeOp::TextEdits {
                    path,
                    version,
                    edits,
                });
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
            ops.push(DocChangeOp::TextEdits {
                path,
                version: None,
                edits,
            });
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

fn is_windows_case_only_rename(old_path: &Path, new_path: &Path) -> bool {
    old_path.as_os_str() != new_path.as_os_str()
        && old_path
            .to_string_lossy()
            .eq_ignore_ascii_case(&new_path.to_string_lossy())
}

fn path_case_key(path: &Path) -> String {
    to_posix_path(&path.to_string_lossy()).to_ascii_lowercase()
}

fn preserve_windows_case_path(raw: &Path) -> PathBuf {
    match (raw.parent(), raw.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            let mut resolved = canonicalize_best_effort(parent);
            resolved.push(name);
            resolved
        }
        _ => normalize_lexical(raw),
    }
}

fn resolve_allowed_uri_raw(
    uri: &str,
    allowed_roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf), LspError> {
    let raw_path =
        file_uri_to_path(uri).ok_or_else(|| LspError::OutOfWorkspace(uri.to_string()))?;
    let display = raw_path.to_string_lossy();
    if is_windows_reserved_device_path(&display)
        || has_windows_ntfs_ads(&display)
        || (is_windows_unc_path(&display)
            && !allowed_roots
                .iter()
                .any(|root| rel_posix_under(root, &raw_path).is_some()))
    {
        return Err(LspError::OutOfWorkspace(display.into_owned()));
    }
    let canon = canonicalize_best_effort(&raw_path);
    if allowed_roots.iter().any(|root| {
        let canon_root = canonicalize_best_effort(root);
        rel_posix_under(&canon_root, &canon).is_some()
    }) {
        Ok((raw_path, canon))
    } else {
        Err(LspError::OutOfWorkspace(canon.display().to_string()))
    }
}

fn resolve_allowed_uri(uri: &str, allowed_roots: &[PathBuf]) -> Result<PathBuf, LspError> {
    resolve_allowed_uri_raw(uri, allowed_roots).map(|(_, canon)| canon)
}

fn resolve_tracked_uri(
    uri: &str,
    allowed_roots: &[PathBuf],
    tracked_paths: &HashMap<String, PathBuf>,
) -> Result<PathBuf, LspError> {
    let (_, canon) = resolve_allowed_uri_raw(uri, allowed_roots)?;
    let key = path_case_key(&canon);
    if let Some(renamed_path) = tracked_paths.get(&key) {
        return Ok(renamed_path.clone());
    }
    Ok(canon)
}

fn resolve_allowed_rename_target_uri(
    old_path: &Path,
    new_uri: &str,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf, LspError> {
    let (raw_new, canon_new) = resolve_allowed_uri_raw(new_uri, allowed_roots)?;
    let preserved = preserve_windows_case_path(&raw_new);
    if is_windows_case_only_rename(old_path, &preserved) {
        return Ok(preserved);
    }
    Ok(canon_new)
}

fn lookup_revision<'a>(
    revisions: &'a HashMap<PathBuf, DocumentRevision>,
    path: &Path,
) -> Option<&'a DocumentRevision> {
    revisions.get(path).or_else(|| {
        let target = path_case_key(path);
        revisions
            .iter()
            .find(|(k, _)| path_case_key(k) == target)
            .map(|(_, v)| v)
    })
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
    to_posix_path(&path.to_string_lossy())
}

fn read_disk_state(
    path: &Path,
    revisions: &HashMap<PathBuf, DocumentRevision>,
) -> Result<(String, String, String), PlanError> {
    let disk = read_text_file_bounded_auto_gb_with_meta(
        path,
        MAX_EDIT_FILE_BYTES,
        RequestedEncoding::Auto,
        false,
    )
    .map_err(|err| LspError::Protocol {
        method: "workspace_edit".into(),
        message: format!("Cannot read {}: {err}", path.display()),
    })?;
    let decoded = match disk {
        BoundedTextReadWithMeta::Ok(d, _) => d,
        BoundedTextReadWithMeta::TooLarge(len) => {
            return Err(LspError::Protocol {
                method: "workspace_edit".into(),
                message: format!(
                    "Target file {} exceeds {} bytes ({len})",
                    path.display(),
                    MAX_EDIT_FILE_BYTES
                ),
            }
            .into());
        }
        BoundedTextReadWithMeta::NotRegularFile => {
            return Err(LspError::Protocol {
                method: "workspace_edit".into(),
                message: format!("Target {} is not a regular file", path.display()),
            }
            .into());
        }
    };
    if !lookup_revision(revisions, path)
        .is_some_and(|doc| doc.raw_rev == content_rev(&decoded.raw_content))
    {
        return Err(PlanError::Changed(path.to_owned()));
    }
    let disk_lf = normalize_crlf_cow(&decoded.raw_content).into_owned();
    let rev = content_rev(&disk_lf);
    Ok((disk_lf, rev, decoded.raw_content))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::path_to_file_uri;
    use serde_json::json;

    #[test]
    fn rename_file_and_text_edit_merge_into_single_cas_rename_op() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-edit-plan-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let old_p = canonicalize_best_effort(&dir.join("old_mod.rs"));
        let new_p = dir.join("new_mod.rs");
        std::fs::write(&old_p, "pub fn old_name() {}\n").expect("seed old");
        let old_uri = path_to_file_uri(&old_p).expect("old uri");
        let new_uri = path_to_file_uri(&new_p).expect("new uri");

        let edit = json!({
            "documentChanges": [
                {
                    "kind": "rename",
                    "oldUri": old_uri,
                    "newUri": new_uri,
                    "options": { "overwrite": true }
                },
                {
                    "textDocument": { "uri": new_uri, "version": 1 },
                    "edits": [{
                        "range": { "start": { "line": 0, "character": 7 }, "end": { "line": 0, "character": 15 } },
                        "newText": "new_name"
                    }]
                }
            ]
        });
        let plan = workspace_edit_to_plan(
            WorkspaceEdit::parse(&edit, std::slice::from_ref(&dir)).unwrap(),
            PositionEncoding::Utf16,
            std::slice::from_ref(&dir),
            &HashMap::from([(
                old_p.clone(),
                DocumentRevision {
                    version: 1,
                    raw_rev: content_rev("pub fn old_name() {}\n"),
                },
            )]),
            "mock",
            LspLanguage::Rust,
        )
        .expect("merge plan");
        assert_eq!(
            plan.ops.len(),
            1,
            "must merge rename + edit into 1 op: {plan:?}"
        );
        match &plan.ops[0] {
            LspWorkspaceFileOp::Rename {
                path,
                rename_to,
                overwrite,
                expected_rev,
                patch,
            } => {
                assert_eq!(path, &old_p);
                assert_eq!(rename_to, &canonicalize_best_effort(&new_p));
                assert!(*overwrite);
                assert!(expected_rev.is_some());
                assert!(
                    patch
                        .as_deref()
                        .is_some_and(|p| p.contains("+pub fn new_name"))
                );
            }
            other => panic!("expected merged Rename op, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overwrite_permission_stays_with_its_destination() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-rename-destination-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("workspace");
        let roots = std::slice::from_ref(&dir);
        let path = canonicalize_best_effort(&dir).join("A.rs");
        std::fs::write(&path, "existing").expect("seed");
        let a = path_to_file_uri(&path).unwrap();
        let b = path_to_file_uri(&dir.join("B.rs")).unwrap();
        let c = path_to_file_uri(&dir.join("C.rs")).unwrap();
        let revisions = HashMap::from([(
            path,
            DocumentRevision {
                version: 1,
                raw_rev: content_rev("existing"),
            },
        )]);
        for create in [true, false] {
            let first = if create {
                json!({"kind":"create","uri":b,"options":{"overwrite":true}})
            } else {
                json!({"kind":"rename","oldUri":a,"newUri":b,"options":{"overwrite":true}})
            };
            let last = json!({"kind":"rename","oldUri":b,"newUri":c,"options":{"overwrite":false}});
            let edit = json!({"documentChanges":[first,last]});
            let plan = workspace_edit_to_plan(
                WorkspaceEdit::parse(&edit, roots).unwrap(),
                PositionEncoding::Utf16,
                roots,
                &revisions,
                "test",
                LspLanguage::Rust,
            )
            .unwrap();
            assert!(matches!(
                &plan.ops[..],
                [LspWorkspaceFileOp::Rename {
                    overwrite: false,
                    ..
                } | LspWorkspaceFileOp::Create {
                    overwrite: false,
                    ..
                }]
            ));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn batch_paths_retain_created_spelling_for_case_insensitive_edits() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-lsp-virtual-case-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let roots = std::slice::from_ref(&dir);
        let uri = path_to_file_uri(&dir.join("Fresh.rs")).unwrap();
        let lower = path_to_file_uri(&dir.join("fresh.rs")).unwrap();
        let edit = json!({"documentChanges":[
            {"kind":"delete","uri":uri,"options":{"ignoreIfNotExists":true}},
            {"kind":"create","uri":uri},
            {"textDocument":{"uri":lower,"version":null},"edits":[{
             "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}, "newText":"new"}]}]});
        let plan = workspace_edit_to_plan(
            WorkspaceEdit::parse(&edit, roots).unwrap(),
            PositionEncoding::Utf16,
            roots,
            &HashMap::new(),
            "test",
            LspLanguage::Rust,
        )
        .unwrap();
        assert!(
            matches!(&plan.ops[..], [LspWorkspaceFileOp::Create { path, content, .. }] if path.ends_with("Fresh.rs") && content == "new")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_file_edit_retains_expected_rev_for_cas_overwrite() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-edit-plan-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let empty_p = canonicalize_best_effort(&dir.join("empty.rs"));
        std::fs::write(&empty_p, "").expect("seed empty");
        let uri = path_to_file_uri(&empty_p).expect("uri");
        let edit = json!({
            "changes": {
                uri: [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                    "newText": "pub fn filled() {}\n"
                }]
            }
        });
        let plan = workspace_edit_to_plan(
            WorkspaceEdit::parse(&edit, std::slice::from_ref(&dir)).unwrap(),
            PositionEncoding::Utf16,
            std::slice::from_ref(&dir),
            &HashMap::from([(
                empty_p,
                DocumentRevision {
                    version: 1,
                    raw_rev: content_rev(""),
                },
            )]),
            "mock",
            LspLanguage::Rust,
        )
        .expect("empty plan");
        assert_eq!(plan.ops.len(), 1);
        match &plan.ops[0] {
            LspWorkspaceFileOp::Create {
                overwrite,
                expected_rev,
                content,
                ..
            } => {
                assert!(*overwrite);
                assert_eq!(expected_rev.as_deref(), Some(content_rev("").as_str()));
                assert!(content.contains("filled"));
            }
            other => panic!("expected CAS Create op for empty file, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_step_document_changes_handles_create_rename_edit_and_delete() {
        let dir =
            std::env::temp_dir().join(format!("agyrs-edit-plan-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let move_src = canonicalize_best_effort(&dir.join("move_src.rs"));
        let move_dst = dir.join("move_dst.rs");
        let obsolete = canonicalize_best_effort(&dir.join("obsolete.rs"));
        let created = dir.join("created.rs");
        let transient = dir.join("transient.rs");
        std::fs::write(&move_src, "pub fn old_api() {}\n").expect("seed move_src");
        std::fs::write(&obsolete, "pub fn dead() {}\n").expect("seed obsolete");

        let edit = json!({
            "documentChanges": [
                { "kind": "create", "uri": path_to_file_uri(&created).expect("created uri"), "options": { "overwrite": true } },
                {
                    "textDocument": { "uri": path_to_file_uri(&created).expect("created uri"), "version": null },
                    "edits": [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                        "newText": "pub fn created_api() {}\n"
                    }]
                },
                {
                    "kind": "rename",
                    "oldUri": path_to_file_uri(&move_src).expect("move_src uri"),
                    "newUri": path_to_file_uri(&move_dst).expect("move_dst uri"),
                    "options": { "overwrite": false }
                },
                {
                    "textDocument": { "uri": path_to_file_uri(&move_dst).expect("move_dst uri"), "version": 2 },
                    "edits": [{
                        "range": { "start": { "line": 0, "character": 7 }, "end": { "line": 0, "character": 14 } },
                        "newText": "new_api"
                    }]
                },
                { "kind": "delete", "uri": path_to_file_uri(&obsolete).expect("obsolete uri") },
                { "kind": "create", "uri": path_to_file_uri(&transient).expect("transient uri") },
                { "kind": "delete", "uri": path_to_file_uri(&transient).expect("transient uri") }
            ]
        });

        let revisions = HashMap::from([
            (
                move_src.clone(),
                DocumentRevision {
                    version: 2,
                    raw_rev: content_rev("pub fn old_api() {}\n"),
                },
            ),
            (
                obsolete.clone(),
                DocumentRevision {
                    version: 1,
                    raw_rev: content_rev("pub fn dead() {}\n"),
                },
            ),
        ]);
        let parsed = WorkspaceEdit::parse(&edit, std::slice::from_ref(&dir)).expect("parse multi");
        let plan = workspace_edit_to_plan(
            parsed,
            PositionEncoding::Utf16,
            std::slice::from_ref(&dir),
            &revisions,
            "mock",
            LspLanguage::Rust,
        )
        .expect("multi-step plan");

        assert_eq!(
            plan.ops.len(),
            3,
            "transient create+delete should cancel out: {plan:?}"
        );
        assert!(plan.ops.iter().any(|op| matches!(
            op,
            LspWorkspaceFileOp::Create { path, content, overwrite: true, .. }
            if path.ends_with("created.rs") && content == "pub fn created_api() {}\n"
        )));
        assert!(plan.ops.iter().any(|op| matches!(
            op,
            LspWorkspaceFileOp::Rename { path, rename_to, patch, .. }
            if path == &move_src
                && rename_to.ends_with("move_dst.rs")
                && patch.as_deref().is_some_and(|p| p.contains("+pub fn new_api() {}"))
        )));
        assert!(plan.ops.iter().any(|op| matches!(
            op,
            LspWorkspaceFileOp::Delete { path, expected_rev: Some(_) }
            if path == &obsolete
        )));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_case_only_rename_preserves_target_case_and_merges_edits() {
        let dir = std::env::temp_dir().join(format!("agyrs-edit-plan-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let canon_dir = canonicalize_best_effort(&dir);
        let old_p = canon_dir.join("Foo.ts");
        let new_p = canon_dir.join("foo.ts");
        std::fs::write(&old_p, "export const Foo = 1;\n").expect("seed Foo.ts");

        let old_uri = path_to_file_uri(&old_p).expect("old uri");
        let new_uri = path_to_file_uri(&new_p).expect("new uri");
        let edit = json!({
            "documentChanges": [
                {
                    "kind": "rename",
                    "oldUri": old_uri,
                    "newUri": new_uri,
                    "options": { "ignoreIfExists": true }
                },
                {
                    "textDocument": { "uri": new_uri, "version": 1 },
                    "edits": [{
                        "range": { "start": { "line": 0, "character": 13 }, "end": { "line": 0, "character": 16 } },
                        "newText": "foo"
                    }]
                }
            ]
        });

        let parsed =
            WorkspaceEdit::parse(&edit, std::slice::from_ref(&canon_dir)).expect("parse case edit");
        assert_eq!(
            parsed.existing_inputs().len(),
            1,
            "case-only rename target must not be treated as a separate pre-existing input"
        );
        let plan = workspace_edit_to_plan(
            parsed,
            PositionEncoding::Utf16,
            std::slice::from_ref(&canon_dir),
            &HashMap::from([(
                old_p,
                DocumentRevision {
                    version: 1,
                    raw_rev: content_rev("export const Foo = 1;\n"),
                },
            )]),
            "mock",
            LspLanguage::TypeScript,
        )
        .expect("case-only rename plan");

        assert_eq!(
            plan.ops.len(),
            1,
            "expected single merged Rename op: {plan:?}"
        );
        match &plan.ops[0] {
            LspWorkspaceFileOp::Rename {
                path,
                rename_to,
                patch,
                ..
            } => {
                assert_eq!(path.file_name().and_then(|n| n.to_str()), Some("Foo.ts"));
                assert_eq!(
                    rename_to.file_name().and_then(|n| n.to_str()),
                    Some("foo.ts")
                );
                assert!(
                    patch
                        .as_deref()
                        .is_some_and(|p| p.contains("+export const foo = 1;")),
                    "expected merged patch in case-only rename: {patch:?}"
                );
            }
            other => panic!("expected Rename op, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    use crate::position::{apply_text_edits_to_string, byte_col_to_lsp_col};
    use proptest::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn lite_cfg() -> ProptestConfig {
        ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn arb_line_piece() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just("fn "),
                Just("val"),
                Just("中"),
                Just("文"),
                Just("🦀"),
                Just(" "),
                Just("123"),
            ],
            0..8,
        )
        .prop_map(|parts| parts.concat())
    }

    fn arb_file_lines() -> impl Strategy<Value = (String, Vec<String>)> {
        (
            proptest::collection::vec(arb_line_piece(), 1..5),
            any::<bool>(),
        )
            .prop_map(|(lines, use_crlf)| {
                let sep = if use_crlf { "\r\n" } else { "\n" };
                let text = lines.join(sep);
                (text, lines)
            })
    }

    proptest! {
        #![proptest_config(lite_cfg())]

        #[test]
        fn prop_recreate_vacated_file_uses_batch_state(rename in any::<bool>(), new_text in arb_line_piece()) {
            let dir = std::env::temp_dir().join(format!("agyrs-recreate-{}-{}", std::process::id(), PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).expect("workspace");
            let source = canonicalize_best_effort(&dir).join("old.rs");
            std::fs::write(&source, "original").expect("source");
            let uri = path_to_file_uri(&source).expect("source uri");
            let moved = source.with_file_name("moved.rs");
            let vacate = if rename {
                json!({"kind":"rename","oldUri":uri,"newUri":path_to_file_uri(&moved)})
            } else {
                json!({"kind":"delete","uri":uri})
            };
            let edit = json!({"documentChanges":[
                {"textDocument":{"uri":uri,"version":1},"edits":[{
                    "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},
                    "newText":"edited "
                }]}, vacate,
                {"kind":"create","uri":uri,"options":{"ignoreIfExists":true}},
                {"textDocument":{"uri":uri,"version":null},"edits":[{
                    "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}},
                    "newText":new_text
                }]}]});
            let roots = std::slice::from_ref(&dir);
            let parsed = WorkspaceEdit::parse(&edit, roots).expect("parse");
            let revision = content_rev("original");
            let revisions = HashMap::from([(source.clone(), DocumentRevision { version: 1, raw_rev: revision.clone() })]);
            let plan = workspace_edit_to_plan(parsed, PositionEncoding::Utf16, roots, &revisions, "test", LspLanguage::Rust).expect("plan");
            std::fs::remove_dir_all(&dir).expect("cleanup");
            let recreated = plan.ops.iter().any(|op| matches!(op, LspWorkspaceFileOp::Create { path, content, expected_rev, .. }
                if path == &source && content == &new_text && expected_rev.as_ref() == (!rename).then_some(&revision)));
            prop_assert!(recreated);
            if rename {
                let moved_original = matches!(&plan.ops[..], [LspWorkspaceFileOp::Rename {path, rename_to, expected_rev, patch: Some(patch), ..}, LspWorkspaceFileOp::Create {..}]
                    if path == &source && rename_to == &moved && expected_rev.as_ref() == Some(&revision) && patch.contains("edited original"));
                prop_assert!(moved_original);
            }
        }

        #[test]
        fn prop_workspace_edit_plan_tracks_cas_rev_and_noop_detection(
            (original, lines) in arb_file_lines(),
            line_idx_seed in 0usize..10,
            start_seed in 0usize..20,
            end_seed in 0usize..20,
            replacement in arb_line_piece(),
            use_utf8 in any::<bool>(),
        ) {
            let enc = if use_utf8 { PositionEncoding::Utf8 } else { PositionEncoding::Utf16 };
            let line_idx = line_idx_seed % lines.len();
            let target_line = &lines[line_idx];
            let mut boundaries: Vec<usize> = target_line
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(target_line.len()))
                .collect();
            boundaries.dedup();
            let a = boundaries[start_seed % boundaries.len()];
            let b = boundaries[end_seed % boundaries.len()];
            let (start_b, end_b) = if a <= b { (a, b) } else { (b, a) };

            let start_char = byte_col_to_lsp_col(target_line, start_b, enc);
            let end_char = byte_col_to_lsp_col(target_line, end_b, enc);

            let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "agyrs-lsp-prop-{}-{}",
                std::process::id(),
                seq
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let file_path = canonicalize_best_effort(&dir.join("target.rs"));
            std::fs::write(&file_path, &original).expect("seed target");

            let uri = path_to_file_uri(&file_path).expect("file uri");
            let raw_edit = json!({
                "changes": {
                    uri: [{
                        "range": {
                            "start": { "line": line_idx, "character": start_char },
                            "end": { "line": line_idx, "character": end_char }
                        },
                        "newText": replacement
                    }]
                }
            });

            let expected_new_raw = apply_text_edits_to_string(
                &original,
                &[RawTextEdit {
                    start_line: line_idx as u32,
                    start_char,
                    end_line: line_idx as u32,
                    end_char,
                    new_text: replacement,
                }],
                enc,
            )
            .expect("apply edit locally");

            let old_lf = normalize_crlf_cow(&original).into_owned();
            let new_lf = normalize_crlf_cow(&expected_new_raw).into_owned();
            let expected_disk_rev = content_rev(&old_lf);
            let raw_rev = content_rev(&original);

            let parsed = WorkspaceEdit::parse(&raw_edit, std::slice::from_ref(&dir))
                .expect("parse in-root edit");
            let plan = workspace_edit_to_plan(
                parsed,
                enc,
                std::slice::from_ref(&dir),
                &HashMap::from([(
                    file_path.clone(),
                    DocumentRevision {
                        version: 1,
                        raw_rev,
                    },
                )]),
                "mock",
                LspLanguage::Rust,
            )
            .expect("plan conversion");

            if old_lf == new_lf {
                prop_assert!(plan.ops.is_empty());
            } else {
                prop_assert_eq!(plan.ops.len(), 1);
                match &plan.ops[0] {
                    LspWorkspaceFileOp::Modify {
                        path,
                        expected_rev,
                        patch,
                        edit_count,
                    } => {
                        prop_assert!(!old_lf.is_empty());
                        prop_assert_eq!(path, &file_path);
                        prop_assert_eq!(expected_rev, &expected_disk_rev);
                        prop_assert_eq!(*edit_count, 1);
                        prop_assert!(!patch.is_empty());
                    }
                    LspWorkspaceFileOp::Create {
                        path,
                        content,
                        overwrite,
                        expected_rev,
                    } => {
                        prop_assert!(old_lf.is_empty());
                        prop_assert_eq!(path, &file_path);
                        prop_assert_eq!(content, &new_lf);
                        prop_assert!(*overwrite);
                        prop_assert_eq!(expected_rev.as_deref(), Some(expected_disk_rev.as_str()));
                    }
                    other => prop_assert!(false, "unexpected op: {other:?}"),
                }
            }

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn prop_workspace_edit_rejects_outside_allowed_roots(
            sub in "[a-z][a-z0-9_]{0,12}",
            file_stem in "[a-z][a-z0-9_]{0,12}",
        ) {
            let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "agyrs-lsp-bounds-{}-{}",
                std::process::id(),
                seq
            ));
            let allowed = base.join("inside");
            let outside = base.join("outside").join(sub).join(format!("{file_stem}.rs"));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&allowed).expect("mkdir allowed");
            let allowed_canon = canonicalize_best_effort(&allowed);

            let outside_uri = path_to_file_uri(&outside).expect("outside uri");
            let edit = json!({
                "changes": {
                    outside_uri: [{
                        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                        "newText": "// escape\n"
                    }]
                }
            });

            prop_assert!(WorkspaceEdit::parse(&edit, std::slice::from_ref(&allowed_canon)).is_err());
            let _ = std::fs::remove_dir_all(&base);
        }
    }
}
