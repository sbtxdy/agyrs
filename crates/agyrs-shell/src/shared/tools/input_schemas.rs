//! Strict inline MCP tool JSON schemas (zero `$ref`/`$defs`/`outputSchema`) shared by
//! Tier 6 MCP (`tools/list`) and CLI (`agyrs schema`) without cross-module coupling.
//! Keep schemas hand-authored inline; generators like `schemars` emit `$defs`/`$ref`/`anyOf`
//! that break MCP client compatibility.

use crate::shared::limits::{
    DEFAULT_JOB_WAIT_MS, DEFAULT_TIMEOUT_MS, FOREGROUND_MS, MAX_BATCH_COMMANDS, MAX_CONCURRENCY,
    MAX_CONTEXT_LINES, MAX_GRACEFUL_MS, MAX_ITEM_NAME_UTF16, MAX_JOB_WAIT_MS, MAX_MATCHES_CAP,
    MAX_PATTERN_LENGTH, MAX_PORT, MAX_STDIN_BYTES, MAX_TAIL_LINES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    OUTPUT_CAP_BYTES, QUEUE_FLOOR_MS, RUNTIME_NAMES,
};
use serde_json::{Map, Value, json};

const DESC_MERGE_STDERR: &str = "Into stdout.";
const DESC_STRIP_ANSI: &str = "Default true (configurable).";
const DESC_OUTPUT_ENC: &str = "Both streams.";
const DESC_TAIL_LINES: &str = "Last N lines.";
const DESC_FILTER_REGEX: &str = "Rust regex. Limit in UTF-16 units.";
const DESC_CONTEXT_LINES: &str = "Around matches.";
const DESC_CASE_SENSITIVE: &str = "Default true.";
const DESC_INCLUDE_CMD: &str = "Redacted command for job_id only.";
const DESC_LOGIN: &str = "Bash login (-lc).";
const DESC_ARGS: &str = "Literal program args. [] if none.";
const DESC_STDIN_FULL: &str = "UTF-8, <=1 MiB. Then closed.";
const DESC_SHELL_FULL: &str = "bash (default).";
const DESC_CWD_FULL: &str = "Absolute path.";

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
        self.nonempty("command", "Shell command.")
            .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
            .p(
                "stdin",
                json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": DESC_STDIN_FULL }),
            )
            .str("cwd", DESC_CWD_FULL)
            .timeout(timeout_desc)
            .bool("login", DESC_LOGIN)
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
            "Auto summarizes large builds with log_id. Use off for raw. Forced modes exclude filter_regex/tail_*.",
        )
        .bool(
            "digest",
            "Data summary + log_id. No forced verify_compact, filter_regex or tail_*.",
        )
        .enm(
            "encoding",
            &["auto", "utf-16le", "gb18030"],
            DESC_OUTPUT_ENC,
        )
        .build_desc("Per-stream preview limits.")
}

fn exec_options_schema_compact() -> Value {
    let mut schema = exec_options_schema();
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "description".to_string(),
            json!("Override top-level options."),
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
            "Rust regex (UTF-16 units). Scans forward unless tail_* is set.",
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
        .build_desc("Byte paging, tailing or filtering.")
}

fn readiness_schema(include_wait_ms: bool, compact: bool, desc: &str) -> Value {
    let pick = |l: &'static str| if compact { "" } else { l };
    let mut obj = Obj::new().int(
        "port",
        1,
        u64::from(MAX_PORT),
        pick("TCP port owned by the job."),
    );
    if include_wait_ms {
        obj = obj.int(
            "wait_ms",
            1,
            MAX_JOB_WAIT_MS,
            format!("Max wait in ms (default {DEFAULT_JOB_WAIT_MS})."),
        );
    }
    obj.finish(Some(desc), &["port"])
}

fn foreground_timeout_description() -> String {
    format!("Default {DEFAULT_TIMEOUT_MS} ms. Only explicit timeouts survive handoff.")
}

pub(super) fn exec() -> Value {
    Obj::new()
        .exec_target(&foreground_timeout_description())
        .nonempty("program", "Local .exe/.cmd/.bat via absolute path or PATH (incl. WinGet). No shell/login, shells or wrappers.")
        .bool("verify_record", "Record check on exit.")
        .p("args", json!({"type":"array", "items":{"type":"string"}, "description":DESC_ARGS}))
        .p("options", exec_options_schema())
        .int(
            "foreground_wait_ms",
            0,
            FOREGROUND_MS,
            "Wait before job_id handoff.",
        )
        .build()
}

pub(super) fn exec_batch() -> Value {
    let batch_item = Obj::new()
        .str_len("name", 1, MAX_ITEM_NAME_UTF16, "Label (UTF-16 units).")
        .nonempty("command", "Shell command.")
        .nonempty("program", "Local .exe/.cmd/.bat by absolute path or PATH. Omit shell/login at both levels.")
        .p("args", json!({"type":"array", "items":{"type":"string"}, "description":DESC_ARGS}))
        .p(
            "stdin",
            json!({ "type": "string", "maxLength": MAX_STDIN_BYTES, "description": "Per-item UTF-8 stdin (closed after write)." }),
        )
        .str("cwd", "Working directory override.")
        .enm("shell", &RUNTIME_NAMES, "Shell runtime override.")
        .timeout("Timeout in ms for this item.")
        .bool("login", DESC_LOGIN)
        .p("options", exec_options_schema_compact())
        .build();
    let batch_commands = json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_BATCH_COMMANDS,
        "description": "Each item uses command or program + args. Item fields override defaults.",
        "items": batch_item,
    });

    Obj::new()
        .p("commands", batch_commands)
        .str_len(
            "result_cursor",
            32,
            32,
            "Read the next receipt page without rerunning commands. Supply alone.",
        )
        .int(
            "concurrency",
            1,
            MAX_CONCURRENCY as u64,
            "Max concurrent commands.",
        )
        .bool(
            "omit_passing_output",
            "Omit output on passing items (keeps log_id).",
        )
        .bool(
            "fail_fast",
            "Abort running items and skip remaining ones after a failure.",
        )
        .int(
            "foreground_wait_ms",
            QUEUE_FLOOR_MS + 1,
            FOREGROUND_MS,
            "Shared foreground wait budget in ms.",
        )
        .str("cwd", DESC_CWD_FULL)
        .enm("shell", &RUNTIME_NAMES, DESC_SHELL_FULL)
        .timeout(&foreground_timeout_description())
        .bool("login", DESC_LOGIN)
        .p("options", exec_options_schema())
        .build()
}

pub(super) fn job_start() -> Value {
    Obj::new()
        .exec_target("Timeout in ms (omit for unlimited).")
        .p("options", job_start_options_schema())
        .p(
            "ready",
            readiness_schema(true, false, "Wait for a job-owned TCP port at startup."),
        )
        .build_req(&["command"])
}

pub(super) fn log_read() -> Value {
    Obj::new()
        .nonempty("job_id", "Target job ID.")
        .nonempty("log_id", "Retained log ID.")
        .bool(
            "failure_context",
            "Error context. One ID, optional options.encoding.",
        )
        .stream()
        .offsets()
        .p("options", log_options_schema())
        .bool("include_command", DESC_INCLUDE_CMD)
        .bool("include_output", "Include captured output (default true).")
        .build()
}

pub(super) fn job_wait() -> Value {
    let wait_ms_desc =
        format!("Max wait in ms (default {DEFAULT_JOB_WAIT_MS}); job continues on timeout.");

    Obj::new()
        .nonempty("job_id", "Target job ID.")
        .p(
            "job_ids",
            prop_arr(
                1,
                MAX_BATCH_COMMANDS,
                json!({"type":"string","minLength":1,"maxLength":128}),
                "Distinct IDs. Exit status in input order, with mode and wait_ms.",
            ),
        )
        .enm(
            "mode",
            &["any", "all"],
            "For job_ids, wait for any or all (default) exits.",
        )
        .int("wait_ms", 1, MAX_JOB_WAIT_MS, wait_ms_desc)
        .offsets()
        .p(
            "ready",
            readiness_schema(
                false,
                true,
                "Wait for a job-owned TCP port or process exit.",
            ),
        )
        .bool(
            "wait_for_output",
            "Wait for unread output. Each stream starts at its byte offset or, if omitted, its current end.",
        )
        .bool(
            "include_output",
            "Defaults to true except for ready without offsets, which includes a diagnostic tail on exit or timeout.",
        )
        .verify_compact("Compact summary and first-error context for exited build/test logs.")
        .build()
}

pub(super) fn job_list() -> Value {
    Obj::new()
        .enm(
            "status",
            &["running", "completed", "failed", "all"],
            "Filter rows by status (default all). Counts stay session-wide.",
        )
        .str("cwd", "Filter by working directory.")
        .bool("include_logs", "Include retained logs.")
        .str_len(
            "result_cursor",
            32,
            32,
            "Next handle page from this session. Supply alone.",
        )
        .build()
}

pub(super) fn job_kill() -> Value {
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
        .int(
            "graceful_ms",
            0,
            MAX_GRACEFUL_MS,
            "Graceful wait in ms before force kill.",
        )
        .bool("discard", "Free job metadata and spill logs.")
        .build()
}
