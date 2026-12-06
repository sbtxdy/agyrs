//! JSON argument parsing and strict schema validation for `quick_outline`.

use agyrs_core::ToolOutput;
use agyrs_core::args::{
    PathListOptions, collect_unknown_key_errors, describe_value_type, format_unknown_keys_error,
    parse_path_list, parse_strict_optional_bool, parse_strict_optional_usize,
    with_validation_example,
};
use agyrs_core::encoding::{RequestedEncoding, normalize_requested_encoding};
use serde_json::Value;

pub use crate::render::filter::MAX_SYMBOLS_FILTER;
pub const MAX_OUTLINES: usize = 40;
pub const EXAMPLE_QUICK_OUTLINE: &str = r#"{"cwd":"C:\\path\\to\\repo","paths":["src/index.ts"]}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineRenderMode {
    Standard,
    Names,
    Signatures,
}

#[derive(Debug, Clone)]
pub struct QuickOutlineRequest {
    pub paths: Vec<String>,
    pub filter: Option<String>,
    pub symbols: Option<Vec<String>>,
    pub kinds: Option<Vec<String>>,
    pub exported_only: Option<bool>,
    /// None selects names for directories and standard output for files.
    pub mode: Option<OutlineRenderMode>,
    pub precedence_note: Option<&'static str>,
    pub encoding: RequestedEncoding,
    pub max_chars: Option<usize>,
}

const FALLBACK_ADVICE: &str =
    "immediately fall back to parallel built-in read_file(StartLine, EndLine) calls.";

const PATH_LIST_OPTIONS: PathListOptions<'static> = PathListOptions {
    tool_name: "quick_outline",
    example_json: EXAMPLE_QUICK_OUTLINE,
    fallback_advice: FALLBACK_ADVICE,
    max_items: MAX_OUTLINES,
    item_label: "file or directory path string",
};

pub(crate) fn missing_paths_error() -> ToolOutput {
    ToolOutput::err(with_validation_example(
        "Error: provide at least one file or directory path in 'paths'.",
        EXAMPLE_QUICK_OUTLINE,
    ))
}

fn parse_symbols_from_json(raw: Option<&Value>) -> Result<Option<Vec<String>>, ToolOutput> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            if arr.is_empty() || arr.len() > MAX_SYMBOLS_FILTER {
                return Err(ToolOutput::err(format!(
                    "Error: 'symbols' must contain 1 to {MAX_SYMBOLS_FILTER} non-empty symbol names."
                )));
            }
            let mut items = Vec::with_capacity(arr.len());
            for elem in arr {
                let Some(s) = elem.as_str() else {
                    return Err(ToolOutput::err(format!(
                        "Error: 'symbols' entries must be strings (got {}).",
                        describe_value_type(Some(elem))
                    )));
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(ToolOutput::err(
                        "Error: 'symbols' entries must be non-empty symbol names.",
                    ));
                }
                items.push(trimmed.to_string());
            }
            Ok(Some(items))
        }
        Some(other) => Err(ToolOutput::err(format!(
            "Error: 'symbols' must be an array of symbol name strings (got {}).",
            describe_value_type(Some(other))
        ))),
    }
}

fn parse_kinds_from_json(raw: Option<&Value>) -> Result<Option<Vec<String>>, ToolOutput> {
    let mut items = Vec::new();
    let mut push_csv = |s: &str| {
        for part in s.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_string());
            }
        }
    };
    match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => push_csv(s),
        Some(Value::Array(arr)) => {
            for elem in arr {
                let Some(s) = elem.as_str() else {
                    return Err(ToolOutput::err(format!(
                        "Error: 'kinds' entries must be strings (got {}).",
                        describe_value_type(Some(elem))
                    )));
                };
                push_csv(s);
            }
        }
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: 'kinds' must be a comma-separated string or array of strings (got {}).",
                describe_value_type(Some(other))
            )));
        }
    }
    if items.is_empty() {
        return Err(ToolOutput::err(
            "Error: 'kinds' must contain at least one symbol kind (e.g. 'struct,enum,fn,method').",
        ));
    }
    Ok(Some(items))
}

fn parse_view_from_json(raw: Option<&Value>) -> Result<Option<OutlineRenderMode>, ToolOutput> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(None),
            "names" => Ok(Some(OutlineRenderMode::Names)),
            "standard" => Ok(Some(OutlineRenderMode::Standard)),
            _ => {
                let quoted = serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""));
                Err(ToolOutput::err(format!(
                    "Error: unsupported view {quoted}. Supported: auto, names, standard."
                )))
            }
        },
        Some(other) => Err(ToolOutput::err(format!(
            "Error: 'view' must be a string (auto, names, standard; got {}).",
            describe_value_type(Some(other))
        ))),
    }
}

pub fn parse_quick_outline_from_json(args: &Value) -> Result<QuickOutlineRequest, ToolOutput> {
    let Some(obj) = args.as_object() else {
        return Err(missing_paths_error());
    };

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "paths",
        "filter",
        "symbols",
        "kinds",
        "exported_only",
        "view",
        "signatures",
        "encoding",
        "max_chars",
    ];
    const EXTRA_ALLOWED: &[&str] = agyrs_core::args::HOST_TOP_LEVEL_EXTRA_KEYS;
    const ALIAS_HINTS: &[(&str, &str)] = &[
        ("outlines", "paths"),
        ("files", "paths"),
        ("symbol", "symbols"),
        ("kind", "kinds"),
        ("type", "kinds"),
        ("types", "kinds"),
    ];
    let unknown = collect_unknown_key_errors(obj, TOP_LEVEL_KEYS, EXTRA_ALLOWED, ALIAS_HINTS, "");
    if !unknown.is_empty() {
        return Err(ToolOutput::err(format_unknown_keys_error(
            "quick_outline",
            &unknown,
        )));
    }

    let Some(raw_paths) = obj.get("paths") else {
        return Err(missing_paths_error());
    };

    let paths = parse_path_list(raw_paths, &PATH_LIST_OPTIONS).map_err(ToolOutput::err)?;
    if paths.is_empty() {
        return Err(missing_paths_error());
    }

    let encoding = match obj.get("encoding") {
        None | Some(Value::Null) => RequestedEncoding::Auto,
        Some(other) => match other.as_str().and_then(normalize_requested_encoding) {
            Some(enc) => enc,
            None => {
                return Err(ToolOutput::err(format!(
                    "Error: unsupported encoding {other}. Supported: auto, utf-8, utf-16le, utf-16be, gb18030, gbk."
                )));
            }
        },
    };

    let max_chars =
        parse_strict_optional_usize(obj.get("max_chars"), "max_chars").map_err(ToolOutput::err)?;
    let exported_only = parse_strict_optional_bool(obj.get("exported_only"), "exported_only")
        .map_err(ToolOutput::err)?;
    let signatures = parse_strict_optional_bool(obj.get("signatures"), "signatures")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let view = parse_view_from_json(obj.get("view"))?;
    let kinds = parse_kinds_from_json(obj.get("kinds"))?;

    let filter = match obj.get("filter") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "Error: 'filter' must be a string (got {}).",
                describe_value_type(Some(other))
            )));
        }
    };

    let symbols = parse_symbols_from_json(obj.get("symbols"))?;
    if filter.is_some() && symbols.is_some() {
        return Err(ToolOutput::err(
            "Error: do not combine 'symbols' with 'filter'; use 'symbols' for exact multi-symbol selection or 'filter' for substring/regex matching.",
        ));
    }

    Ok(QuickOutlineRequest {
        paths,
        filter,
        symbols,
        kinds,
        exported_only,
        mode: if signatures {
            Some(OutlineRenderMode::Signatures)
        } else {
            view
        },
        precedence_note: (signatures && view.is_some())
            .then_some("[note: signatures takes precedence over view]\n"),
        encoding,
        max_chars,
    })
}

#[cfg(test)]
mod strict_arg_tests {
    use super::{OutlineRenderMode, parse_quick_outline_from_json};
    use serde_json::json;

    #[test]
    fn quick_outline_rejects_unknown_keys_and_bad_types_but_allows_tool_summary() {
        let ok = parse_quick_outline_from_json(&json!({
            "paths": ["a.rs"],
            "toolSummary": "Outline a.rs",
            "signatures": true
        }));
        assert!(ok.is_ok(), "paths + toolSummary should pass");

        let legacy_files = parse_quick_outline_from_json(&json!({
            "files": ["a.rs"],
        }))
        .unwrap_err();
        assert!(
            legacy_files.text.contains("did you mean 'paths'"),
            "{}",
            legacy_files.text
        );

        let legacy_outlines = parse_quick_outline_from_json(&json!({
            "outlines": ["a.rs"],
        }))
        .unwrap_err();
        assert!(
            legacy_outlines.text.contains("did you mean 'paths'"),
            "{}",
            legacy_outlines.text
        );

        let typo = parse_quick_outline_from_json(&json!({
            "paths": ["a.rs"],
            "exportedOnly": true
        }))
        .unwrap_err();
        assert!(
            typo.text.contains("did you mean 'exported_only'"),
            "{}",
            typo.text
        );

        let bad_type = parse_quick_outline_from_json(&json!({
            "paths": ["a.rs"],
            "max_chars": "not-a-number"
        }))
        .unwrap_err();
        assert!(bad_type.text.contains("'max_chars'"), "{}", bad_type.text);
    }

    #[test]
    fn source_selection_belongs_to_read_slices() {
        for (key, value) in [
            ("start_line", json!(1)),
            ("end_line", json!(2)),
            ("includeBody", json!(true)),
        ] {
            let err =
                parse_quick_outline_from_json(&json!({"paths": ["a.rs"], key: value})).unwrap_err();
            assert!(err.text.contains(key), "{}", err.text);
        }
    }

    #[test]
    fn quick_outline_validates_view_and_kinds_parameters() {
        let csv = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "view": "names",
            "kinds": "struct, enum, fn"
        }))
        .expect("csv kinds + view names");
        assert_eq!(csv.mode, Some(OutlineRenderMode::Names));
        assert_eq!(
            csv.kinds,
            Some(vec![
                "struct".to_string(),
                "enum".to_string(),
                "fn".to_string()
            ])
        );
        assert_eq!(csv.exported_only, None);

        let arr = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "view": "STANDARD",
            "kinds": ["interface", "function"],
            "exported_only": false
        }))
        .expect("array kinds + standard view");
        assert_eq!(arr.mode, Some(OutlineRenderMode::Standard));
        assert_eq!(arr.exported_only, Some(false));
        assert_eq!(
            arr.kinds,
            Some(vec!["interface".to_string(), "function".to_string()])
        );

        let bad_view = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "view": "compact"
        }))
        .unwrap_err();
        assert!(
            bad_view.text.contains("unsupported view"),
            "{}",
            bad_view.text
        );

        let bad_kinds_empty = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "kinds": " , "
        }))
        .unwrap_err();
        assert!(
            bad_kinds_empty.text.contains("at least one symbol kind"),
            "{}",
            bad_kinds_empty.text
        );

        let bad_kinds_type = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "kinds": 42
        }))
        .unwrap_err();
        assert!(
            bad_kinds_type.text.contains("'kinds' must be"),
            "{}",
            bad_kinds_type.text
        );

        let kind_alias_hint = parse_quick_outline_from_json(&json!({
            "paths": ["src"],
            "type": "struct"
        }))
        .unwrap_err();
        assert!(
            kind_alias_hint.text.contains("did you mean 'kinds'"),
            "{}",
            kind_alias_hint.text
        );
    }
}
