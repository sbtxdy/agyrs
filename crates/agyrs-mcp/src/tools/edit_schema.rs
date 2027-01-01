//! Edit request schema and inline verification limits.

use crate::schema::{s_bool, s_enum, s_int, s_str, tool_annotations_with_open_world};
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_max_verify_chars_upper,
};
use agyrs_edits::{MAX_EDITS_PER_CALL, MAX_PREVERIFY_FILES};
use serde_json::{Map, Value, json};

pub fn build_apply_edits_definition(inline_max_bytes: usize) -> Value {
    let max_verify_chars_upper = compute_max_verify_chars_upper(inline_max_bytes);
    let min_verify_chars = MIN_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let default_verify_chars = DEFAULT_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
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
    edit_item_props.insert("expected_rev".into(), s_str("12-hex source rev."));
    edit_item_props.insert(
        "config_path".into(),
        s_str("JSON Pointer for JSON(C)/TOML. Literal replacement."),
    );
    edit_item_props.insert(
        "ast".into(),
        json!({
            "type":"object", "additionalProperties":false,
            "description":"Needs expected_rev. Language by path. Omit match_id for all.",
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
            "Atomic CAS. One snapshot. path, expected_rev, target, replacement. symbol scopes target. end_target=whole-line range, insert=before|after (whole-line). {inline_max_bytes}B."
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
                "plan_id": s_str("Replay without dry_run. Omit cached edits (5 min)."),
                "preverify": {
                    "type":"object", "additionalProperties":false,
                    "description":"dry_run. Trusted Node .mjs in two copies. Include test in inputs.",
                    "properties":{
                        "test":{"type":"string"},
                        "inputs":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":MAX_PREVERIFY_FILES},
                        "timeout_ms":{"type":"integer","minimum":MIN_VERIFY_TIMEOUT_MS,"maximum":MAX_VERIFY_TIMEOUT_MS}
                    },
                    "required":["test","inputs"]
                },
                "candidate_id": s_str("Commit once in 5 min with cwd/session_id only."),
                "preview_format": s_bool("Run formatter in dry_run + format for plan_id. Drop both preview flags, keep format."),
                "auto_mark": s_bool("Mark first-write."),
                "best_effort": s_bool("Partial writes. No ast/plan_id."),
                "show_diff": {"type":"boolean"},
                "format": s_bool("Try formatting before commit."),
                "syntax_check": s_enum(&["off", "warn", "strict"], "Default warn."),
                "rollback_on_verify_fail": {"type":"boolean"},
                "strict_rev": s_bool("Reject stale revs/range shifts."),
                "verify": s_str("Post-commit command."),
                "verify_record": s_bool("Record sync verify."),
                "verify_cwd": {"type":"string"},
                "verify_shell": {"type":"string", "enum":["bash", "pwsh", "python"]},
                "verify_foreground_wait_ms": s_int(1, Some(MAX_VERIFY_TIMEOUT_MS as usize), "job_wait handoff excludes rollback_on_verify_fail and verify_record."),
                "verify_timeout_ms": s_int(MIN_VERIFY_TIMEOUT_MS as usize, Some(MAX_VERIFY_TIMEOUT_MS as usize), format!("Default {DEFAULT_VERIFY_TIMEOUT_MS}.")),
                "max_verify_chars": s_int(min_verify_chars, Some(max_verify_chars_upper), format!("Default {default_verify_chars}.")),
                "session_id": {"type":"string"}
            }
        }
    })
}
