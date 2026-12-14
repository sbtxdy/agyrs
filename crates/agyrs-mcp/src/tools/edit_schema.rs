//! Edit request schema and inline verification limits.

use crate::schema::{s_bool, s_enum, s_int, s_str, tool_annotations_with_open_world};
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_max_verify_chars_upper,
};
use agyrs_edits::MAX_EDITS_PER_CALL;
use serde_json::{Map, Value, json};

pub fn build_apply_edits_definition(inline_max_bytes: usize) -> Value {
    let max_verify_chars_upper = compute_max_verify_chars_upper(inline_max_bytes);
    let min_verify_chars = MIN_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let default_verify_chars = DEFAULT_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let hunk = json!({
        "target": {"type":"string"},
        "symbol": {"type":"string"},
        "end_target": {"type":"string"},
        "replacement": {"type":"string"},
        "insert": {"type":"string","enum":["before","after"]},
        "start_line": {"type":"integer","minimum":1},
        "end_line": {"type":"integer","minimum":1},
        "replace_all": {"type":"boolean"},
        "ignore_indentation": {"type":"boolean"},
        "regex": {"type":"boolean"},
        "regex_flags": {"type":"string"}
    });
    let mut edit_item_props = hunk.as_object().cloned().expect("hunk properties object");
    edit_item_props.insert("path".to_string(), json!({"type":"string"}));
    edit_item_props.insert(
        "hunks".to_string(),
        json!({
            "type": "array",
            "items": {
                "type": "object",
                "additionalProperties": false,
                "properties": hunk,
                "required": ["target", "replacement"]
            }
        }),
    );
    edit_item_props.insert("create".into(), s_str("New contents."));
    edit_item_props.insert("overwrite".into(), json!({"type":"boolean"}));
    edit_item_props.insert("allow_truncation".into(), json!({"type":"boolean"}));
    edit_item_props.insert("expected_rev".into(), s_str("12-hex source rev."));
    edit_item_props.insert(
        "config_path".into(),
        s_str("JSON Pointer to existing JSON/JSONC/TOML value. Use literal replacement."),
    );
    edit_item_props.insert(
        "ast".into(),
        json!({
            "type":"object", "additionalProperties":false,
            "description":"Requires expected_rev. Check total count before selecting match_id, else replace all.",
            "properties":{
                "language":{"type":"string"},
                "pattern":{"type":"string"},
                "replacement":{"type":"string"},
                "match_id":{"type":"string"},
                "expected_matches":{"type":"integer","minimum":1}
            },
            "required":["language","pattern","replacement"]
        }),
    );
    edit_item_props.insert(
        "patch".into(),
        s_str("Single-file diff, @@ or @@ <anchor>."),
    );
    edit_item_props.insert("delete".into(), json!({"type":"boolean"}));
    edit_item_props.insert("rename_to".into(), json!({"type":"string"}));
    let mut symbol_fields = Map::new();
    for key in ["replace_symbol", "insert_symbol", "delete_symbol"] {
        symbol_fields.insert(key.to_owned(), json!({"type":"string"}));
    }
    edit_item_props.extend(symbol_fields.clone());
    for key in ["insert", "replacement"] {
        symbol_fields.insert(key.to_owned(), edit_item_props[key].clone());
    }
    edit_item_props.insert(
        "symbol_edits".into(),
        json!({
            "type":"array", "minItems":1, "maxItems":MAX_EDITS_PER_CALL,
            "items":{"type":"object","additionalProperties":false,"properties":symbol_fields}
        }),
    );
    json!({
        "name": "apply_edits",
        "title": "Apply atomic edits",
        "description": format!(
            "Atomic CAS. Disjoint edits on one snapshot. symbol scopes target. end_target=whole-line range, insert=before|after (whole-line). {inline_max_bytes}B max."
        ),
        "annotations": tool_annotations_with_open_world(false, true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": {"type":"string"},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_EDITS_PER_CALL,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": Value::Object(edit_item_props),
                        "required": ["path"]
                    }
                },
                "dry_run": {"type":"boolean"},
                "plan_id": s_str("Replay atomic dry_run with same edits and options."),
                "preview_format": s_bool("Run formatter in dry_run with format."),
                "auto_mark": s_bool("Mark first-write before commit."),
                "best_effort": s_bool("Allow partial commit."),
                "show_diff": {"type":"boolean"},
                "format": s_bool("Format planned writes before commit."),
                "syntax_check": s_enum(&["off", "warn", "strict"], "Default warn."),
                "rollback_on_verify_fail": {"type":"boolean"},
                "strict_rev": s_bool("Reject stale revs and range shifts."),
                "verify": s_str("Post-commit command."),
                "verify_record": s_bool("Record sync verify fingerprints."),
                "verify_cwd": {"type":"string"},
                "verify_shell": {"type":"string", "enum":["bash", "pwsh", "python"]},
                "verify_foreground_wait_ms": s_int(1, Some(MAX_VERIFY_TIMEOUT_MS as usize), "Wait ms before job_wait handoff."),
                "verify_timeout_ms": s_int(MIN_VERIFY_TIMEOUT_MS as usize, Some(MAX_VERIFY_TIMEOUT_MS as usize), format!("Verify timeout ms (default {DEFAULT_VERIFY_TIMEOUT_MS}).")),
                "max_verify_chars": s_int(min_verify_chars, Some(max_verify_chars_upper), format!("Max verify chars (default {default_verify_chars}).")),
                "session_id": {"type":"string"}
            },
            "required": ["edits"]
        }
    })
}
