use super::{
    MAX_NOTICE_LINES, clamp_notice_line, lock_notice_queue, now_unix_ms,
    resolve_safe_hook_state_dir, write_json_atomic,
};
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, normalize_crlf_cow, normalize_requested_encoding,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, rel_posix_under, resolve_checked_path,
    short_path_hash, short_str_hash,
};
use agyrs_core::{ToolOutput, ToolRuntimeConfig, rev::content_rev};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const TTL: Duration = Duration::from_secs(30 * 60);
const READ_LIMIT: usize = 16;
const FILE_LIMIT: u64 = 512 * 1024;

#[derive(Serialize, Deserialize, PartialEq)]
struct Read {
    path: String,
    rev: String,
    encoding: String,
    timestamp: u64,
}

fn state_path(dir: &Path, root: &Path, session: &str) -> PathBuf {
    dir.join(format!(
        "reads-{}-{}.json",
        short_path_hash(root),
        short_str_hash(session)
    ))
}

fn load(file: &Path) -> Vec<Read> {
    let Ok(meta) = fs::symlink_metadata(file) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > 128 * 1024 {
        return Vec::new();
    }
    let now = now_unix_ms();
    fs::read(file)
        .ok()
        .and_then(|data| serde_json::from_slice::<Vec<Read>>(&data).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|read| now.saturating_sub(read.timestamp) <= TTL.as_millis() as u64)
        .take(READ_LIMIT)
        .collect()
}

fn record(
    dir: &Path,
    root: &Path,
    session: &str,
    encoding: &str,
    observed: Vec<(PathBuf, String)>,
) {
    let canon_root = canonicalize_best_effort(root);
    let root = canon_root.as_path();
    let file = state_path(dir, root, session);
    let timestamp = now_unix_ms();
    let Some(_guard) = lock_notice_queue(dir).ok() else {
        return;
    };
    let mut entries = load(&file);
    for (target, rev) in observed {
        let Some(path) = rel_posix_under(root, &target).filter(|path| path.len() <= 1024) else {
            continue;
        };
        entries.retain(|entry| entry.path != path);
        entries.insert(
            0,
            Read {
                path,
                rev,
                encoding: encoding.to_owned(),
                timestamp,
            },
        );
    }
    entries.truncate(READ_LIMIT);
    let _ = write_json_atomic(&file, &entries);
}

pub(crate) async fn read_slices(
    args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    session_id: Option<&str>,
    read_soft_bytes: Option<usize>,
) -> ToolOutput {
    let root = canonicalize_best_effort(cwd);
    let session = agyrs_edits::resolve_session_id(
        &root,
        args.get("session_id")
            .and_then(Value::as_str)
            .or(session_id),
    );
    let encoding = args
        .get("encoding")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .trim()
        .to_owned();
    let (output, observed) = agyrs_outline::run_read_slices_with_budget(
        args,
        &root,
        cfg,
        session.clone(),
        read_soft_bytes,
    )
    .await;
    if session != "default"
        && !observed.is_empty()
        && let Some(dir) = resolve_safe_hook_state_dir(Some(&root), None)
    {
        let _ =
            tokio::task::spawn_blocking(move || record(&dir, &root, &session, &encoding, observed))
                .await;
    }
    output
}

fn changed(root: &Path, read: &Read) -> bool {
    let Some(encoding) = normalize_requested_encoding(&read.encoding) else {
        return false;
    };
    let Ok(path) = resolve_checked_path(&read.path, root) else {
        return false;
    };
    if has_windows_ntfs_ads(&read.path)
        || rel_posix_under(root, &canonicalize_best_effort(&path)).is_none()
    {
        return false;
    }
    if let Err(error) = fs::symlink_metadata(&path) {
        return error.kind() == std::io::ErrorKind::NotFound;
    }
    match read_text_file_bounded_auto_gb_with_meta(&path, FILE_LIMIT, encoding, true) {
        Ok(BoundedTextReadWithMeta::Ok(decoded, _)) => {
            content_rev(&normalize_crlf_cow(&decoded.raw_content)) != read.rev
        }
        _ => false,
    }
}

pub(super) fn collect_changes(
    dir: &Path,
    roots: &[PathBuf],
    session: &str,
    notices: &mut Vec<String>,
) {
    let deadline = Instant::now() + Duration::from_millis(60);
    for root in roots.iter().take(4) {
        let root = canonicalize_best_effort(root);
        let file = state_path(dir, &root, session);
        let mut updates = Vec::new();
        for read in load(&file) {
            if Instant::now() >= deadline || notices.len() + updates.len() >= MAX_NOTICE_LINES {
                break;
            }
            if changed(&root, &read) {
                updates.push(read);
            }
        }
        if updates.is_empty() {
            continue;
        }
        let Some(_guard) = lock_notice_queue(dir).ok() else {
            continue;
        };
        let mut current = load(&file);
        current.retain(|read| {
            if !updates.contains(read) {
                return true;
            }
            notices.push(clamp_notice_line(&format!(
                "[agyrs] File changed since read (rev {}); re-read: {}",
                read.rev, read.path
            )));
            false
        });
        let _ = write_json_atomic(&file, &current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::{run_hook_pre_invocation_with, tests::HookSandbox};
    use serde_json::json;

    #[tokio::test]
    async fn prior_read_drift_is_bounded_scoped_and_consumed_once() {
        let sandbox = HookSandbox::new("read-drift");
        let workspace = sandbox.0.join("repo");
        let state = sandbox.0.join("state");
        let ipc = sandbox.0.join("empty-ipc");
        fs::create_dir_all(&workspace).unwrap();
        let source = "fn before() {}\n";
        let path = workspace.join("lib.rs");
        fs::write(&path, source).unwrap();
        let args = json!({"slices":[{"path":"lib.rs"}]});
        let (_, observed) = agyrs_outline::run_read_slices_scoped(
            args,
            &workspace,
            ToolRuntimeConfig::default(),
            "alpha".into(),
        )
        .await;
        record(&state, &workspace, "alpha", "auto", observed);
        let invocation = |id| {
            json!({"workspacePaths":[workspace],"conversationId":id,"invocationNum":1}).to_string()
        };
        fs::write(&path, source.replace('\n', "\r\n")).unwrap();
        assert_eq!(
            run_hook_pre_invocation_with(&invocation("alpha"), Some(&ipc), Some(&state)).await,
            "{}"
        );
        fs::write(&path, "fn after() {}\n").unwrap();
        assert_eq!(
            run_hook_pre_invocation_with(&invocation("beta"), Some(&ipc), Some(&state)).await,
            "{}"
        );
        let changed =
            run_hook_pre_invocation_with(&invocation("alpha"), Some(&ipc), Some(&state)).await;
        assert!(
            changed.contains("changed since read") && changed.contains("lib.rs"),
            "{changed}"
        );
        assert_eq!(
            run_hook_pre_invocation_with(&invocation("alpha"), Some(&ipc), Some(&state)).await,
            "{}"
        );
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 1);
    }
}
