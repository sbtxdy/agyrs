//! Public argument contracts shared by analyze dispatch and action-specific CLI help.

use agyrs_core::ToolOutput;
use agyrs_core::args::{
    HOST_TOP_LEVEL_EXTRA_KEYS, collect_unknown_key_errors, format_unknown_keys_error,
};
use serde_json::{Map, Value};

pub const PACK_EXAMPLE: &str = r#"{"action":"pack_context","paths":["src/main.ts"],"from_deps":2}"#;

// Keep legacy spellings accepted by existing adapters (notably diagnostics.file).
const ACTIONS: &[(&str, &[&str])] = &[
    (
        "diff_impact",
        &[
            "paths",
            "base",
            "staged",
            "with_callers",
            "with_tests",
            "max_callers_per_symbol",
        ],
    ),
    (
        "patch_impact",
        &[
            "patch",
            "with_callers",
            "with_tests",
            "max_callers_per_symbol",
        ],
    ),
    (
        "dep_graph",
        &[
            "paths",
            "direction",
            "depth",
            "detect_cycles",
            "include_external",
            "exclude_tests",
        ],
    ),
    (
        "affected_tests",
        &["paths", "base", "staged", "history_impact"],
    ),
    (
        "symbol_refs",
        &[
            "symbol",
            "def_file",
            "paths",
            "exclude_tests",
            "include_imports",
            "max_results",
        ],
    ),
    (
        "pack_context",
        &[
            "paths",
            "include",
            "exclude",
            "diff",
            "base",
            "staged",
            "from_deps",
            "include_rdeps",
            "compress",
            "line_numbers",
            "exclude_tests",
            "max_files",
        ],
    ),
    (
        "task_context",
        &["query", "symbol", "def_file", "since_rev"],
    ),
    (
        "diagnostics",
        &["path", "file", "paths", "severity", "max_results"],
    ),
    (
        "semantic_refs",
        &[
            "path",
            "paths",
            "line",
            "character",
            "symbol",
            "include_declaration",
            "max_results",
            "def_file",
            "exclude_tests",
        ],
    ),
    ("lsp_status", &["path", "language"]),
];

/// Returns the action-specific fields, excluding action, cwd and max_chars.
pub fn fields(action: &str) -> Option<&'static [&'static str]> {
    ACTIONS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, keys)| *keys)
}

pub fn action_names() -> impl Iterator<Item = &'static str> {
    ACTIONS.iter().map(|(name, _)| *name)
}

/// Reject misplaced keys before any scan, LSP startup or budget normalization.
pub fn validate(action: &str, args: &Map<String, Value>) -> Result<(), ToolOutput> {
    if action == "repo_map" {
        return Err(ToolOutput::err(
            "Error: analyze action 'repo_map' is retired. Use 'task_context' with 'dep_graph' and 'quick_outline' instead.",
        ));
    }
    let Some(keys) = fields(action) else {
        return Err(ToolOutput::err(format!(
            "Error: unsupported 'action' {action:?} (allowed: [{}]).",
            action_names().collect::<Vec<_>>().join(", ")
        )));
    };
    let allowed = ["action", "cwd", "max_chars"]
        .into_iter()
        .chain(keys.iter().copied())
        .collect::<Vec<_>>();
    let unknown = collect_unknown_key_errors(args, &allowed, HOST_TOP_LEVEL_EXTRA_KEYS, &[], "");
    if unknown.is_empty() {
        return Ok(());
    }
    let mut message = format_unknown_keys_error(action, &unknown);
    if action == "pack_context" {
        message.push_str(&format!("\nExample: {PACK_EXAMPLE}"));
    } else if action == "semantic_refs"
        && (args.contains_key("file") || args.contains_key("column"))
    {
        message.push_str(
            "\nUse 'path', 1-based 'line' and 0-based UTF-16 'character' for the position.",
        );
    }
    for key in args
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
    {
        let owners = ACTIONS
            .iter()
            .filter_map(|(name, fields)| fields.contains(&key).then_some(*name))
            .collect::<Vec<_>>();
        if !owners.is_empty() {
            message.push_str(&format!(
                "\nHint: '{key}' belongs to action(s) [{}].",
                owners.join(", ")
            ));
        }
    }
    message.push_str(&format!(
        "\nallowed: [{}]\nRun 'agyrs analyze {action} --help'.",
        allowed.join(", ")
    ));
    Err(ToolOutput::err(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_lsp_arguments_and_host_fields_stay_valid() {
        for (action, input) in [
            (
                "diagnostics",
                json!({"file":"a.rs", "toolSummary":"check", "max_chars":null}),
            ),
            (
                "semantic_refs",
                json!({"def_file":"a.rs", "exclude_tests":true, "paths":["src"]}),
            ),
        ] {
            validate(action, input.as_object().unwrap()).unwrap();
        }
    }

    #[test]
    fn all_action_pairs_offer_the_owning_action_for_misplaced_fields() {
        for (action, own) in ACTIONS {
            for (other, keys) in ACTIONS {
                for key in keys.iter().filter(|key| !own.contains(key)) {
                    let input = Map::from_iter([(key.to_string(), Value::Null)]);
                    let error = validate(action, &input).unwrap_err();
                    assert!(
                        error.text.contains(other) && error.text.contains("allowed: ["),
                        "{}",
                        error.text
                    );
                }
            }
        }
    }
}
