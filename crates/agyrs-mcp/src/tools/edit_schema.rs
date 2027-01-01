//! Edit request schema and inline verification limits.

use crate::schema::{s_bool, s_int, tool_annotations_with_open_world};
use agyrs_core::limits::{
    MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS,
    compute_max_verify_chars_upper,
};
use agyrs_edits::{MAX_EDITS_PER_CALL, MAX_PREVERIFY_FILES};
use serde_json::{Map, Value, json};

pub fn build_apply_edits_definition(inline_max_bytes: usize) -> Value {
    let max_verify_chars_upper = compute_max_verify_chars_upper(inline_max_bytes);
    let min_verify_chars = MIN_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let hunk = json!({
        "config_path": {"type":"string"},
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
                "required": ["replacement"]
            }
        }),
    );
    edit_item_props.insert("create".into(), json!({"type":"string"}));
    edit_item_props.insert("overwrite".into(), json!({"type":"boolean"}));
    edit_item_props.insert("allow_truncation".into(), json!({"type":"boolean"}));
    edit_item_props.insert("expected_rev".into(), json!({"type":"string"}));
    edit_item_props.insert(
        "ast".into(),
        json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "language":{"type":"string"},
                "pattern":{"type":"string"},
                "replacement":{"type":"string"},
                "match_id":{"type":"string"},
                "expected_matches":{"type":"integer","minimum":1}
            },
            "required":["pattern","replacement"]
        }),
    );
    edit_item_props.insert("patch".into(), json!({"type":"string"}));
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
            "Atomic CAS. end_target=whole-line range, insert=before|after (whole-line). {inline_max_bytes}B."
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
                "plan_id": {"type":"string"},
                "preverify": {
                    "type":"object", "additionalProperties":false,
                    "properties":{
                        "test":{"type":"string"},
                        "inputs":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":MAX_PREVERIFY_FILES},
                        "timeout_ms":{"type":"integer","minimum":MIN_VERIFY_TIMEOUT_MS,"maximum":MAX_VERIFY_TIMEOUT_MS}
                    },
                    "required":["test","inputs"]
                },
                "candidate_id": {"type":"string"},
                "preview_format": {"type":"boolean"},
                "auto_mark": {"type":"boolean"},
                "best_effort": {"type":"boolean"},
                "show_diff": {"type":"boolean"},
                "format": s_bool("Try before commit."),
                "syntax_check": {"type":"string","enum":["off","warn","strict"]},
                "rollback_on_verify_fail": {"type":"boolean"},
                "strict_rev": {"type":"boolean"},
                "verify": {"type":"string"},
                "verify_record": {"type":"boolean"},
                "verify_cwd": {"type":"string"},
                "verify_shell": {"type":"string", "enum":["bash", "pwsh", "python"]},
                "verify_foreground_wait_ms": s_int(1, Some(MAX_VERIFY_TIMEOUT_MS as usize), "job_wait handoff excludes rollback_on_verify_fail and verify_record."),
                "verify_timeout_ms": {"type":"integer","minimum":MIN_VERIFY_TIMEOUT_MS,"maximum":MAX_VERIFY_TIMEOUT_MS},
                "max_verify_chars": {"type":"integer","minimum":min_verify_chars,"maximum":max_verify_chars_upper},
                "session_id": {"type":"string"}
            }
        }
    })
}
