use super::{
    MAX_NOTICE_LINES, clamp_notice_line, lock_notice_queue, now_unix_ms,
    resolve_safe_hook_state_dir, scoped_notice_hash, write_json_atomic,
};
use crate::protocol::ToolCallOverrides;
use agyrs_core::encoding::{
    BoundedTextReadWithMeta, normalize_crlf_cow, normalize_requested_encoding,
    read_text_file_bounded_auto_gb_with_meta,
};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, rel_posix_under, resolve_checked_path,
    short_path_hash, short_str_hash,
};
use agyrs_core::{ToolOutput, ToolRuntimeConfig, rev::content_rev};
use agyrs_edits::ReadJournal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const TTL: Duration = Duration::from_secs(30 * 60);
const READ_LIMIT: usize = 16;
const FILE_LIMIT: u64 = 512 * 1024;

struct CheckBudget {
    deadline: Instant,
    per_journal: Duration,
}

impl CheckBudget {
    fn starting_at(start: Instant) -> Self {
        Self {
            deadline: start + Duration::from_millis(180),
            per_journal: Duration::from_millis(60),
        }
    }

    fn journal_deadline(&self, now: Instant) -> Instant {
        // Keep time for disk comparisons even when several journals are slow or damaged.
        const DISK_RESERVE: Duration = Duration::from_millis(40);
        let remaining = self.deadline.saturating_duration_since(now);
        now + self.per_journal.min(remaining.saturating_sub(DISK_RESERVE))
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Read {
    path: String,
    rev: String,
    encoding: String,
    timestamp: u64,
    // A legacy watch still detects drift, but has no proof of transaction order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    journal_anchor: Option<u64>,
    // A local apply from a subdirectory owns a different journal than a host
    // edit, even though both are observed by the same workspace hook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd_journal: Option<Subdirectory>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Subdirectory {
    path: String,
    anchor: u64,
}

impl Subdirectory {
    fn journal(&self, root: &Path, session: &str, deadline: Instant) -> Option<ReadJournal> {
        if self.path.is_empty() || has_windows_ntfs_ads(&self.path) || Instant::now() >= deadline {
            return None;
        }
        let canon_root = canonicalize_best_effort(root);
        let cwd = canonicalize_best_effort(&resolve_checked_path(&self.path, &canon_root).ok()?);
        if rel_posix_under(&canon_root, &cwd)? != self.path {
            return None;
        }
        ReadJournal::since(&cwd, session, self.anchor, deadline)
    }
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
    cwd: &Path,
    session: &str,
    encoding: &str,
    observed: Vec<(PathBuf, String)>,
) {
    let canon_root = canonicalize_best_effort(root);
    let root = canon_root.as_path();
    let file = state_path(dir, root, session);
    let timestamp = now_unix_ms();
    let journal_anchor = ReadJournal::anchor(root, session);
    let cwd_journal = rel_posix_under(root, cwd)
        .filter(|path| !path.is_empty() && path.len() <= 1024)
        .and_then(|path| {
            Some(Subdirectory {
                path,
                anchor: ReadJournal::anchor(cwd, session)?,
            })
        });
    let Some(_guard) = lock_notice_queue(dir, &scoped_notice_hash(root, Some(session))).ok() else {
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
                journal_anchor,
                cwd_journal: cwd_journal.clone(),
            },
        );
    }
    entries.truncate(READ_LIMIT);
    let _ = write_json_atomic(&file, &entries);
}

// The reader expands a soft page to the host limit if that finishes the file.
// Only shrink an unbounded MCP source read. Explicit selectors, replay cursors,
// requested budgets and the CLI retain their normal page size.
fn first_source_page(args: &Value, call: &ToolCallOverrides) -> Option<usize> {
    const FIRST_PAGE_BYTES: usize = 4 * 1024;
    // Expanded reads can still return an entire file at the hard limit.
    // Keep the initial sample smaller only when a continuation is inevitable.
    const EXPANDED_FIRST_PAGE_BYTES: usize = 2_560;
    if call.mcp_response
        && let Some(request) = args.as_object()
        && request
            .keys()
            .all(|key| matches!(key.as_str(), "cwd" | "slices" | "encoding" | "session_id"))
        && let Some([slice]) = args["slices"].as_array().map(Vec::as_slice)
        && slice.as_object().is_some_and(|fields| fields.len() == 1)
        && let Some(path) = slice["path"].as_str()
        && agyrs_core::lang::is_code_file_for_callers(Path::new(path))
    {
        return Some(call.read_soft_bytes.map_or(FIRST_PAGE_BYTES, |limit| {
            limit.min(EXPANDED_FIRST_PAGE_BYTES)
        }));
    }
    call.read_soft_bytes
}

pub(crate) async fn read_slices(
    mut args: Value,
    cwd: &Path,
    cfg: ToolRuntimeConfig,
    call: ToolCallOverrides,
) -> ToolOutput {
    let root = canonicalize_best_effort(cwd);
    // Apply the same omitted-ID rule to the history parser and the hook watch.
    if let Some(id) = args.get_mut("session_id")
        && crate::protocol::blank_read_session(id)
    {
        *id = Value::Null;
    }
    let session = call.coverage_session(&root, args.get("session_id").and_then(Value::as_str));
    let encoding = args
        .get("encoding")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .trim()
        .to_owned();
    // The outline reader records coverage from its final inline-budgeted page.
    // Keep that ledger scoped to the same resolved session used for this hook read.
    let soft_bytes = first_source_page(&args, &call);
    let (output, observed) =
        agyrs_outline::run_read_slices_with_budget(args, &root, cfg, session.clone(), soft_bytes)
            .await;
    if session.is_empty() || session == "default" || observed.is_empty() {
        return output;
    }
    // Keep path resolution and continuation relative to cwd. Only the watch
    // belongs to the enclosing workspace that receives the hook and journal.
    let registered = call.sessions.map(|s| s.snapshot()).unwrap_or_default();
    let enclosing =
        |path: &&PathBuf| rel_posix_under(&canonicalize_best_effort(path), &root).is_some();
    let watch_root = registered
        .iter()
        .filter_map(|(path, ids)| ids.contains(&session).then_some(path))
        .filter(enclosing)
        .max_by_key(|path| path.components().count())
        .or_else(|| {
            call.client_workspace_roots
                .iter()
                .filter(enclosing)
                .filter(|path| !registered.contains_key(*path))
                .max_by_key(|path| path.components().count())
        })
        .unwrap_or(&root)
        .to_owned();
    if let Some(dir) = resolve_safe_hook_state_dir(Some(&watch_root), None) {
        let _ = tokio::task::spawn_blocking(move || {
            record(&dir, &watch_root, &root, &session, &encoding, observed)
        })
        .await;
    }
    output
}

enum Update {
    Refresh {
        anchor: u64,
        rev: String,
        from_cwd: bool,
    },
    Notify,
}

fn change(
    root: &Path,
    read: &Read,
    journal: Option<&ReadJournal>,
    local_journal: Option<&ReadJournal>,
) -> Option<Update> {
    let encoding = normalize_requested_encoding(&read.encoding)?;
    let path = resolve_checked_path(&read.path, root).ok()?;
    if has_windows_ntfs_ads(&read.path) {
        return None;
    }
    let canon_root = canonicalize_best_effort(root);
    let target = rel_posix_under(&canon_root, &canonicalize_best_effort(&path))?;
    if let Err(error) = fs::symlink_metadata(&path) {
        return (error.kind() == std::io::ErrorKind::NotFound).then_some(Update::Notify);
    }
    let BoundedTextReadWithMeta::Ok(decoded, _) =
        read_text_file_bounded_auto_gb_with_meta(&path, FILE_LIMIT, encoding, true).ok()?
    else {
        return None;
    };
    let rev = content_rev(&normalize_crlf_cow(&decoded.raw_content));
    if target == read.path {
        // Compare even when another writer has restored the original read.
        let check = |journal: &ReadJournal, anchor, path: &str| {
            journal.matches_read(anchor, read.timestamp, path, encoding, &read.rev, &rev)
        };
        let workspace = journal.and_then(|j| check(j, read.journal_anchor?, &read.path));
        let local = read.cwd_journal.as_ref().and_then(|subdir| {
            let relative = target.strip_prefix(&subdir.path)?.strip_prefix('/')?;
            check(local_journal?, subdir.anchor, relative)
        });
        // Journal sequence numbers are local to their root. Only a single,
        // continuous chain proves the update without cross-root ordering.
        match (workspace, local) {
            (Some((anchor, true)), None) => {
                return Some(Update::Refresh {
                    anchor,
                    rev,
                    from_cwd: false,
                });
            }
            (None, Some((anchor, true))) => {
                return Some(Update::Refresh {
                    anchor,
                    rev,
                    from_cwd: true,
                });
            }
            (None, None) => {}
            _ => return Some(Update::Notify),
        }
    }
    (rev != read.rev).then_some(Update::Notify)
}

pub(super) fn collect_changes(
    dir: &Path,
    roots: &[PathBuf],
    session: &str,
    notices: &mut Vec<String>,
) {
    let budget = CheckBudget::starting_at(Instant::now());
    collect_changes_with_budget(dir, roots, session, notices, budget);
}

fn collect_changes_with_budget(
    dir: &Path,
    roots: &[PathBuf],
    session: &str,
    notices: &mut Vec<String>,
    budget: CheckBudget,
) {
    for root in roots.iter().take(4) {
        if Instant::now() >= budget.deadline || notices.len() >= MAX_NOTICE_LINES {
            break;
        }
        let root = canonicalize_best_effort(root);
        let file = state_path(dir, &root, session);
        let entries = load(&file);
        // Each journal gets a fresh window, capped by the overall hook deadline.
        let journal_deadline = || budget.journal_deadline(Instant::now());
        let journal = entries
            .iter()
            .filter_map(|read| read.journal_anchor)
            .min()
            .and_then(|anchor| ReadJournal::since(&root, session, anchor, journal_deadline()));
        let mut updates = Vec::new();
        let mut slots = MAX_NOTICE_LINES - notices.len();
        // All slices from a single read are consecutive and share an anchor.
        // Keep at most one additional journal and its decoded blobs in memory.
        let mut cached: Option<(Subdirectory, Option<ReadJournal>)> = None;
        for read in entries {
            if Instant::now() >= budget.deadline || slots == 0 {
                break;
            }
            if let Some(subdir) = &read.cwd_journal
                && cached.as_ref().is_none_or(|(key, _)| key != subdir)
            {
                cached = Some((
                    subdir.clone(),
                    subdir.journal(&root, session, journal_deadline()),
                ));
                if Instant::now() >= budget.deadline {
                    break;
                }
            }
            let local = cached.as_ref().and_then(|(_, journal)| journal.as_ref());
            if let Some(update) = change(&root, &read, journal.as_ref(), local) {
                if matches!(update, Update::Notify) {
                    slots -= 1;
                }
                updates.push((read, update));
            }
        }
        if updates.is_empty() {
            continue;
        }
        let scope = scoped_notice_hash(&root, Some(session));
        let Some(_guard) = lock_notice_queue(dir, &scope).ok() else {
            continue;
        };
        let mut current = load(&file);
        current.retain_mut(|read| {
            let Some((_, update)) = updates.iter().find(|(prior, _)| prior == read) else {
                return true;
            };
            if let Update::Refresh {
                anchor,
                rev,
                from_cwd,
            } = update
            {
                read.rev.clone_from(rev);
                if *from_cwd {
                    read.cwd_journal
                        .as_mut()
                        .expect("matched cwd journal")
                        .anchor = *anchor;
                } else {
                    read.journal_anchor = Some(*anchor);
                }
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
    use crate::hooks::{
        ALLOW_JSON, run_hook_post_tool_with, run_hook_pre_invocation_with, run_hook_pre_tool_sync,
        tests::HookSandbox,
    };
    use agyrs_core::workspace::WorkspaceEngine;
    use serde_json::json;

    fn notices(dir: &Path, root: &Path, session: &str) -> Vec<String> {
        let mut lines = Vec::new();
        // Exercise the evidence chain independently of scheduler and filesystem latency.
        let budget = CheckBudget {
            deadline: Instant::now() + Duration::from_secs(30),
            per_journal: Duration::from_secs(10),
        };
        collect_changes_with_budget(dir, &[root.to_owned()], session, &mut lines, budget);
        lines
    }

    #[test]
    fn journal_windows_restart_and_preserve_the_disk_reserve() {
        let start = Instant::now();
        let budget = CheckBudget::starting_at(start);
        let workspace_end = budget.journal_deadline(start);
        let cwd_end = budget.journal_deadline(workspace_end);
        assert_eq!(workspace_end - start, budget.per_journal);
        assert_eq!(cwd_end - workspace_end, budget.per_journal);
        let cutoff = budget.journal_deadline(cwd_end);
        assert_eq!(budget.deadline - cutoff, Duration::from_millis(40));
        assert_eq!(budget.journal_deadline(cutoff), cutoff);
    }

    #[tokio::test]
    async fn expired_check_defers_the_watch_and_expired_journal_falls_back_to_disk() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-timeout");
        let root = &sandbox.0;
        let state = resolve_safe_hook_state_dir(Some(root), None).expect("private state");
        let path = root.join("file.txt");
        fs::write(&path, "before").expect("seed");
        watch(root, "alpha").await;
        let before = agyrs_edits::capture_external_before_blob(root, Some("alpha"), &path)
            .expect("before snapshot");
        fs::write(&path, "after").expect("edit");
        agyrs_edits::commit_external_after_snapshot(root, Some("alpha"), &path, before)
            .expect("completed edit");
        let file = state_path(&state, root, "alpha");
        let mut lines = Vec::new();
        let collect = |total, lines: &mut Vec<String>| {
            let budget = CheckBudget {
                deadline: Instant::now() + total,
                per_journal: Duration::ZERO,
            };
            collect_changes_with_budget(&state, std::slice::from_ref(root), "alpha", lines, budget);
        };
        collect(Duration::ZERO, &mut lines);
        assert!(lines.is_empty());
        assert_eq!(load(&file)[0].rev, content_rev("before"));
        collect(Duration::from_secs(10), &mut lines);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("file.txt"));
        assert!(load(&file).is_empty());
    }

    #[tokio::test]
    async fn read_slices_records_only_complete_budgeted_rows_per_session() {
        let sandbox = HookSandbox::new("read-coverage");
        let root = &sandbox.0;
        let inline_limit = 1_024;
        let source = (1..=40)
            .map(|line| format!("source-line-{line:02}-{}", "x".repeat(60)))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(root.join("file.txt"), &source).expect("seed source");
        let source_lines: Vec<_> = source.lines().collect();

        let output = read_slices(
            json!({"max_chars":4096,"slices":[{"path":"file.txt"}]}),
            root,
            ToolRuntimeConfig::with_inline_max_bytes(inline_limit),
            ToolCallOverrides {
                session_id: Some("alpha".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        let metadata = output.structured_content.as_ref().expect("page metadata");
        assert!(metadata["cursor"]["arguments"].is_object(), "{metadata}");
        let wire_bytes = agyrs_core::budget::json_string_encoded_len(&output.text)
            + agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES
            + agyrs_core::continuation::overhead(metadata);
        assert!(wire_bytes <= inline_limit, "{wire_bytes} > {inline_limit}");

        let readings = agyrs_outline::coverage::recent("alpha", root);
        assert_eq!(readings.len(), 1);
        let reading = &readings[0];
        assert_eq!(reading.path, "file.txt");
        assert!(!reading.delivery.ranges.is_empty());
        let covered_lines: usize = reading
            .delivery
            .ranges
            .iter()
            .map(|(start, end)| end - start + 1)
            .sum();
        assert!(covered_lines < source_lines.len());
        for &(start, end) in &reading.delivery.ranges {
            for line in start..=end {
                let rendered = format!("{line}:{}", source_lines[line - 1]);
                assert!(
                    output.text.lines().any(|row| row == rendered),
                    "coverage includes row absent from returned text: {rendered}"
                );
            }
        }
        assert!(agyrs_outline::coverage::recent("beta", root).is_empty());
    }

    async fn watch(root: &Path, session: &str) {
        let output = read_slices(
            json!({"slices":[{"path":"file.txt"}]}),
            root,
            ToolRuntimeConfig::default(),
            ToolCallOverrides {
                session_id: Some(session.into()),
                ..Default::default()
            },
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
    }

    #[tokio::test]
    async fn subdirectory_read_uses_bound_session_and_deepest_workspace_journal() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-nested");
        let root = sandbox.0.join("repo");
        let cwd = root.join("src");
        fs::create_dir_all(&cwd).unwrap();
        let path = cwd.join("file.txt");
        fs::write(&path, "before").unwrap();
        let state = resolve_safe_hook_state_dir(Some(&root), None).unwrap();
        let call = ToolCallOverrides {
            session_id: Some("alpha".into()),
            client_workspace_roots: vec![sandbox.0.clone(), root.clone()],
            ..Default::default()
        };
        let read = read_slices(
            json!({"session_id":"  ", "slices":[{"path":"file.txt"}]}),
            &cwd,
            ToolRuntimeConfig::default(),
            call,
        )
        .await;
        assert!(!read.is_error, "{}", read.text);
        let file = state_path(&state, &root, "alpha");
        assert_eq!(load(&file)[0].path, "src/file.txt");
        let before =
            agyrs_edits::capture_external_before_blob(&root, Some("alpha"), &path).unwrap();
        fs::write(&path, "after").unwrap();
        agyrs_edits::commit_external_after_snapshot(&root, Some("alpha"), &path, before).unwrap();
        assert!(notices(&state, &root, "alpha").is_empty());
        assert_eq!(load(&file)[0].rev, content_rev("after"));
        fs::write(&path, "external").unwrap();
        assert_eq!(notices(&state, &root, "alpha").len(), 1);
    }

    #[tokio::test]
    async fn subdirectory_apply_tracks_the_callers_workspace_and_external_revert() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-local");
        let root = &sandbox.0;
        let cwd = root.join("src");
        fs::create_dir(&cwd).unwrap();
        for name in ["kept.txt", "reverted.txt"] {
            fs::write(cwd.join(name), "old").unwrap();
        }
        let sessions = std::sync::Arc::new(agyrs_edits::WorkspaceSessions::default());
        sessions.register_workspace_session(root, "alpha");
        sessions.register_workspace_session(&cwd, "beta");
        let state = resolve_safe_hook_state_dir(Some(root), None).unwrap();
        let cfg =
            ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global()));
        let read = read_slices(
            json!({"session_id":"alpha", "slices":[{"path":"kept.txt"}, {"path":"reverted.txt"}]}),
            &cwd,
            cfg,
            ToolCallOverrides {
                sessions: Some(sessions),
                client_workspace_roots: vec![root.clone(), cwd.clone()],
                ..Default::default()
            },
        )
        .await;
        assert!(!read.is_error, "{}", read.text);
        let file = state_path(&state, root, "alpha");
        assert_eq!(load(&file).len(), 2);
        assert!(!state_path(&state, &cwd, "alpha").exists());
        let edited = agyrs_edits::run_apply_edits(
            json!({"session_id":"alpha", "edits":[
                {"path":"kept.txt", "target":"old", "replacement":"new"},
                {"path":"reverted.txt", "target":"old", "replacement":"new"}
            ]}),
            &cwd,
            cfg,
        )
        .await;
        assert!(!edited.is_error, "{}", edited.text);
        fs::write(cwd.join("reverted.txt"), "old").unwrap();
        let drift = notices(&state, root, "alpha");
        assert_eq!(drift.len(), 1, "{drift:?}");
        assert!(drift[0].ends_with("src/reverted.txt"), "{drift:?}");
        let current = load(&file);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].rev, content_rev("new"));
        assert_eq!(current[0].cwd_journal.as_ref().unwrap().anchor, 1);
        assert_eq!(current[0].journal_anchor, Some(0));
        assert!(notices(&state, root, "alpha").is_empty());
    }

    #[tokio::test]
    async fn completed_apply_and_hook_refresh_only_the_matching_watch() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-completed");
        let root = &sandbox.0;
        let ipc = root.join("empty-ipc");
        let state = resolve_safe_hook_state_dir(Some(root), None).expect("private state");
        let path = root.join("file.txt");
        fs::write(&path, "\u{feff}one\r\n").expect("seed");
        watch(root, "alpha").await;
        watch(root, "beta").await;
        let file = state_path(&state, root, "alpha");
        let initial = load(&file);
        assert_eq!(initial[0].journal_anchor, Some(0));
        let output = agyrs_edits::run_apply_edits(
            json!({"session_id":"alpha","edits":[{"path":"file.txt","target":"one","replacement":"two"}]}),
            root,
            ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global())),
        ).await;
        assert!(!output.is_error, "{}", output.text);
        assert!(notices(&state, root, "alpha").is_empty());
        let after_apply = load(&file);
        assert_eq!(after_apply[0].rev, content_rev("two\n"));
        assert_eq!(after_apply[0].journal_anchor, Some(1));
        assert_eq!(after_apply[0].timestamp, initial[0].timestamp);
        assert_eq!(notices(&state, root, "beta").len(), 1);

        let mut event = json!({"conversationId":"alpha", "workspacePaths":[root],
            "toolCall":{"id":"first","name":"edit_file","args":{"path":path}}});
        assert_eq!(
            run_hook_pre_tool_sync(&event.to_string(), Some(&state)),
            ALLOW_JSON
        );
        fs::write(&path, "three\n").expect("hook write");
        run_hook_post_tool_with(&event.to_string(), Some(&ipc), Some(&state)).await;
        assert!(notices(&state, root, "alpha").is_empty());
        let after_hook = load(&file);
        assert_eq!(after_hook[0].rev, content_rev("three\n"));
        assert_eq!(after_hook[0].journal_anchor, Some(2));

        fs::write(&path, "one\n").expect("external revert");
        let drift = notices(&state, root, "alpha");
        assert_eq!(drift.len(), 1);
        assert!(drift[0].contains(&content_rev("three\n")));
        assert!(notices(&state, root, "alpha").is_empty());

        watch(root, "alpha").await;
        event["toolCall"]["id"] = json!("second");
        assert_eq!(
            run_hook_pre_tool_sync(&event.to_string(), Some(&state)),
            ALLOW_JSON
        );
        fs::write(&path, "two\n").expect("same bytes as a prior edit");
        event["error"] = json!("edit failed");
        run_hook_post_tool_with(&event.to_string(), Some(&ipc), Some(&state)).await;
        assert_eq!(notices(&state, root, "alpha").len(), 1);
    }

    #[tokio::test]
    async fn external_changes_before_between_and_after_commits_keep_the_notice() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-chain");
        let root = &sandbox.0;
        let state = resolve_safe_hook_state_dir(Some(root), None).expect("private state");
        let path = root.join("file.txt");
        let commit = |text| {
            let before = agyrs_edits::capture_external_before_blob(root, Some("alpha"), &path)
                .expect("before");
            fs::write(&path, text).expect("hook write");
            agyrs_edits::commit_external_after_snapshot(root, Some("alpha"), &path, before)
                .expect("commit");
        };
        for position in ["before", "between", "after", "revert", "restored", "none"] {
            fs::write(&path, "a").expect("seed");
            watch(root, "alpha").await;
            if position == "before" {
                fs::write(&path, "external").expect("external before");
            }
            commit("b");
            if matches!(position, "between" | "restored") {
                fs::write(&path, "external").expect("external between");
            }
            commit(if position == "restored" { "a" } else { "c" });
            match position {
                "after" => fs::write(&path, "external").expect("external after"),
                "revert" => fs::write(&path, "a").expect("external revert"),
                _ => {}
            }
            let drift = notices(&state, root, "alpha");
            if position == "none" {
                assert!(drift.is_empty(), "{drift:?}");
                assert_eq!(
                    load(&state_path(&state, root, "alpha"))[0].rev,
                    content_rev("c")
                );
            } else {
                assert_eq!(drift.len(), 1, "{position}");
            }
        }
    }

    #[tokio::test]
    async fn unrelated_partial_apply_and_rollback_preserve_refresh_and_external_revert() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-unrelated");
        let root = &sandbox.0;
        let state = resolve_safe_hook_state_dir(Some(root), None).expect("private state");
        let cfg =
            ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global()));
        for name in ["kept.txt", "reverted.txt", "file.txt", "bad.txt"] {
            fs::write(root.join(name), "old").expect("seed");
        }
        let read = read_slices(
            json!({"slices":[{"path":"kept.txt"}, {"path":"reverted.txt"}]}),
            root,
            cfg,
            ToolCallOverrides {
                session_id: Some("alpha".into()),
                ..Default::default()
            },
        )
        .await;
        assert!(!read.is_error, "{}", read.text);
        let edited = agyrs_edits::run_apply_edits(
            json!({"session_id":"alpha", "edits":[
                {"path":"kept.txt", "target":"old", "replacement":"new"},
                {"path":"reverted.txt", "target":"old", "replacement":"new"}
            ]}),
            root,
            cfg,
        )
        .await;
        assert!(!edited.is_error, "{}", edited.text);
        let partial = agyrs_edits::run_apply_edits(
            json!({"session_id":"alpha", "best_effort":true, "edits":[
                {"path":"file.txt", "target":"old", "replacement":"partial"},
                {"path":"bad.txt", "target":"missing", "replacement":"x"}
            ]}),
            root,
            cfg,
        )
        .await;
        assert!(partial.is_error, "{}", partial.text);
        assert_eq!(
            fs::read_to_string(root.join("file.txt")).unwrap(),
            "partial"
        );
        watch(root, "alpha").await;
        let rollback = agyrs_edits::run_checkpoint(
            json!({"session_id":"alpha", "action":"rollback", "target":"last"}),
            root,
            cfg,
        )
        .await;
        assert!(!rollback.is_error, "{}", rollback.text);
        fs::write(root.join("reverted.txt"), "old").expect("external revert");

        let drift = notices(&state, root, "alpha");
        assert_eq!(drift.len(), 2, "{drift:?}");
        assert!(drift.iter().any(|line| line.ends_with("file.txt")));
        assert!(drift.iter().any(|line| line.ends_with("reverted.txt")));
        let current = load(&state_path(&state, root, "alpha"));
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].path, "kept.txt");
        assert_eq!(current[0].rev, content_rev("new"));
        assert_eq!(current[0].journal_anchor, Some(3));
    }

    #[tokio::test]
    async fn partial_apply_and_legacy_watches_never_suppress_drift() {
        if !crate::isolated_plugin_data::in_child() {
            return;
        }
        let sandbox = HookSandbox::new("read-partial");
        let root = &sandbox.0;
        let state = resolve_safe_hook_state_dir(Some(root), None).expect("private state");
        let path = root.join("file.txt");
        fs::write(&path, "alpha").expect("seed");
        fs::write(root.join("bad.txt"), "beta").expect("second file");
        watch(root, "alpha").await;
        let output = agyrs_edits::run_apply_edits(
            json!({"session_id":"alpha", "best_effort":true, "edits":[
                {"path":"file.txt", "target":"alpha", "replacement":"changed"},
                {"path":"bad.txt", "target":"missing", "replacement":"x"}
            ]}),
            root,
            ToolRuntimeConfig::default().with_workspace_engine(Some(WorkspaceEngine::global())),
        )
        .await;
        assert!(output.is_error, "{}", output.text);
        assert_eq!(fs::read_to_string(&path).expect("partial write"), "changed");
        assert_eq!(notices(&state, root, "alpha").len(), 1);

        let legacy = json!([{"path":"file.txt", "rev":content_rev("changed"),
            "encoding":"auto", "timestamp":now_unix_ms()}]);
        write_json_atomic(&state_path(&state, root, "alpha"), &legacy).expect("old hook state");
        fs::write(path, "new").expect("outside write");
        assert_eq!(notices(&state, root, "alpha").len(), 1);
    }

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
        record(&state, &workspace, &workspace, "alpha", "auto", observed);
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
