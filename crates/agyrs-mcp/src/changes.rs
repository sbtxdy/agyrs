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
    "read_coverage",
];

pub(crate) fn build_definition(inline_max_bytes: usize) -> Value {
    json!({
        "name":"changes",
        "title":"Task changes",
        "description":format!("Read checkpoint evidence without running commands. Includes recorded status if verify_delta is enabled ({inline_max_bytes}B max)."),
        "annotations":tool_annotations(true),
        "inputSchema":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "cwd":s_str("Workspace root."),
                "target":s_str("Checkpoint label, transaction ID, last or initial (default)."),
                "session_id":s_str("Checkpoint scope."),
                "result_offset":{"type":"integer","minimum":0,"description":"Row offset from cursor.arguments."},
                "expected_rev":s_str("Evidence revision from the same cursor."),
                "resume":{"type":"boolean","description":"Brief handoff with totals, recent changes and a detail cursor."},
                "read_coverage":{"type":"boolean","description":"Include recent same-session read, unread, partial and changed source ranges. Also enabled by resume."}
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
    #[serde(default)]
    read_coverage: bool,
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

type FileEntry<'a> = (&'a String, &'a String);

impl Attribution {
    fn external_change(
        &mut self,
        stage: &str,
        before: Option<FileEntry>,
        after: Option<FileEntry>,
    ) {
        if before == after {
            return;
        }
        let Some((path, _)) = after.or(before) else {
            return;
        };
        let status = delta(before.map(|(_, hash)| hash), after.map(|(_, hash)| hash));
        let mut row = json!({"path":path, "stage":stage, "status":status});
        if let Some((from, _)) = before
            && from != path
        {
            row["renamed_from"] = json!(from);
            if status == "unchanged" {
                row["status"] = json!("renamed");
            }
        }
        self.external.push(row);
    }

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
            let start = before.get(key).copied();
            let current = after.get(key).copied();
            let path = current
                .map(|(name, _)| name)
                .or_else(|| events.last().map(|event| &event.path))
                .or_else(|| start.map(|(name, _)| name))
                .unwrap_or(key);
            let mut uncertain = baseline.is_some_and(|mark| {
                start.is_none()
                    && (mark.partial || events.first().is_some_and(|event| event.before.is_some()))
            }) || (current.is_none()
                && (now.partial || !is_absent(&journal.root, path)));
            let mut expected = start;
            let external_count = self.external.len();
            for (index, event) in events.iter().enumerate() {
                if !uncertain && (index != 0 || baseline.is_some()) {
                    let stage = if index == 0 {
                        "before_first_tx"
                    } else {
                        "between_tx"
                    };
                    let prior_path = event.before_path.as_ref().unwrap_or(&event.path);
                    let prior = event.before.as_ref().map(|hash| (prior_path, hash));
                    self.external_change(stage, expected, prior);
                }
                uncertain |= event.source == JournalSource::Unknown;
                expected = event.after.as_ref().map(|hash| (&event.path, hash));
            }
            if !uncertain {
                let stage = if events.is_empty() {
                    "outside_journal"
                } else {
                    "after_last_tx"
                };
                self.external_change(stage, expected, current);
            }
            if !events.is_empty() {
                let outside = self.external.len() != external_count;
                let mixed = outside
                    || baseline.is_some_and(|mark| {
                        mark.dirty
                            .contains_key(start.map_or(path, |(name, _)| name))
                    });
                if uncertain || mixed {
                    self.unknown
                        .push(json!({"path":path,"ownership":"unknown"}));
                }
                let status = if uncertain || outside {
                    "unknown"
                } else if start
                    .zip(current)
                    .is_some_and(|((from, _), (to, _))| from != to)
                {
                    "renamed"
                } else {
                    delta(events[0].before.as_ref(), expected.map(|(_, hash)| hash))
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
    agyrs_win32::win32::windows_case_key(path)
}

fn file_index(snapshot: &WorktreeEvidence) -> BTreeMap<String, FileEntry<'_>> {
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

fn coverage_unread(lines: usize, ranges: &[(usize, usize)]) -> Vec<Value> {
    let mut unread = Vec::new();
    let mut next = 1usize;
    for &(start, end) in ranges {
        if next < start {
            unread.push(json!({"start_line":next,"end_line":start - 1}));
        }
        next = next.max(end.saturating_add(1));
    }
    if next <= lines {
        unread.push(json!({"start_line":next,"end_line":lines}));
    }
    unread
}

fn changed_envelope(before: &str, after: &str) -> Value {
    let old: Vec<_> = before.lines().collect();
    let new: Vec<_> = after.lines().collect();
    let prefix = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    let before = if prefix == old_end {
        json!({"at_line":prefix + 1})
    } else {
        json!({"start_line":prefix + 1,"end_line":old_end})
    };
    let after = if prefix == new_end {
        json!({"at_line":prefix + 1})
    } else {
        json!({"start_line":prefix + 1,"end_line":new_end})
    };
    json!({"before":before,"after":after,"precision":"single changed envelope"})
}

const MAX_SOURCE_BYTES: u64 = 512 * 1024;

fn read_coverage_bytes(reader: impl std::io::Read, len: u64) -> Result<Vec<u8>, &'static str> {
    use std::io::Read;

    if len > MAX_SOURCE_BYTES {
        return Err("source_too_large");
    }
    // A writer can grow the file after the metadata check. Never hash a prefix.
    let mut bytes = Vec::with_capacity(len as usize + 1);
    reader
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable")?;
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Err("source_too_large");
    }
    Ok(bytes)
}

fn read_coverage_rows(
    journal: &CheckpointEvidence,
    current: &WorktreeEvidence,
    session: &str,
) -> Vec<Value> {
    use agyrs_core::encoding::{
        OpenRegularOutcome, decode_text_buffer_with_gb_fallback, normalize_crlf_cow,
        open_regular_file_nonblocking,
    };
    use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under};
    use agyrs_core::rev::{content_rev, sha256_hex};
    use std::path::Component;

    agyrs_outline::coverage::recent(session, &journal.root)
        .into_iter()
        .map(|reading| {
            let mut row = json!({
                "path":reading.path,
                "rev":reading.rev,
                "lines":reading.delivery.lines,
                "read_ranges":reading.delivery.ranges.iter().map(|&(start_line, end_line)| json!({"start_line":start_line,"end_line":end_line})).collect::<Vec<_>>(),
                "unread_ranges":coverage_unread(reading.delivery.lines, &reading.delivery.ranges),
                "partial_ranges":reading.delivery.partial_ranges().map(|(line,start,end)| json!({"line":line,"start_char":start,"end_char_exclusive":(end != usize::MAX).then_some(end)})).collect::<Vec<_>>(),
                "source":reading.delivery.origins.iter().map(|origin| origin.as_str()).collect::<Vec<_>>(),
                "truncated":reading.delivery.truncated,
                "status":"unknown"
            });
            let relative = std::path::Path::new(&reading.path);
            if !relative.components().all(|part| matches!(part, Component::Normal(_))) {
                row["status"] = json!("invalid_path");
                return row;
            }
            let absolute = journal.root.join(relative);
            let canonical = canonicalize_best_effort(&absolute);
            if rel_posix_under(&journal.root, &canonical).is_none() {
                row["status"] = json!("path_changed");
                return row;
            }
            let source = match open_regular_file_nonblocking(&canonical) {
                Ok(OpenRegularOutcome::File(file, meta)) => read_coverage_bytes(file, meta.len()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err("deleted"),
                _ => Err("unreadable"),
            };
            let bytes = match source {
                Ok(bytes) => bytes,
                Err(status) => {
                    row["status"] = json!(status);
                    return row;
                }
            };
            let inventory = current.files.iter().find(|(path, _)| path_key(path) == path_key(&reading.path));
            if inventory.is_none() {
                row["inventory"] = json!("not_captured");
            } else if inventory.is_some_and(|(_, hash)| *hash != sha256_hex(&bytes)) {
                row["status"] = json!("snapshot_drift");
                return row;
            }
            let decoded = match decode_text_buffer_with_gb_fallback(
                &bytes,
                &reading.path,
                reading.delivery.encoding,
                true,
            ) {
                Ok(decoded) => normalize_crlf_cow(&decoded.raw_content).into_owned(),
                Err(_) => {
                    row["status"] = json!("decode_failed");
                    return row;
                }
            };
            let current_rev = content_rev(&decoded);
            row["current_rev"] = json!(current_rev);
            if reading.rev == current_rev {
                row["status"] = json!("current");
            } else {
                row["status"] = json!("changed");
                if let Some(source) = reading.source {
                    row["changed_envelope"] = changed_envelope(&source, &decoded);
                } else {
                    row["changed_envelope"] = json!("baseline unavailable (>512 KiB)");
                }
            }
            row
        })
        .collect()
}

const RANGE_FIELDS: [&str; 3] = ["read_ranges", "unread_ranges", "partial_ranges"];

fn range_count(row: &Value) -> usize {
    RANGE_FIELDS
        .iter()
        .map(|key| row[*key].as_array().expect("coverage ranges").len())
        .sum()
}

// Split before fingerprinting so result_offset keeps counting rows, including
// across a resume. A different partition must invalidate the old cursor.
fn coverage_parts(mut row: Value, budget: usize, cost: impl Fn(&str) -> usize) -> Vec<Value> {
    if cost(&row.to_string()) <= budget {
        return vec![row];
    }
    let upper = range_count(&row) + 2;
    let ranges = RANGE_FIELDS.map(|key| {
        let items = row[key].as_array_mut().expect("coverage ranges");
        (key, std::mem::take(items))
    });
    row["part"] = json!(upper);
    row["parts"] = json!(upper);
    let mut parts = Vec::new();
    if cost(&row.to_string()) > budget && row.get("changed_envelope").is_some() {
        // At the smallest transport limit even the change summary can need
        // its own part. Keep the path and revision on every part.
        let envelope = row
            .as_object_mut()
            .expect("coverage row")
            .remove("changed_envelope");
        parts.push(json!({
            "path":row["path"], "rev":row["rev"], "changed_envelope":envelope,
            "read_ranges":[], "unread_ranges":[], "partial_ranges":[]
        }));
    }
    let largest = ranges
        .iter()
        .flat_map(|(_, items)| items)
        .map(|item| cost(&item.to_string()) + 2)
        .max()
        .unwrap_or(0);
    if largest > 0 && cost(&row.to_string()) + largest > budget {
        // Only repeat identity on continuations when the metadata would
        // displace an entire interval at the minimum wire budget.
        let continuation = json!({
            "path":row["path"], "rev":row["rev"], "part":upper, "parts":upper,
            "read_ranges":[], "unread_ranges":[], "partial_ranges":[]
        });
        parts.push(row);
        row = continuation;
    }
    let base = cost(&row.to_string());
    let mut current = row.clone();
    let mut used = base;
    for (key, items) in ranges {
        for item in items {
            // Charge a comma even on the first item in each array.
            let size = cost(&item.to_string()) + 2;
            if used > base && used + size > budget {
                parts.push(current);
                current = row.clone();
                used = base;
            }
            current[key]
                .as_array_mut()
                .expect("coverage ranges")
                .push(item);
            used += size;
        }
    }
    parts.push(current);
    let count = parts.len();
    for (index, part) in parts.iter_mut().enumerate() {
        part["part"] = json!(index + 1);
        part["parts"] = json!(count);
        // Long paths can leave just enough room for the change summary or
        // one range. An absent array in a split row contributes no entries.
        if cost(&part.to_string()) > budget {
            let fields = part.as_object_mut().expect("coverage part");
            for key in RANGE_FIELDS {
                if fields
                    .get(key)
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    fields.remove(key);
                }
            }
        }
    }
    parts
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
    let include_reads = request.resume || request.read_coverage;
    let read_rows = if include_reads {
        let session = agyrs_edits::resolve_session_id(&journal.root, request.session_id.as_deref());
        read_coverage_rows(journal, current, &session)
    } else {
        Vec::new()
    };
    let mut sections = vec![
        ("unknown", view.unknown),
        ("external", view.external),
        ("net", view.net),
        ("pre_existing", view.pre_existing),
        ("transactions", view.transactions),
    ];
    // Budget the largest possible row count and a full revision before partitioning.
    let other_rows: usize = sections.iter().map(|(_, rows)| rows.len()).sum();
    let max_reads = read_rows
        .iter()
        .map(|row| range_count(row) + 2)
        .sum::<usize>();
    let max_rows = other_rows + max_reads;
    let mut totals = json!({"rows":max_rows});
    for (name, rows) in &sections {
        totals[*name] = json!(rows.len());
    }
    if include_reads {
        totals["read_coverage"] = json!(max_reads);
    }
    let mut args = json!({"target":target,"result_offset":max_rows,"expected_rev":"000000000000","read_coverage":include_reads});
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
        "pre_existing":[],"transactions":[],"external":[],"net":[],"unknown":[],"read_coverage":[],"omitted":max_rows,
        "cursor":{"tool":"changes","arguments":args},
    });
    let room = if mcp_response {
        limit.saturating_sub(MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 24)
    } else {
        limit
    };
    // On narrow transports reserve space for a coverage header plus an interval.
    let minimum_body = if read_rows.is_empty() { 420 } else { 1024 };
    let compact = mcp_response && data.to_string().len() * 2 + minimum_body > room;
    if compact {
        data.as_object_mut().expect("changes page").remove("scope");
    }
    let cost = |text: &str| {
        text.len()
            + if compact || !mcp_response {
                0
            } else {
                json_string_encoded_len(text)
            }
    };
    if include_reads {
        // Coverage is the last section. On a coverage-only page, the earlier
        // sections are empty and can be omitted if the first part needs room.
        // Use the same partition for the resume sample and every detail page.
        let mut header = data.clone();
        if compact {
            for (name, _) in &sections {
                header.as_object_mut().expect("changes page").remove(*name);
            }
        }
        let part_budget = |page: &Value| room.saturating_sub(cost(&page.to_string()) + 24 + 2);
        let budget = part_budget(&header);
        let parts: Vec<_> = read_rows
            .into_iter()
            .flat_map(|row| coverage_parts(row, budget, cost))
            .collect();
        if compact
            && !request.resume
            && let Some(index) = request.result_offset.checked_sub(other_rows)
            && let Some(part) = parts.get(index)
            && cost(&part.to_string()) > part_budget(&data)
        {
            data = header;
        }
        totals["read_coverage"] = json!(parts.len());
        sections.push(("read_coverage", parts));
    }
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
    totals["rows"] = json!(total);
    data["totals"] = totals.clone();
    data["omitted"] = json!(total);
    data["cursor"]["arguments"]["result_offset"] = json!(total);
    data["cursor"]["arguments"]["expected_rev"] = json!(revision);
    let summary = format!(
        "[static] rows={total} unknown={} external={} net={} pre_existing={} transactions={} read_coverage={}",
        totals["unknown"],
        totals["external"],
        totals["net"],
        totals["pre_existing"],
        totals["transactions"],
        totals
            .get("read_coverage")
            .cloned()
            .unwrap_or(Value::from(0))
    );
    // A transaction preceding coverage must also be able to advance the cursor.
    let compact_detail = compact && !request.resume && max_reads > 0 && offset < total;
    let reserve = if compact && !compact_detail {
        summary.len() + 84
    } else {
        24
    };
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
    let text = if compact_detail && data.to_string().len() + summary.len() + 84 > room {
        tag.to_owned()
    } else if compact && data["cursor"].is_object() {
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
        "read_coverage",
    ];
    let fields = data.as_object().expect("changes page");
    let body = keys
        .iter()
        .copied()
        .filter(|key| fields.contains_key(*key))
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
