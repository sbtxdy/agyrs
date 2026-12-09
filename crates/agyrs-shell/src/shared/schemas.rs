//! Strict inline MCP tool JSON schemas (zero `$ref`/`$defs`/`outputSchema`) shared by
//! Tier 6 MCP (`tools/list`) and CLI (`agyrs-shell schema`) without cross-module coupling.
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

const DESC_MERGE_STDERR: &str = "Merge stderr.";
const DESC_STRIP_ANSI: &str = "Strip ANSI (default true).";
const DESC_OUTPUT_ENC: &str = "Decoder for both streams.";
const DESC_TAIL_LINES: &str = "Last N lines.";
const DESC_FILTER_REGEX: &str = "RE2 filter.";
const DESC_CONTEXT_LINES: &str = "Context lines.";
const DESC_CASE_SENSITIVE: &str = "Case-sensitive (default true).";
const DESC_INCLUDE_CMD: &str = "Include command.";
const DESC_STDIN_FULL: &str = "UTF-8 stdin (<=1 MiB, closed after write).";
const DESC_SHELL_FULL: &str = "bash (default)|pwsh|python (Windows).";
const DESC_CWD_FULL: &str = "Working dir (abs path).";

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
        self.p(
            "verify_compact",
            json!({"enum": [true, false, "on_fail"], "description": desc}),
        )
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
        self.enm("stream", &["stdout", "stderr", "both"], "Stream.")
    }

    fn offsets(self) -> Self {
        self.int_min("offset_bytes", 0, "Stdout/merged offset.")
            .int_min("stderr_offset_bytes", 0, "Stderr offset.")
    }

    fn timeout(self, desc: &str) -> Self {
        self.int("timeout_ms", MIN_TIMEOUT_MS, MAX_TIMEOUT_MS, desc)
    }

    fn exec_target(self, timeout_desc: &str) -> Self {
        self.nonempty("command", "Source.")
            .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
            .p(
                "stdin",
                json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": DESC_STDIN_FULL }),
            )
            .str("cwd", DESC_CWD_FULL)
            .timeout(timeout_desc)
            .bool("login", "Bash login (-lc).")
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
        .int(
            "tail_bytes",
            1,
            OUTPUT_CAP_BYTES as u64,
            "Tail bytes.",
        )
        .int(
            "tail_lines",
            1,
            MAX_TAIL_LINES as u64,
            DESC_TAIL_LINES,
        )
        .str_len(
            "filter_regex",
            1,
            MAX_PATTERN_LENGTH,
            DESC_FILTER_REGEX,
        )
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
            "Head bytes.",
        )
        .bool("merge_stderr", DESC_MERGE_STDERR)
        .verify_compact("Compact build/test logs + first-error context (keeps log_id; excludes filter_regex/tail_*).")
        .bool(
            "digest",
            "Structure digest for JSON/CSV/text (keeps log_id; excludes verify_compact/filter_regex/tail_*).",
        )
        .enm("encoding", &["auto", "utf-16le", "gb18030"], DESC_OUTPUT_ENC)
        .build_desc(&format!("Per-stream preview (1-{OUTPUT_CAP_BYTES} B)."))
}

fn exec_options_schema_compact() -> Value {
    let mut schema = exec_options_schema();
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "description".to_string(),
            json!("Item overrides (same fields as top-level options)."),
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
        .build_desc("Capture/decoding options.")
}

fn log_options_schema() -> Value {
    Obj::new()
        .int("tail_bytes", 1, OUTPUT_CAP_BYTES as u64, "Tail/page bytes.")
        .int("tail_lines", 1, MAX_TAIL_LINES as u64, DESC_TAIL_LINES)
        .str_len(
            "filter_regex",
            1,
            MAX_PATTERN_LENGTH,
            "RE2 filter (forward from 0 unless tail_* set).",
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
            "Max matches (default 100).",
        )
        .verify_compact(
            "Compact build/test logs + first-error context (excludes filter_regex/tail_*).",
        )
        .bool(
            "digest",
            "Structure digest for JSON/CSV/text (excludes verify_compact/filter_regex/tail_*/offsets).",
        )
        .build_desc("Byte page, tail, or RE2 filter.")
}

fn readiness_schema(include_wait_ms: bool, compact: bool, desc: &str) -> Value {
    let pick = |l: &'static str| if compact { "" } else { l };
    let abort_item = json!({ "type": "string", "minLength": 1, "maxLength": MAX_PATTERN_LENGTH });
    let mut obj = Obj::new()
        .str_len("text", 1, MAX_PATTERN_LENGTH, pick("Literal or RE2 marker."))
        .int("port", 1, u64::from(MAX_PORT), pick("Owned TCP port."))
        .p(
            "abort_on_text",
            if compact {
                json!({ "type": "array", "minItems": 1, "maxItems": MAX_ABORT_TEXT_ITEMS, "items": abort_item })
            } else {
                prop_arr(1, MAX_ABORT_TEXT_ITEMS, abort_item, "Abort markers.")
            },
        )
        .bool(
            "abort_on_error",
            pick("Abort on first build/test/panic error."),
        )
        .bool("line_end", pick("Match full line."))
        .bool("regex", pick("RE2 mode."))
        .enm("stream", &["stdout", "stderr", "both"], pick("Stream."))
        .bool("case_sensitive", pick(DESC_CASE_SENSITIVE));
    if include_wait_ms {
        obj = obj.int(
            "wait_ms",
            1,
            MAX_JOB_WAIT_MS,
            format!("Wait ms (default {DEFAULT_JOB_WAIT_MS})."),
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

/// Build base MCP `tools/list` definitions for all seven tools (without `_meta`, applied per [`ToolFilter`]).
fn build_base_tool_definitions() -> Vec<Value> {
    let fg_timeout_desc = format!(
        "Lifetime ms (default {DEFAULT_TIMEOUT_MS}). Handoff keeps only explicit timeouts."
    );
    let wait_ms_desc =
        format!("Wait ms (default {DEFAULT_JOB_WAIT_MS}); job continues on timeout.");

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
                "description": "Node ID ($OUT_<id>/$FILE_<id>).",
            }),
        )
        .bool("raw_file", "Raw stdout in FILE_<id>.")
        .str_len("name", 1, 64, "Label.")
        .nonempty("command", "Source.")
        .p(
            "stdin",
            json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": "Item UTF-8 stdin (closed after write)." }),
        )
        .str("cwd", "Item cwd override.")
        .enm("shell", &RUNTIME_NAMES, "Item shell override.")
        .timeout("Item lifetime ms.")
        .bool("login", "Item bash login.")
        .p("options", exec_options_schema_compact())
        .p(
            "after",
            prop_arr(
                1,
                MAX_BATCH_COMMANDS - 1,
                node_id_item.clone(),
                "Wait for succeeded IDs.",
            ),
        )
        .p(
            "after_any",
            prop_arr(
                1,
                MAX_BATCH_COMMANDS - 1,
                node_id_item,
                "Wait for settled IDs.",
            ),
        )
        .build_req(&["command"]);
    let batch_commands = json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_BATCH_COMMANDS,
        "description": "Commands (optional DAG); item fields override defaults.",
        "items": batch_item,
    });

    vec![
        tool_entry(
            "exec",
            "Run foreground command",
            "Run in a fresh shell. For builds use options.verify_compact (keeps log_id). On handoff use job_wait/log_read.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .exec_target(&fg_timeout_desc)
                .p("options", exec_options_schema())
                .int(
                    "foreground_wait_ms",
                    0,
                    FOREGROUND_MS,
                    "Foreground wait ms before handoff as job_id.",
                )
                .build_req(&["command"]),
        ),
        tool_entry(
            "exec_batch",
            "Run batch commands",
            "Run 1-16 commands (concurrency 8, optional DAG via $OUT_<id>/$FILE_<id>). Failures set ok=false + failure_summary.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .p("commands", batch_commands)
                .int(
                    "concurrency",
                    1,
                    MAX_CONCURRENCY as u64,
                    "Max concurrent commands.",
                )
                .bool("omit_passing_output", "Omit passing output (keeps log_id).")
                .bool("fail_fast", "Abort in-flight & skip remaining items after a failure.")
                .int(
                    "foreground_wait_ms",
                    QUEUE_FLOOR_MS + 1,
                    FOREGROUND_MS,
                    "Shared wait budget ms.",
                )
                .str("cwd", DESC_CWD_FULL)
                .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
                .timeout(&fg_timeout_desc)
                .bool("login", "Bash login (-lc).")
                .p("options", exec_options_schema())
                .build_req(&["commands"]),
        ),
        tool_entry(
            "job_start",
            "Start background job",
            "Start background job returning job_id; optional text/port wait.",
            MUTATING_OPEN_WORLD_ANNOTATIONS,
            Obj::new()
                .exec_target("Lifetime ms (omit for unlimited).")
                .p("options", job_start_options_schema())
                .p(
                    "ready",
                    readiness_schema(true, false, "Startup text/port wait."),
                )
                .build_req(&["command"]),
        ),
        tool_entry(
            "log_read",
            "Read log",
            "Read a snapshot, byte page, tail or RE2 matches by job_id or log_id.",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Job ID.")
                .nonempty("log_id", "Retained log ID.")
                .stream()
                .offsets()
                .p("options", log_options_schema())
                .bool("include_command", DESC_INCLUDE_CMD)
                .bool("include_output", "Include output (default true).")
                .build(),
        ),
        tool_entry(
            "job_wait",
            "Wait for job",
            "Wait for exit, output, or readiness (use log_read for snapshots/paging).",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Job ID.")
                .int("wait_ms", 1, MAX_JOB_WAIT_MS, wait_ms_desc)
                .offsets()
                .p(
                    "ready",
                    readiness_schema(false, true, "Text/port readiness; aborts early on exit or abort_on_error/abort_on_text."),
                )
                .bool("wait_for_output", "Wait for output written after this call begins.")
                .bool(
                    "include_output",
                    "Include output (default !ready; auto-tail on fail/timeout).",
                )
                .verify_compact("Compact exited build/test logs + first-error context.")
                .build_req(&["job_id"]),
        ),
        tool_entry(
            "job_list",
            "List jobs",
            "List session jobs and totals.",
            READ_ONLY_ANNOTATIONS,
            Obj::new()
                .enm(
                    "status",
                    &["running", "completed", "failed", "all"],
                    "Status filter.",
                )
                .str("cwd", "Cwd filter.")
                .bool("include_logs", "Include retained logs.")
                .build(),
        ),
        tool_entry(
            "job_kill",
            "Stop job tree",
            "Stop job tree (graceful_ms tries soft stop; discard frees metadata/spills).",
            MUTATING_ANNOTATIONS,
            Obj::new()
                .nonempty("job_id", "Job ID.")
                .p(
                    "job_ids",
                    prop_arr(
                        1,
                        MAX_BATCH_COMMANDS,
                        json!({ "type": "string", "minLength": 1 }),
                        "Distinct job IDs.",
                    ),
                )
                .int("graceful_ms", 0, MAX_GRACEFUL_MS, "Graceful wait ms.")
                .bool("discard", "Free metadata/spills.")
                .build(),
        ),
    ]
}

static BASE_TOOL_DEFINITIONS: LazyLock<Vec<Value>> = LazyLock::new(build_base_tool_definitions);
static DEFAULT_TOOL_DEFINITIONS: LazyLock<Vec<Value>> =
    LazyLock::new(|| tool_definitions_for(&ToolFilter::default()));

/// Return JSON definitions for the tools enabled by `filter`, annotating `_meta.anthropic/alwaysLoad`
/// according to `filter.is_eager`.
pub fn tool_definitions_for(filter: &ToolFilter) -> Vec<Value> {
    BASE_TOOL_DEFINITIONS
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            if !filter.is_enabled(name) {
                return None;
            }
            let mut copy = tool.clone();
            if filter.is_eager(name)
                && let Some(obj) = copy.as_object_mut()
            {
                obj.insert("_meta".to_string(), json!({ "anthropic/alwaysLoad": true }));
            }
            Some(copy)
        })
        .collect()
}

/// Return the cached JSON definitions for all seven MCP tools using the default eager set.
pub fn tool_definitions() -> Vec<Value> {
    DEFAULT_TOOL_DEFINITIONS.clone()
}

/// Pre-serialize the `{"tools":[...]}` JSON object string for a session's [`ToolFilter`].
pub fn tool_definitions_result_json_for(filter: &ToolFilter) -> String {
    serde_json::to_string(&json!({ "tools": tool_definitions_for(filter) }))
        .expect("MCP tool definitions serialize to JSON")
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
            json!("Include output (default !ready; auto-tail on fail/timeout).")
        );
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
        assert_eq!(
            item_props["after"]["items"]["pattern"],
            json!(EXPECTED_PATTERN)
        );
        assert_eq!(
            item_props["after_any"]["items"]["pattern"],
            json!(EXPECTED_PATTERN)
        );
    }
}
