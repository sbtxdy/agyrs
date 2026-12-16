//! Strict inline MCP tool JSON schemas (zero `$ref`/`$defs`/`outputSchema`) shared by
//! Tier 6 MCP (`tools/list`) and CLI (`agyrs schema`) without cross-module coupling.
//! Keep schemas hand-authored inline; generators like `schemars` emit `$defs`/`$ref`/`anyOf`
//! that break MCP client compatibility.

use crate::shared::limits::{
    DEFAULT_JOB_WAIT_MS, DEFAULT_TIMEOUT_MS, FOREGROUND_MS, MAX_ABORT_TEXT_ITEMS,
    MAX_BATCH_COMMANDS, MAX_CONCURRENCY, MAX_CONTEXT_LINES, MAX_GRACEFUL_MS, MAX_JOB_WAIT_MS,
    MAX_MATCHES_CAP, MAX_PATTERN_LENGTH, MAX_PORT, MAX_STDIN_BYTES, MAX_TAIL_LINES, MAX_TIMEOUT_MS,
    MIN_TIMEOUT_MS, OUTPUT_CAP_BYTES, QUEUE_FLOOR_MS, RUNTIME_NAMES,
};
use crate::shared::tools::{
    MUTATING_ANNOTATIONS, MUTATING_OPEN_WORLD_ANNOTATIONS, READ_ONLY_ANNOTATIONS, ToolAnnotations,
    ToolFilter,
};
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

const DESC_MERGE_STDERR: &str = "Combine stderr into stdout.";
const DESC_STRIP_ANSI: &str = "Strip ANSI escapes (default true).";
const DESC_OUTPUT_ENC: &str = "Text decoding for both streams.";
const DESC_TAIL_LINES: &str = "Return only the last N lines.";
const DESC_FILTER_REGEX: &str = "RE2 regex line filter.";
const DESC_CONTEXT_LINES: &str = "Context lines around matches.";
const DESC_CASE_SENSITIVE: &str = "Case-sensitive matching (default true).";
const DESC_INCLUDE_CMD: &str = "Include the original command.";
const DESC_STDIN_FULL: &str = "UTF-8 stdin written then closed (<=1 MiB).";
const DESC_SHELL_FULL: &str = "Shell runtime: bash (default), pwsh, or python.";
const DESC_CWD_FULL: &str = "Working directory (absolute path).";

struct Obj(Map<String, Value>);

impl Obj {
    fn new() -> Self {
        Self(Map::new())
    }

    fn p(mut self, name: &str, val: Value) -> Self {
        self.0.insert(name.to_string(), val);
        self
    }

    fn verify_compact(self, desc: &str) -> Self {
        self.enm("verify_compact", &["always", "off", "on_fail"], desc)
    }

    fn bool(self, name: &str, desc: &str) -> Self {
        let val = if desc.is_empty() {
            json!({ "type": "boolean" })
        } else {
            json!({ "type": "boolean", "description": desc })
        };
        self.p(name, val)
    }

    fn str(self, name: &str, desc: &str) -> Self {
        let val = if desc.is_empty() {
            json!({ "type": "string" })
        } else {
            json!({ "type": "string", "description": desc })
        };
        self.p(name, val)
    }

    fn nonempty(self, name: &str, desc: &str) -> Self {
        self.p(
            name,
            json!({ "type": "string", "minLength": 1, "description": desc }),
        )
    }

    fn str_len(self, name: &str, min: usize, max: usize, desc: &str) -> Self {
        let val = if desc.is_empty() {
            json!({ "type": "string", "minLength": min, "maxLength": max })
        } else {
            json!({ "type": "string", "minLength": min, "maxLength": max, "description": desc })
        };
        self.p(name, val)
    }

    fn enm(self, name: &str, values: &[&str], desc: &str) -> Self {
        let val = if desc.is_empty() {
            json!({ "type": "string", "enum": values })
        } else {
            json!({ "type": "string", "enum": values, "description": desc })
        };
        self.p(name, val)
    }

    fn int(self, name: &str, min: u64, max: u64, desc: impl Into<String>) -> Self {
        let d = desc.into();
        let val = if d.is_empty() {
            json!({ "type": "integer", "minimum": min, "maximum": max })
        } else {
            json!({ "type": "integer", "minimum": min, "maximum": max, "description": d })
        };
        self.p(name, val)
    }

    fn int_min(self, name: &str, min: u64, desc: &str) -> Self {
        self.p(
            name,
            json!({ "type": "integer", "minimum": min, "description": desc }),
        )
    }

    fn stream(self) -> Self {
        self.enm("stream", &["stdout", "stderr", "both"], "Stream to read.")
    }

    fn offsets(self) -> Self {
        self.int_min("offset_bytes", 0, "Byte offset in stdout or merged stream.")
            .int_min("stderr_offset_bytes", 0, "Byte offset in stderr.")
    }

    fn timeout(self, desc: &str) -> Self {
        self.int("timeout_ms", MIN_TIMEOUT_MS, MAX_TIMEOUT_MS, desc)
    }

    fn exec_target(self, timeout_desc: &str) -> Self {
        self.nonempty("command", "Command text to execute.")
            .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
            .p(
                "stdin",
                json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": DESC_STDIN_FULL }),
            )
            .str("cwd", DESC_CWD_FULL)
            .timeout(timeout_desc)
            .bool("login", "Run bash as login shell (-lc).")
    }

    fn finish(self, desc: Option<&str>, required: &[&str]) -> Value {
        let mut obj = Map::new();
        obj.insert("type".to_string(), json!("object"));
        if let Some(d) = desc {
            obj.insert("description".to_string(), json!(d));
        }
        obj.insert("properties".to_string(), Value::Object(self.0));
        if !required.is_empty() {
            obj.insert("required".to_string(), json!(required));
        }
        obj.insert("additionalProperties".to_string(), Value::Bool(false));
        Value::Object(obj)
    }

    fn build(self) -> Value {
        self.finish(None, &[])
    }

    fn build_req(self, required: &[&str]) -> Value {
        self.finish(None, required)
    }

    fn build_desc(self, desc: &str) -> Value {
        self.finish(Some(desc), &[])
    }
}

fn prop_arr(min: usize, max: usize, items: Value, desc: &str) -> Value {
    json!({
        "type": "array",
        "minItems": min,
        "maxItems": max,
        "items": items,
        "description": desc,
    })
}

fn exec_options_schema() -> Value {
    Obj::new()
        .int("tail_bytes", 1, OUTPUT_CAP_BYTES as u64, "Max trailing bytes.")
        .int("tail_lines", 1, MAX_TAIL_LINES as u64, DESC_TAIL_LINES)
        .str_len("filter_regex", 1, MAX_PATTERN_LENGTH, DESC_FILTER_REGEX)
        .int(
            "context_lines",
            0,
            MAX_CONTEXT_LINES as u64,
            DESC_CONTEXT_LINES,
        )
        .bool("case_sensitive", DESC_CASE_SENSITIVE)
        .bool("strip_ansi", DESC_STRIP_ANSI)
        .int(
            "max_output_bytes",
            1,
            OUTPUT_CAP_BYTES as u64,
            "Max leading bytes.",
        )
        .bool("merge_stderr", DESC_MERGE_STDERR)
        .enm(
            "verify_compact",
            &["auto", "always", "off", "on_fail"],
            "Auto summarizes large build logs with log_id. Use off for raw previews. Forced modes exclude filter_regex/tail_*.",
        )
        .bool(
            "digest",
            "Data summary + log_id. Excludes forced verify_compact, filter_regex and tail_*.",
        )
        .enm(
            "encoding",
            &["auto", "utf-16le", "gb18030"],
            DESC_OUTPUT_ENC,
        )
        .build_desc(&format!("Per-stream output preview limits (1-{OUTPUT_CAP_BYTES} B)."))
}

fn exec_options_schema_compact() -> Value {
    let mut schema = exec_options_schema();
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "description".to_string(),
            json!("Per-item option overrides (same fields as top-level options)."),
        );
        if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
            for val in props.values_mut() {
                if let Some(prop_obj) = val.as_object_mut() {
                    prop_obj.remove("description");
                }
            }
        }
    }
    schema
}

fn job_start_options_schema() -> Value {
    Obj::new()
        .bool("merge_stderr", DESC_MERGE_STDERR)
        .bool("strip_ansi", DESC_STRIP_ANSI)
        .enm(
            "encoding",
            &["auto", "utf-16le", "gb18030"],
            DESC_OUTPUT_ENC,
        )
        .build_desc("Stream capture and decoding options.")
}

fn log_options_schema() -> Value {
    Obj::new()
        .int_min("visible_offset_bytes", 0, "Rendered stdout line cursor.")
        .int_min(
            "stderr_visible_offset_bytes",
            0,
            "Rendered stderr line cursor.",
        )
        .int(
            "tail_bytes",
            1,
            OUTPUT_CAP_BYTES as u64,
            "Max trailing or page bytes.",
        )
        .int("tail_lines", 1, MAX_TAIL_LINES as u64, DESC_TAIL_LINES)
        .str_len(
            "filter_regex",
            1,
            MAX_PATTERN_LENGTH,
            "RE2 regex filter (scans forward from offset 0 unless tail_* is set).",
        )
        .int(
            "context_lines",
            0,
            MAX_CONTEXT_LINES as u64,
            DESC_CONTEXT_LINES,
        )
        .bool("case_sensitive", DESC_CASE_SENSITIVE)
        .bool("strip_ansi", DESC_STRIP_ANSI)
        .enm(
            "encoding",
            &["auto", "utf-16le", "gb18030"],
            DESC_OUTPUT_ENC,
        )
        .int(
            "max_matches",
            1,
            MAX_MATCHES_CAP as u64,
            "Max regex matches to return (default 100).",
        )
        .verify_compact("Compact build/test summary + first error (excludes filter_regex/tail_*).")
        .bool(
            "digest",
            "JSON/CSV/text summary (excludes verify_compact/filter_regex/tail_*/offsets).",
        )
        .build_desc("Byte paging, tailing, or RE2 filtering options.")
}

fn readiness_schema(include_wait_ms: bool, compact: bool, desc: &str) -> Value {
    let pick = |l: &'static str| if compact { "" } else { l };
    let abort_item = json!({ "type": "string", "minLength": 1, "maxLength": MAX_PATTERN_LENGTH });
    let mut obj = Obj::new()
        .str_len("text", 1, MAX_PATTERN_LENGTH, pick("Literal or RE2 readiness marker."))
        .int("port", 1, u64::from(MAX_PORT), pick("TCP port owned by the job."))
        .p(
            "abort_on_text",
            if compact {
                json!({ "type": "array", "minItems": 1, "maxItems": MAX_ABORT_TEXT_ITEMS, "items": abort_item })
            } else {
                prop_arr(1, MAX_ABORT_TEXT_ITEMS, abort_item, "Markers that abort waiting early.")
            },
        )
        .bool(
            "abort_on_error",
            pick("Abort early on first build, test, or panic error."),
        )
        .bool("line_end", pick("Match a full line."))
        .bool("regex", pick("Interpret text as an RE2 regex."))
        .enm("stream", &["stdout", "stderr", "both"], pick("Stream to watch."))
        .bool("case_sensitive", pick(DESC_CASE_SENSITIVE));
    if include_wait_ms {
        obj = obj.int(
            "wait_ms",
            1,
            MAX_JOB_WAIT_MS,
            format!("Max wait in ms (default {DEFAULT_JOB_WAIT_MS})."),
        );
    }
    obj.build_desc(desc)
}

fn tool_entry(
    name: &str,
    title: &str,
    description: impl Into<String>,
    annotations: ToolAnnotations,
    input_schema: Value,
) -> Value {
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(name));
    obj.insert("title".to_string(), json!(title));
    obj.insert("description".to_string(), json!(description.into()));
    obj.insert("inputSchema".to_string(), input_schema);
    obj.insert(
        "annotations".to_string(),
        serde_json::to_value(annotations).expect("valid ToolAnnotations"),
    );
    Value::Object(obj)
}

/// Build base MCP `tools/list` definitions for all shell tools (without `_meta`, applied per [`ToolFilter`]).
fn build_base_tool_definitions() -> Vec<Value> {
    let fg_timeout_desc = format!(
        "Timeout in ms (default {DEFAULT_TIMEOUT_MS}); handoff keeps only explicit timeouts."
    );
    let wait_ms_desc =
        format!("Max wait in ms (default {DEFAULT_JOB_WAIT_MS}); job continues on timeout.");

    const NODE_ID_PATTERN: &str = "^[A-Za-z_][A-Za-z0-9_]*$";
    let node_id_item =
        json!({ "type": "string", "minLength": 1, "maxLength": 32, "pattern": NODE_ID_PATTERN });
    let batch_item = Obj::new()
        .p(
            "id",
            json!({
                "type": "string",
                "minLength": 1,
                "maxLength": 32,
                "pattern": NODE_ID_PATTERN,
                "description": "OUT_<id> up to 16KiB each, 24KiB total. FILE_<id> over 4KiB, on overflow or raw_file. In pwsh use $env:OUT_<id>/$env:FILE_<id>.",
            }),
        )
        .bool("raw_file", "Always export raw stdout path as FILE_<id> (pwsh: $env:FILE_<id>).")
        .p("mutex", json!({
            "type": "string", "minLength": 1, "maxLength": 32, "pattern": NODE_ID_PATTERN,
            "description": "Equal tags serialize ready items in this batch through exit (case-insensitive).",
        }))
        .int("reserve_output_bytes", 1, OUTPUT_CAP_BYTES as u64, "Prioritize this preview within the batch cap. Check reserve_shortfall_bytes.")
        .str_len("name", 1, 64, "Display label.")
        .nonempty("command", "Shell command.")
        .nonempty("program", "Local .exe/.cmd/.bat by absolute path or PATH. Omit shell/login at both levels.")
        .p("args", json!({"type":"array", "items":{"type":"string"}, "description":"Literal argv for program, [] if none."}))
        .p(
            "stdin",
            json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": "Per-item UTF-8 stdin (closed after write)." }),
        )
        .str("cwd", "Working directory override.")
        .enm("shell", &RUNTIME_NAMES, "Shell runtime override.")
        .timeout("Timeout in ms for this item.")
        .bool("login", "Run bash as login shell (-lc).")
        .p("options", exec_options_schema_compact())
        .p(
            "after",
            prop_arr(
                1,
                MAX_BATCH_COMMANDS - 1,
                node_id_item.clone(),
                "Wait for these node IDs to succeed.",
            ),
        )
        .p(
            "after_any",
            prop_arr(
                1,
                MAX_BATCH_COMMANDS - 1,
                node_id_item.clone(),
                "Wait for these node IDs to settle.",
            ),
        )
        .p(
            "inputs",
            prop_arr(0, MAX_BATCH_COMMANDS - 1, node_id_item, "Require complete stdout by ID (nonzero OK); default: OUT_/FILE_ references in after/after_any. [] disables."),
        )
        .bool("finally", "Run after all ordinary nodes despite fail_fast; not on cancel, deadline or handoff. No after.")
        .build();
    let batch_commands = json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_BATCH_COMMANDS,
        "description": "Each item uses command or program + args. Item fields override defaults.",
        "items": batch_item,
    });

    vec![
        tool_entry(
            "exec",
            "Run foreground command",
            "Run command or program + args. Use job_wait/log_read after handoff.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .exec_target(&fg_timeout_desc)
                .nonempty("program", "Local .exe/.cmd/.bat by absolute path or PATH, including WinGet links. No shell/login or wrappers.")
                .bool("verify_record", "Record check on exit.")
                .p("args", json!({"type":"array", "items":{"type":"string"}, "description":"Literal argv for program, [] if none."}))
                .p("options", exec_options_schema())
                .int(
                    "foreground_wait_ms",
                    0,
                    FOREGROUND_MS,
                    "Max wait in ms before handing off as job_id.",
                )
                .build(),
        ),
        tool_entry(
            "exec_batch",
            "Run batch commands",
            "Supply 1-16 commands (8 concurrent, DAG via OUT_<id>/FILE_<id>) or result_cursor alone. Failures set ok=false with failure_summary.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .p("commands", batch_commands)
                .nonempty("resume_id", "Replay the original batch after exits. Only unstarted nodes run.")
                .str_len("result_cursor", 32, 32, "Read the next receipt page without rerunning commands. Supply alone.")
                .int(
                    "concurrency",
                    1,
                    MAX_CONCURRENCY as u64,
                    "Max concurrent commands.",
                )
                .bool("omit_passing_output", "Omit output on passing items (keeps log_id).")
                .bool("fail_fast", "Abort running items and skip remaining ones after a failure.")
                .int(
                    "foreground_wait_ms",
                    QUEUE_FLOOR_MS + 1,
                    FOREGROUND_MS,
                    "Shared foreground wait budget in ms.",
                )
                .str("cwd", DESC_CWD_FULL)
                .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
                .timeout(&fg_timeout_desc)
                .bool("login", "Run bash as login shell (-lc).")
                .p("options", exec_options_schema())
                .build(),
        ),
        tool_entry(
            "job_start",
            "Start background job",
            "Start a background job returning job_id, with optional text/port readiness wait.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .exec_target("Timeout in ms (omit for unlimited).")
                .p("options", job_start_options_schema())
                .p(
                    "ready",
                    readiness_schema(true, false, "Optional startup text or port readiness check."),
                )
                .build_req(&["command"]),
        ),
        tool_entry(
            "log_read",
            "Read log",
            "Read a snapshot, byte page, tail, or RE2 matches by job_id or log_id.",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Target job ID.")
                .nonempty("log_id", "Retained log ID.")
                .bool("failure_context", "Error context. One ID, optional options.encoding.")
                .stream()
                .offsets()
                .p("options", log_options_schema())
                .bool("include_command", DESC_INCLUDE_CMD)
                .bool("include_output", "Include captured output (default true).")
                .build(),
        ),
        tool_entry(
            "job_wait",
            "Wait for job",
            "Wait for exit, new output, or readiness (use log_read for snapshots and paging).",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Target job ID.")
                .p("job_ids", prop_arr(1, MAX_BATCH_COMMANDS, json!({"type":"string","minLength":1,"maxLength":128}), "Distinct IDs instead of job_id. Exit status only, with mode and wait_ms."))
                .enm("mode", &["any", "all"], "For job_ids, wait for any or all (default) exits.")
                .int("wait_ms", 1, MAX_JOB_WAIT_MS, wait_ms_desc)
                .offsets()
                .p(
                    "ready",
                    readiness_schema(false, true, "Text/port readiness; aborts early on exit, abort_on_error, or abort_on_text."),
                )
                .bool("wait_for_output", "Wait for new output written after this call begins.")
                .bool(
                    "include_output",
                    "Include output (defaults to true unless ready is set; auto-tails on fail/timeout).",
                )
                .verify_compact("Compact summary and first-error context for exited build/test logs.")
                .build(),
        ),
        tool_entry(
            "job_list",
            "List jobs",
            "List session jobs and active counts.",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .enm(
                    "status",
                    &["running", "completed", "failed", "all"],
                    "Filter by status.",
                )
                .str("cwd", "Filter by working directory.")
                .bool("include_logs", "Include retained logs.")
                .build(),
        ),
        tool_entry(
            "job_kill",
            "Stop job tree",
            "Stop a job process tree (graceful_ms tries soft stop; discard frees metadata and logs).",
            MUTATING_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Target job ID.")
                .p(
                    "job_ids",
                    prop_arr(
                        1,
                        MAX_BATCH_COMMANDS,
                        json!({ "type": "string", "minLength": 1 }),
                        "Distinct job IDs to stop.",
                    ),
                )
                .int("graceful_ms", 0, MAX_GRACEFUL_MS, "Graceful wait in ms before force kill.")
                .bool("discard", "Free job metadata and spill logs.")
                .build(),
        ),
        tool_entry(
            "job_write",
            "Write to job stdin",
            "Send UTF-8 input or EOF to an interactive job in this session. Check bytes_written before retrying.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .str_len("job_id", 1, 128, "Target job ID.")
                .str_len("stdin", 0, MAX_STDIN_BYTES, "Up to 1 MiB. Include any newline.")
                .bool("close_stdin", "Send EOF after the input. Required if input is empty.")
                .int("timeout_ms", 1, MAX_JOB_WAIT_MS, format!("Write timeout in ms (default {DEFAULT_JOB_WAIT_MS})."))
                .build_req(&["job_id"]),
        ),
    ]
}

static BASE_TOOL_DEFINITIONS: LazyLock<Vec<Value>> = LazyLock::new(build_base_tool_definitions);
static DEFAULT_TOOL_DEFINITIONS: LazyLock<Vec<Value>> =
    LazyLock::new(|| tool_definitions_for(&ToolFilter::default()));

/// Return JSON definitions for the tools enabled by `filter`, annotating `_meta.anthropic/alwaysLoad`
/// according to `filter.is_eager`.
pub fn tool_definitions_for(filter: &ToolFilter) -> Vec<Value> {
    filter
        .enabled_tools()
        .iter()
        .filter_map(|name| tool_definition_for(name, filter))
        .collect()
}

/// Build the same capability-specific schema for the shell server and the unified registry.
pub fn tool_definition_for(name: &str, filter: &ToolFilter) -> Option<Value> {
    if !filter.is_enabled(name) {
        return None;
    }
    let mut tool = BASE_TOOL_DEFINITIONS
        .iter()
        .find(|tool| tool["name"] == name)?
        .clone();
    if filter.is_eager(name) {
        tool["_meta"] = json!({"anthropic/alwaysLoad": true});
    }
    if name == "job_start" && filter.is_enabled("job_write") {
        let props = &mut tool["inputSchema"]["properties"];
        props["interactive"] = json!({
            "type": "boolean",
            "description": "Keep stdin open for job_write (default false)."
        });
        props["stdin"]["description"] =
            json!("Initial UTF-8 input (<=1 MiB). Closed unless interactive.");
    }
    if !filter.is_enabled("job_wait") && matches!(name, "exec" | "exec_batch") {
        let props = &mut tool["inputSchema"]["properties"];
        props.as_object_mut()?.remove("foreground_wait_ms");
        props["timeout_ms"]["maximum"] = json!(FOREGROUND_MS);
        props["timeout_ms"]["description"] = json!(format!(
            "Timeout in ms, synchronous call limit {FOREGROUND_MS} (default {DEFAULT_TIMEOUT_MS})."
        ));
        if name == "exec_batch" {
            let item = &mut props["commands"]["items"]["properties"];
            item["timeout_ms"]["maximum"] = json!(FOREGROUND_MS);
            item["finally"]["description"] = json!(
                "Run after ordinary nodes despite fail_fast. Skipped on cancellation or deadline. No after."
            );
        } else {
            tool["description"] = json!("Run command or program + args synchronously.");
        }
    }
    if !filter.is_enabled("log_read") {
        if matches!(name, "exec" | "exec_batch") {
            let props = &mut tool["inputSchema"]["properties"];
            let options = &mut props["options"]["properties"];
            options["verify_compact"]["description"] = json!(
                "Build/test summary. Auto disabled without log access. Forced modes exclude filters/tails."
            );
            options["digest"]["description"] =
                json!("JSON/CSV/text summary (excludes verify_compact/filter_regex/tail_*).");
            if name == "exec_batch" {
                props["omit_passing_output"]["description"] =
                    json!("Omit output on passing items.");
            }
        }
        match name {
            "exec" if filter.is_enabled("job_wait") => {
                tool["description"] = json!(
                    "Run shell command or native program + args. Use job_wait after handoff."
                );
            }
            "job_wait" => tool["description"] = json!("Wait for exit, new output, or readiness."),
            _ => {}
        }
    }
    Some(tool)
}

/// Return the cached JSON definitions for all shell MCP tools using the default eager set.
pub fn tool_definitions() -> Vec<Value> {
    DEFAULT_TOOL_DEFINITIONS.clone()
}

/// Look up a single MCP tool definition by its canonical name (using the default eager set).
pub fn tool_definition_by_name(name: &str) -> Option<Value> {
    DEFAULT_TOOL_DEFINITIONS
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .cloned()
}
/// Reject v3 shell parameter names with actionable v4.0.0 migration hints before strict Serde parsing.
pub(crate) fn reject_v3_legacy_keys(val: &Value) -> Result<(), String> {
    let check_obj = |obj: &Map<String, Value>| -> Result<(), String> {
        if obj.contains_key("output_encoding") {
            return Err(
                "unknown field 'output_encoding' (removed in v4.0.0; did you mean 'encoding'?)"
                    .to_string(),
            );
        }
        if obj.contains_key("case_insensitive") {
            return Err(
                "unknown field 'case_insensitive' (removed in v4.0.0; did you mean 'case_sensitive'?)"
                    .to_string(),
            );
        }
        Ok(())
    };
    if let Some(root) = val.as_object() {
        check_obj(root)?;
        for nested in ["options", "ready"] {
            if let Some(obj) = root.get(nested).and_then(Value::as_object) {
                check_obj(obj)?;
            }
        }
        if let Some(commands) = root.get("commands").and_then(Value::as_array) {
            for item in commands {
                if let Some(obj) = item.as_object() {
                    check_obj(obj)?;
                    if let Some(opts) = obj.get("options").and_then(Value::as_object) {
                        check_obj(opts)?;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::tools::TOOL_NAMES;

    #[test]
    fn looks_up_all_canonical_tool_definitions_by_name() {
        for name in TOOL_NAMES {
            let def = tool_definition_by_name(name).expect("canonical tool must exist");
            assert_eq!(def["name"], json!(name));
            assert!(def["inputSchema"].is_object());
        }
        assert!(tool_definition_by_name("unknown_tool").is_none());
        assert!(tool_definition_by_name("doctor").is_none());

        let job_wait = tool_definition_by_name("job_wait").expect("job_wait must exist");
        assert_eq!(
            job_wait["inputSchema"]["properties"]["include_output"]["description"],
            json!(
                "Include output (defaults to true unless ready is set; auto-tails on fail/timeout)."
            )
        );
    }

    #[test]
    fn handoff_schema_tracks_wait_and_log_capabilities_independently() {
        for tools in [
            "exec,exec_batch",
            "exec,exec_batch,job_wait",
            "exec,exec_batch,job_wait,log_read",
        ] {
            let filter = ToolFilter::parse(Some(tools), None).unwrap();
            let wait = filter.is_enabled("job_wait");
            for def in tool_definitions_for(&filter) {
                let wire = def.to_string();
                if !filter.is_enabled("log_read") {
                    assert!(!wire.contains("log_read"), "{wire}");
                    assert!(!wire.contains("log_id"), "{wire}");
                }
                if !matches!(def["name"].as_str(), Some("exec" | "exec_batch")) {
                    continue;
                }
                let props = &def["inputSchema"]["properties"];
                assert_eq!(props.get("foreground_wait_ms").is_some(), wait);
                let cap = if wait { MAX_TIMEOUT_MS } else { FOREGROUND_MS };
                assert_eq!(props["timeout_ms"]["maximum"], cap);
                if let Some(commands) = props.get("commands") {
                    assert_eq!(
                        commands["items"]["properties"]["timeout_ms"]["maximum"],
                        cap
                    );
                }
                if !wait {
                    assert!(
                        !wire.contains("handoff") && !wire.contains("job_wait"),
                        "{wire}"
                    );
                    assert!(wire.contains("synchronous"), "{wire}");
                }
            }
        }
    }

    #[test]
    fn exec_batch_item_options_omits_nested_descriptions_while_preserving_constraints() {
        let exec_def = tool_definition_by_name("exec").expect("exec must exist");
        let batch_def = tool_definition_by_name("exec_batch").expect("exec_batch must exist");

        let full_props = exec_def["inputSchema"]["properties"]["options"]["properties"]
            .as_object()
            .expect("exec options properties");
        let top_batch_props = batch_def["inputSchema"]["properties"]["options"]["properties"]
            .as_object()
            .expect("exec_batch top-level options properties");
        assert_eq!(top_batch_props, full_props);

        let item_opts =
            &batch_def["inputSchema"]["properties"]["commands"]["items"]["properties"]["options"];
        assert_eq!(item_opts["additionalProperties"], json!(false));
        let compact_props = item_opts["properties"]
            .as_object()
            .expect("commands[].options properties");
        assert_eq!(compact_props.len(), full_props.len());
        for (key, full_val) in full_props {
            let compact_val = compact_props.get(key).expect("same option key");
            let mut stripped = full_val.clone();
            stripped.as_object_mut().unwrap().remove("description");
            assert_eq!(compact_val, &stripped, "mismatch for key {key}");
            assert!(compact_val.get("description").is_none());
        }
    }

    #[test]
    fn exec_batch_dag_node_ids_enforce_identifier_pattern() {
        const EXPECTED_PATTERN: &str = "^[A-Za-z_][A-Za-z0-9_]*$";
        let batch_def = tool_definition_by_name("exec_batch").expect("exec_batch must exist");
        let item_props = &batch_def["inputSchema"]["properties"]["commands"]["items"]["properties"];
        assert_eq!(item_props["id"]["pattern"], json!(EXPECTED_PATTERN));
        for field in ["type", "pattern", "minLength", "maxLength"] {
            assert_eq!(item_props["mutex"][field], item_props["id"][field]);
        }
        assert_eq!(
            item_props["after"]["items"]["pattern"],
            json!(EXPECTED_PATTERN)
        );
        assert_eq!(
            item_props["after_any"]["items"]["pattern"],
            json!(EXPECTED_PATTERN)
        );
        assert_eq!(
            item_props["inputs"]["items"]["pattern"],
            json!(EXPECTED_PATTERN)
        );
        assert_eq!(item_props["inputs"]["minItems"], 0);
        assert_eq!(item_props["finally"]["type"], "boolean");
        let id_desc = item_props["id"]["description"]
            .as_str()
            .expect("id description");
        assert!(
            id_desc.contains("OUT_<id>")
                && id_desc.contains("FILE_<id>")
                && id_desc.contains("4KiB")
                && id_desc.contains("$env:OUT_<id>")
                && id_desc.contains("$env:FILE_<id>"),
            "unexpected id description: {id_desc}"
        );
        let raw_file_desc = item_props["raw_file"]["description"]
            .as_str()
            .expect("raw_file description");
        assert!(
            raw_file_desc.contains("FILE_<id>") && raw_file_desc.contains("$env:FILE_<id>"),
            "unexpected raw_file description: {raw_file_desc}"
        );
    }
}
