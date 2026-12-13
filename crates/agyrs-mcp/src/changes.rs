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

pub(crate) const CHANGES_KEYS: &[&str] = &[
    "cwd",
    "target",
    "session_id",
    "result_offset",
    "expected_rev",
    "resume",
];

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
                "session_id":s_str("Checkpoint scope."),
                "result_offset":{"type":"integer","minimum":0,"description":"Row offset from cursor.arguments."},
                "expected_rev":s_str("Evidence revision from the same cursor."),
                "resume":{"type":"boolean","description":"Brief handoff with totals, recent changes and a detail cursor."}
            }
        }
    })
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    cwd: Option<String>,
    target: Option<String>,
    session_id: Option<String>,
    #[serde(default)]
    result_offset: usize,
    expected_rev: Option<String>,
    #[serde(default)]
    resume: bool,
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
    let target = request.target.clone().unwrap_or_else(|| "initial".into());
    if request.resume && request.result_offset != 0 {
        return ToolOutput::err("Resume starts at the checkpoint. Omit result_offset.");
    }
    if request.result_offset > 0 && request.expected_rev.is_none() {
        return ToolOutput::err(
            "changes result_offset requires expected_rev from cursor.arguments",
        );
    }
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
        render_page(
            &journal,
            &target,
            &current,
            Some(&verification::Recorded {
                journal: &journal,
                target: &target,
                current: &current,
            }),
            limit,
            &request,
            call.mcp_response,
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
            let reasons = baseline
                .into_iter()
                .chain([now])
                .flat_map(|state| state.reasons.iter().map(String::as_str))
                .collect::<BTreeSet<_>>();
            if reasons.is_empty() {
                self.unknown
                    .push(json!("Incomplete file inventory or scan budget reached"));
            } else {
                self.unknown
                    .push(json!({"inventory":"incomplete", "reasons":reasons}));
            }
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

fn render_page(
    journal: &CheckpointEvidence,
    target: &str,
    current: &WorktreeEvidence,
    source: Option<&dyn DeltaSource>,
    limit: usize,
    request: &Request,
    mcp_response: bool,
) -> ToolOutput {
    let baseline: Option<WorktreeEvidence> = journal
        .baseline
        .as_deref()
        .and_then(|bytes| serde_json::from_slice(bytes).ok());
    let mut view = Attribution::default();
    view.reconcile(journal, baseline.as_ref(), current);
    let evidence_complete = view.unknown.is_empty();
    let identity = if evidence_complete {
        Identity::bind(journal, target, current)
    } else {
        None
    };
    let verification = verification::lookup(source, identity.as_ref());
    let sections = [
        ("unknown", view.unknown),
        ("external", view.external),
        ("net", view.net),
        ("pre_existing", view.pre_existing),
        ("transactions", view.transactions),
    ];
    let fingerprint = match serde_json::to_string(&(
        journal.root.to_string_lossy(),
        &journal.session_key,
        target,
        journal.anchor,
        journal.timestamp,
        journal.baseline.as_deref().map(agyrs_core::rev::sha256_hex),
        current,
        &sections,
        &verification,
    )) {
        Ok(text) => text,
        Err(error) => {
            return ToolOutput::err(format!("Cannot serialize changes evidence: {error}"));
        }
    };
    let revision = agyrs_core::rev::content_rev(&fingerprint);
    if request
        .expected_rev
        .as_ref()
        .is_some_and(|expected| *expected != revision)
    {
        return ToolOutput::err(
            "Changes evidence changed. Restart without result_offset or expected_rev.",
        );
    }
    let total: usize = sections.iter().map(|(_, rows)| rows.len()).sum();
    let offset = request.result_offset;
    if offset > total {
        return ToolOutput::err("changes result_offset exceeds the number of rows");
    }
    let mut totals = json!({"rows":total});
    for (name, rows) in &sections {
        totals[*name] = json!(rows.len());
    }
    let mut args = json!({"target":target,"result_offset":total,"expected_rev":revision});
    if let Some(cwd) = &request.cwd {
        args["cwd"] = json!(cwd);
    }
    if let Some(id) = &request.session_id {
        args["session_id"] = json!(id);
    }
    // Reserve a full continuation before filling the page. Never skip a row just to fit a later one.
    let mut data = json!({
        "totals":totals, "checkpoint":{"target":target,"anchor":format!("t{:03}",journal.anchor)},
        "scope":"regular files vs raw HEAD bytes; excludes ignored, hidden untracked, links and index-only changes",
        "evidence":"static", "complete":false, "verify_delta":verification,
        "pre_existing":[],"transactions":[],"external":[],"net":[],"unknown":[],"omitted":total,
        "cursor":{"tool":"changes","arguments":args},
    });
    let room = limit.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 24);
    let compact = mcp_response && data.to_string().len() * 2 + 420 > room;
    if compact {
        data.as_object_mut().expect("changes page").remove("scope");
    }
    let summary = format!(
        "[static] rows={total} unknown={} external={} net={} pre_existing={} transactions={}",
        totals["unknown"],
        totals["external"],
        totals["net"],
        totals["pre_existing"],
        totals["transactions"]
    );
    let cost = |text: &str| {
        text.len()
            + if compact || !mcp_response {
                0
            } else {
                json_string_encoded_len(text)
            }
    };
    let reserve = if compact { summary.len() + 84 } else { 24 };
    let mut available = room.saturating_sub(cost(&data.to_string()) + reserve);
    if request.resume {
        // A resume is a bounded sample, not the first page. The cursor starts full detail
        // at row zero so even a sampled or truncated section remains recoverable.
        available = available.min(1200);
        let mut sampled = 0;
        for (name, rows) in &sections {
            for row in rows.iter().rev().take(2) {
                let size = cost(&row.to_string()) + 2;
                if size <= available {
                    available -= size;
                    data[*name]
                        .as_array_mut()
                        .expect("changes section")
                        .push(row.clone());
                    sampled += 1;
                }
            }
        }
        data["omitted"] = json!(total - sampled);
        let complete = evidence_complete && total == sampled;
        data["complete"] = json!(complete);
        if sampled < total {
            data["cursor"]["arguments"]["result_offset"] = json!(0);
        } else {
            data["cursor"] = Value::Null;
        }
        let status = if complete {
            "[resume]"
        } else {
            "[resume] [partial]"
        };
        let text = if compact && sampled < total {
            format!("{summary} {status} result_offset=0 expected_rev={revision}")
        } else if compact {
            format!("{summary} {status}")
        } else {
            ordered_text(&format!("[static] {status}"), &data)
        };
        return ToolOutput {
            text,
            structured_content: Some(data),
            is_error: false,
        };
    }
    let mut next = offset;
    for (name, row) in sections
        .into_iter()
        .flat_map(|(name, rows)| rows.into_iter().map(move |row| (name, row)))
        .skip(offset)
    {
        let size = cost(&row.to_string()) + 2;
        if size > available {
            break;
        }
        available -= size;
        data[name]
            .as_array_mut()
            .expect("changes section")
            .push(row);
        next += 1;
    }
    data["omitted"] = json!(total - next);
    if next < total && next > offset {
        data["cursor"]["arguments"]["result_offset"] = json!(next);
    } else {
        data["cursor"] = Value::Null;
        if next < total {
            data["reason"] = json!("Row exceeds page budget");
        }
    }
    let complete = evidence_complete && next == total;
    data["complete"] = json!(complete);
    let tag = if complete {
        "[static]"
    } else {
        "[static] [partial]"
    };
    // Preserve the structured page at small wire limits. A CLI with no structured
    // channel still receives the full ordered page, even for compact replies.
    let text = if compact && data["cursor"].is_object() {
        format!("{summary} [partial] result_offset={next} expected_rev={revision}")
    } else if compact && next < total {
        format!("{summary} [partial] Row exceeds page budget")
    } else if compact
        && cost(&data.to_string()) + json_string_encoded_len(&data.to_string()) + 24 > room
    {
        format!("{summary} complete={complete}")
    } else {
        ordered_text(tag, &data)
    };
    ToolOutput {
        text,
        structured_content: Some(data),
        is_error: false,
    }
}

fn ordered_text(tag: &str, data: &Value) -> String {
    let keys = [
        "totals",
        "unknown",
        "external",
        "net",
        "pre_existing",
        "transactions",
    ];
    let fields = data.as_object().expect("changes page");
    let body = keys
        .iter()
        .copied()
        .chain(
            fields
                .keys()
                .map(String::as_str)
                .filter(|key| !keys.contains(key)),
        )
        .map(|key| format!("\"{key}\":{}", fields[key]))
        .collect::<Vec<_>>()
        .join(",");
    format!("{tag} {{{body}}}")
}
