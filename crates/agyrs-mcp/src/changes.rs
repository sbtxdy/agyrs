mod verification;

#[cfg(test)]
mod tests;

use crate::edit_services::inject_session_id;
use crate::protocol::{RequestWorkGuard, ToolCallOverrides};
use crate::schema::{s_str, tool_annotations};
use agyrs_analyze::{WorktreeEvidence, capture_worktree_evidence};
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, clamp_output_to_bytes, json_string_encoded_len,
};
use agyrs_core::{ToolOutput, ToolRuntimeConfig};
use agyrs_edits::{CheckpointEvidence, JournalEvent, JournalSource, read_checkpoint_evidence};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use verification::{DeltaSource, Identity};

pub(crate) const CHANGES_KEYS: &[&str] = &["cwd", "target", "session_id"];

pub(crate) fn build_definition(inline_max_bytes: usize) -> Value {
    json!({
        "name":"changes",
        "title":"Task changes",
        "description":format!("Read checkpoint evidence and verification status without running commands ({inline_max_bytes}B max)."),
        "annotations":tool_annotations(true),
        "inputSchema":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "cwd":s_str("Workspace root."),
                "target":s_str("Checkpoint label, transaction ID, last or initial (default)."),
                "session_id":s_str("Checkpoint scope.")
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
    target: Option<String>,
    session_id: Option<String>,
}

pub(crate) async fn run_changes(
    mut args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    call: ToolCallOverrides,
    include_verification: bool,
) -> ToolOutput {
    crate::edit_services::ensure_verify_delta_snapshot_provider();
    inject_session_id(&mut args, call.session_id.as_deref());
    let omit_verification = !call.mcp_response && args["_omit_verification"] == true;
    if let Some(object) = args.as_object_mut() {
        if omit_verification {
            object.remove("_omit_verification");
        }
        for key in agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS {
            object.remove(*key);
        }
        let unknown =
            agyrs_core::args::collect_unknown_key_errors(object, CHANGES_KEYS, &[], &[], "");
        if !unknown.is_empty() {
            return ToolOutput::err(format!("Invalid changes request: {}", unknown.join("; ")));
        }
    }
    let request = match serde_json::from_value::<Request>(args) {
        Ok(request) => request,
        Err(error) => return ToolOutput::err(format!("Invalid changes request: {error}")),
    };
    let target = request.target.unwrap_or_else(|| "initial".into());
    if target.len() > 128
        || [Some(target.as_str()), request.session_id.as_deref()]
            .into_iter()
            .flatten()
            .any(|text| text.trim().is_empty() || text.chars().any(char::is_control))
    {
        return ToolOutput::err("Invalid changes target or session_id");
    }
    let root = base_cwd.to_owned();
    let guard = RequestWorkGuard::new(call.cancel.as_ref());
    let cancel = guard.token();
    let limit = config.inline_max_bytes;
    let result = tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return ToolOutput::err("changes cancelled");
        }
        let (journal, current) = match read_checkpoint_evidence(
            &root,
            request.session_id.as_deref(),
            &target,
            include_verification && !omit_verification,
            |canonical| capture_worktree_evidence(canonical, &|| cancel.is_cancelled()),
        ) {
            Ok(journal) => journal,
            Err(error) => {
                return ToolOutput {
                    text: format!(
                        "[partial] {error}; task attribution unknown; verify_delta: unavailable"
                    ),
                    is_error: true,
                    structured_content: Some(
                        json!({"complete":false,"unknown":[error],"verify_delta":"unavailable"}),
                    ),
                };
            }
        };
        if cancel.is_cancelled() {
            return ToolOutput::err("changes cancelled");
        }
        render(
            &journal,
            &target,
            &current,
            Some(&verification::Recorded {
                journal: &journal,
                target: &target,
                current: &current,
            }),
            limit,
        )
    })
    .await;
    clamp_output_to_bytes(
        result.unwrap_or_else(|error| ToolOutput::err(format!("changes failed: {error}"))),
        limit,
    )
}

fn delta(before: Option<&String>, after: Option<&String>) -> &'static str {
    match (before, after) {
        (None, Some(_)) => "created",
        (Some(_), None) => "deleted",
        _ if before == after => "unchanged",
        _ => "modified",
    }
}

fn event_row(event: &JournalEvent) -> Value {
    let mut row = json!({
        "path":event.path, "id":format!("t{:03}", event.transaction), "source":event.source,
        "status":delta(event.before.as_ref(), event.after.as_ref()),
    });
    if let Some(name) = &event.renamed_from {
        row["renamed_from"] = json!(name);
        row["status"] = json!("renamed");
    }
    row
}

#[derive(Default)]
struct Attribution {
    pre_existing: Vec<Value>,
    transactions: Vec<Value>,
    external: Vec<Value>,
    net: Vec<Value>,
    unknown: Vec<Value>,
}

impl Attribution {
    fn reconcile(
        &mut self,
        journal: &CheckpointEvidence,
        baseline: Option<&WorktreeEvidence>,
        now: &WorktreeEvidence,
    ) {
        let mut records = BTreeMap::<String, Vec<&JournalEvent>>::new();
        for event in &journal.events {
            self.transactions.push(event_row(event));
            records
                .entry(path_key(&event.path))
                .or_default()
                .push(event);
        }
        let before = baseline.map(file_index).unwrap_or_default();
        let after = file_index(now);
        let mut paths: BTreeSet<&String> = records.keys().collect();
        if let Some(mark) = baseline {
            paths.extend(before.keys());
            paths.extend(after.keys());
            for (path, status) in &mark.dirty {
                self.pre_existing.push(json!({"path":path,"status":status}));
            }
            if mark.head.is_none() || now.head != mark.head {
                self.unknown
                    .push(json!("HEAD unavailable or changed since mark"));
            }
        } else {
            self.unknown.push(json!(
                "No task-start file inventory; use a named checkpoint mark before editing"
            ));
        }
        if now.partial || baseline.is_some_and(|mark| mark.partial) {
            self.unknown
                .push(json!("Incomplete file inventory or scan budget reached"));
        }
        if now.excluded_tracked || baseline.is_some_and(|mark| mark.excluded_tracked) {
            self.unknown.push(json!(
                "Hidden, ignored or unsupported tracked paths excluded"
            ));
        }
        if journal.partial
            || after.len() != now.files.len()
            || baseline.is_some_and(|mark| before.len() != mark.files.len())
        {
            self.unknown.push(json!(
                "Pending, changed, missing or ambiguous checkpoint entries"
            ));
            return;
        }
        for key in paths {
            let events = records.get(key).map(Vec::as_slice).unwrap_or_default();
            let path = events
                .last()
                .map(|event| &event.path)
                .or_else(|| {
                    after
                        .get(key)
                        .or_else(|| before.get(key))
                        .map(|entry| entry.0)
                })
                .unwrap_or(key);
            let start = before.get(key).map(|entry| entry.1);
            let current = after.get(key).map(|entry| entry.1);
            let mut uncertain = baseline.is_some_and(|mark| {
                start.is_none()
                    && (mark.partial || events.first().is_some_and(|event| event.before.is_some()))
            }) || (current.is_none()
                && (now.partial || !is_absent(&journal.root, path)));
            let mut expected = start;
            let mut outside = false;
            for (index, event) in events.iter().enumerate() {
                if !uncertain
                    && (index != 0 || baseline.is_some())
                    && expected != event.before.as_ref()
                {
                    let stage = if index == 0 {
                        "before_first_tx"
                    } else {
                        "between_tx"
                    };
                    self.external.push(json!({"path":path,"stage":stage,"status":delta(expected,event.before.as_ref())}));
                    outside = true;
                }
                uncertain |= event.source == JournalSource::Unknown;
                expected = event.after.as_ref();
            }
            if !uncertain && expected != current {
                let stage = if events.is_empty() {
                    "outside_journal"
                } else {
                    "after_last_tx"
                };
                self.external
                    .push(json!({"path":path,"stage":stage,"status":delta(expected,current)}));
                outside = true;
            }
            if !events.is_empty() {
                let mixed = outside
                    || baseline.is_some_and(|mark| {
                        mark.dirty
                            .contains_key(before.get(key).map_or(path, |entry| entry.0))
                    });
                if uncertain || mixed {
                    self.unknown
                        .push(json!({"path":path,"ownership":"unknown"}));
                }
                let status = if uncertain || outside {
                    "unknown"
                } else if before
                    .get(key)
                    .zip(after.get(key))
                    .is_some_and(|(first, last)| first.0 != last.0)
                {
                    "renamed"
                } else {
                    delta(events[0].before.as_ref(), expected)
                };
                self.net.push(json!({"path":path,"status":status}));
            } else if uncertain {
                self.unknown
                    .push(json!({"path":path,"ownership":"unknown"}));
            }
        }
    }
}

fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

fn file_index(snapshot: &WorktreeEvidence) -> BTreeMap<String, (&String, &String)> {
    snapshot
        .files
        .iter()
        .map(|(name, hash)| (path_key(name), (name, hash)))
        .collect()
}

fn is_absent(root: &Path, path: &str) -> bool {
    if !Path::new(path)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return false;
    }
    let target = root.join(path);
    agyrs_core::paths::canonicalize_best_effort(&target).starts_with(root)
        && std::fs::symlink_metadata(target)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn render(
    journal: &CheckpointEvidence,
    target: &str,
    current: &WorktreeEvidence,
    source: Option<&dyn DeltaSource>,
    limit: usize,
) -> ToolOutput {
    let baseline: Option<WorktreeEvidence> = journal
        .baseline
        .as_deref()
        .and_then(|bytes| serde_json::from_slice(bytes).ok());
    let mut view = Attribution::default();
    view.reconcile(journal, baseline.as_ref(), current);
    let complete = view.unknown.is_empty();
    let identity = if complete {
        Identity::bind(journal, target, current)
    } else {
        None
    };
    let verification = verification::lookup(source, identity.as_ref());
    let mut data = json!({
        "checkpoint":{"target":target,"anchor":format!("t{:03}",journal.anchor)},
        "scope":"regular files vs raw HEAD bytes; excludes ignored, hidden untracked, links and index-only changes",
        "evidence":"static", "complete":complete, "verify_delta":verification,
        "pre_existing":[],"transactions":[],"external":[],"net":[],"unknown":[],"omitted":0,
    });
    let mut available = limit
        .saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 160 + data.to_string().len() * 3);
    let mut omitted = 0;
    for (section, rows) in [
        ("transactions", view.transactions),
        ("unknown", view.unknown),
        ("external", view.external),
        ("pre_existing", view.pre_existing),
        ("net", view.net),
    ] {
        let mut kept = Vec::new();
        for row in rows {
            let text = row.to_string();
            let cost = text.len() + json_string_encoded_len(&text) + 6;
            if cost <= available {
                kept.push(row);
                available -= cost;
            } else {
                omitted += 1;
            }
        }
        data[section] = Value::Array(kept);
    }
    let complete = complete && omitted == 0;
    data["complete"] = json!(complete);
    data["omitted"] = json!(omitted);
    let tag = if complete {
        "[static]"
    } else {
        "[static] [partial]"
    };
    ToolOutput {
        text: format!("{tag} {data}"),
        structured_content: Some(data),
        is_error: false,
    }
}
