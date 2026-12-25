//! Edit array parsing, host-corruption detection, flat single-hunk normalization, and line-number parsing.

use crate::parse::diagnostics::{
    collect_unknown_edit_entry_key_errors, collect_unknown_hunk_key_errors, is_flat_hunk_key,
};
use crate::parse::validation::{
    bool_or_default, example_error_result, parse_bool_field, parse_positive_u64,
};
use crate::render::format::corrupted_edits_error;
use crate::types::{
    AstEdit, EditHunk, InsertMode, MAX_EDITS_PER_CALL, SymbolEditKind, SymbolEditOp,
};
use agyrs_core::ToolOutput;
use agyrs_core::args::{
    ArrayParseError, CorruptedItem, collect_unknown_key_errors, parse_maybe_json_array, value_kind,
};
use agyrs_core::lang::{FileLang, detect_file_lang};
use serde_json::{Map, Value};
use std::path::Path;

pub(crate) struct ParsedJsonEdit {
    pub(crate) path: Option<String>,
    pub(crate) expected_rev: Option<String>,
    pub(crate) ast: Option<AstEdit>,
    pub(crate) patch: Option<String>,
    pub(crate) ignore_indentation: bool,
    pub(crate) hunks: Vec<EditHunk>,
    pub(crate) create: Option<String>,
    pub(crate) overwrite: bool,
    pub(crate) allow_truncation: bool,
    pub(crate) delete: bool,
    pub(crate) rename_to: Option<String>,
    pub(crate) replace_symbol: Option<String>,
    pub(crate) insert_symbol: Option<String>,
    pub(crate) symbol_edits: Vec<SymbolEditOp>,
    pub(crate) entry_errors: Vec<String>,
}

fn infer_ast_language(path: &str) -> Option<&'static str> {
    Some(match detect_file_lang(Path::new(path))? {
        FileLang::Rust => "rs",
        FileLang::JavaScript => "js",
        FileLang::TypeScript => "ts",
        FileLang::Tsx => "tsx",
        FileLang::Python => "py",
        FileLang::Go => "go",
        FileLang::C => "c",
        FileLang::Cpp => "cpp",
        FileLang::CSharp => "cs",
        FileLang::PowerShell => "powershell",
        FileLang::Java => "java",
        FileLang::Bash => "bash",
        _ => return None,
    })
}

fn parse_ast_edit(raw: &Value, path: Option<&str>) -> Result<AstEdit, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "'ast' must be an object".to_owned())?;
    let errors = collect_unknown_key_errors(obj, crate::AST_EDIT_KEYS, &[], &[], "ast.");
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let required = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|value| key == "replacement" || !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("'ast.{key}' requires a string (only replacement may be empty)"))
    };
    Ok(AstEdit {
        language: match obj.get("language") {
            None | Some(Value::Null) => path
                .and_then(infer_ast_language)
                .ok_or("cannot infer 'ast.language' from path; specify a supported language")?
                .to_owned(),
            Some(_) => required("language")?,
        },
        pattern: required("pattern")?,
        replacement: required("replacement")?,
        match_id: obj
            .get("match_id")
            .map(|_| required("match_id"))
            .transpose()?,
        expected_matches: obj
            .get("expected_matches")
            .map(|value| parse_positive_line_number(value, "ast.expected_matches"))
            .transpose()?,
    })
}

fn parse_symbol_op(obj: &Map<String, Value>) -> Result<SymbolEditOp, String> {
    let mut selectors = ["replace_symbol", "insert_symbol", "delete_symbol"]
        .into_iter()
        .filter(|key| obj.get(*key).is_some_and(|value| !value.is_null()));
    let name = selectors
        .next()
        .ok_or("requires replace_symbol, insert_symbol or delete_symbol")?;
    if let Some(other) = selectors.next() {
        return Err(format!("'{name}' and '{other}' cannot be combined"));
    }
    let symbol = obj[name]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("'{name}' must be a non-empty string"))?;
    let kind = match (name, obj.get("insert")) {
        ("insert_symbol", Some(Value::String(side))) if side == "before" => {
            SymbolEditKind::Insert(InsertMode::Before)
        }
        ("insert_symbol", Some(Value::String(side))) if side == "after" => {
            SymbolEditKind::Insert(InsertMode::After)
        }
        ("insert_symbol", _) => {
            return Err("'insert_symbol' requires 'insert' to be \"before\" or \"after\"".into());
        }
        (_, None | Some(Value::Null)) => SymbolEditKind::Replace,
        _ => return Err(format!("'{name}' cannot be combined with 'insert'")),
    };
    let replacement = match (name, obj.get("replacement")) {
        ("delete_symbol", None | Some(Value::Null)) => String::new(),
        ("delete_symbol", _) => {
            return Err("'delete_symbol' cannot be combined with 'replacement'".into());
        }
        (_, Some(Value::String(value))) => value.clone(),
        _ => return Err(format!("'{name}' requires a 'replacement' string")),
    };
    Ok(SymbolEditOp {
        symbol: symbol.to_owned(),
        kind,
        replacement,
    })
}

fn parse_symbol_edits(raw: &Value) -> Result<Vec<SymbolEditOp>, String> {
    let edits = raw
        .as_array()
        .filter(|a| (1..=MAX_EDITS_PER_CALL).contains(&a.len()))
        .ok_or_else(|| format!("'symbol_edits' requires 1-{MAX_EDITS_PER_CALL} operations"))?;
    edits
        .iter()
        .enumerate()
        .map(|(i, edit)| {
            let obj = edit
                .as_object()
                .ok_or_else(|| format!("symbol_edits[{i}] must be an object"))?;
            let errors = collect_unknown_key_errors(
                obj,
                &[
                    "replace_symbol",
                    "insert_symbol",
                    "delete_symbol",
                    "insert",
                    "replacement",
                ],
                &[],
                &[],
                "",
            );
            if !errors.is_empty() {
                return Err(format!("symbol_edits[{i}]: {}", errors.join("; ")));
            }
            parse_symbol_op(obj).map_err(|err| format!("symbol_edits[{i}]: {err}"))
        })
        .collect()
}

fn parse_positive_line_number(val: &Value, field: &str) -> Result<usize, String> {
    parse_positive_u64(val, field)
        .ok()
        .and_then(|u| usize::try_from(u).ok())
        .ok_or_else(|| format!("Invalid {field}: {val} (must be integer >= 1)"))
}

fn active_hunk_key(key: &str, value: &Value) -> bool {
    is_flat_hunk_key(key)
        && !value.is_null()
        && !(matches!(key, "replace_all" | "ignore_indentation" | "regex")
            && value == &Value::Bool(false))
}

pub(crate) fn normalize_edit_hunk(raw: &Map<String, Value>) -> Result<EditHunk, Vec<String>> {
    let mut errors = collect_unknown_hunk_key_errors(raw);

    if let Some(pointer) = raw.get("config_path").filter(|v| !v.is_null()) {
        if raw.iter().any(|(key, value)| {
            !matches!(key.as_str(), "config_path" | "replacement") && active_hunk_key(key, value)
        }) {
            errors.push("'config_path' requires only 'replacement' as its literal value".into());
        }
        let Some(pointer) = pointer.as_str().filter(|s| !s.is_empty()) else {
            errors.push("'config_path' must be a non-empty JSON Pointer string".into());
            return Err(errors);
        };
        let Some(replacement) = raw.get("replacement").and_then(Value::as_str) else {
            errors.push("'config_path' requires a 'replacement' string".into());
            return Err(errors);
        };
        if !errors.is_empty() {
            return Err(errors);
        }
        return Ok(EditHunk {
            config_path: Some(pointer.to_owned()),
            replacement: replacement.to_owned(),
            ..Default::default()
        });
    }

    let mut read_str = |key: &str, non_empty: bool| -> String {
        match raw.get(key) {
            Some(Value::String(s)) if !non_empty || !s.is_empty() => s.clone(),
            _ => {
                let desc = if non_empty {
                    "a non-empty string"
                } else {
                    "a string"
                };
                errors.push(format!("'{key}' must be {desc}"));
                String::new()
            }
        }
    };
    let target = read_str("target", true);
    let replacement = read_str("replacement", false);

    let end_target = match raw.get("end_target") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => {
            errors.push("'end_target' must be a non-empty string".to_string());
            None
        }
    };
    let insert = match raw.get("insert") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "before" => Some(InsertMode::Before),
        Some(Value::String(s)) if s == "after" => Some(InsertMode::After),
        Some(_) => {
            errors.push("'insert' must be \"before\" or \"after\"".to_string());
            None
        }
    };

    let mut read_opt_line = |field: &str| match raw.get(field) {
        None | Some(Value::Null) => None,
        Some(v) => match parse_positive_line_number(v, field) {
            Ok(n) => Some(n),
            Err(e) => {
                errors.push(e);
                None
            }
        },
    };
    let start_line = read_opt_line("start_line");
    let end_line = read_opt_line("end_line");

    let replace_all = parse_bool_field(raw, "replace_all", &mut errors);
    let ignore_indentation = parse_bool_field(raw, "ignore_indentation", &mut errors);
    let regex = parse_bool_field(raw, "regex", &mut errors);

    let regex_flags = match raw.get("regex_flags") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            errors.push("'regex_flags' must be a string".to_string());
            None
        }
    };
    if !regex
        && regex_flags.is_some()
        && raw
            .get("regex")
            .is_none_or(|v| v.is_null() || v.is_boolean())
    {
        errors.push("'regex_flags' requires 'regex: true'".to_string());
    }
    if regex && ignore_indentation {
        errors.push("'regex: true' cannot be combined with 'ignore_indentation: true'".to_string());
    }
    if end_target.is_some() {
        for (invalid, flag) in [
            (insert.is_some(), "'insert'"),
            (regex, "'regex: true'"),
            (replace_all, "'replace_all: true'"),
        ] {
            if invalid {
                errors.push(format!("'end_target' cannot be combined with {flag}"));
            }
        }
    }

    let symbol = match raw.get("symbol") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.trim().to_owned()),
        Some(_) => {
            errors.push("'symbol' must be a non-empty name".into());
            None
        }
    };
    if symbol.is_some() && (start_line.is_some() || end_line.is_some()) {
        errors.push("'symbol' cannot be combined with start_line or end_line".into());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(EditHunk {
        symbol,
        config_path: None,
        patch_anchor: None,
        target,
        replacement,
        end_target,
        insert,
        start_line,
        end_line,
        replace_all,
        ignore_indentation,
        regex,
        regex_flags,
    })
}

enum JsonArrayDecodeError {
    Corrupted(Value),
    InvalidJson(String),
    WrongType,
}

fn decode_json_array_or_corrupt(input: Option<&Value>) -> Result<Vec<Value>, JsonArrayDecodeError> {
    match parse_maybe_json_array(input) {
        Ok(arr) => Ok(arr),
        Err(ArrayParseError::CorruptedLiteral { value, .. }) => {
            Err(JsonArrayDecodeError::Corrupted(value))
        }
        Err(ArrayParseError::WrongType { .. })
            if matches!(input, Some(Value::Bool(_) | Value::Null)) =>
        {
            Err(JsonArrayDecodeError::Corrupted(
                input.cloned().unwrap_or(Value::Null),
            ))
        }
        Err(ArrayParseError::InvalidJson { detail }) => {
            Err(JsonArrayDecodeError::InvalidJson(detail))
        }
        Err(_) => Err(JsonArrayDecodeError::WrongType),
    }
}

pub(crate) fn parse_and_normalize_input_edits(
    edits_input: Option<&Value>,
    max_bytes: usize,
) -> Result<Vec<ParsedJsonEdit>, ToolOutput> {
    let raw_edits = match decode_json_array_or_corrupt(edits_input) {
        Ok(arr) => arr,
        Err(JsonArrayDecodeError::Corrupted(value)) => {
            return Err(corrupted_edits_error(
                &[CorruptedItem {
                    label: "edits".to_string(),
                    value,
                    expected: "an array of edit objects".to_string(),
                }],
                max_bytes,
            ));
        }
        Err(JsonArrayDecodeError::InvalidJson(detail)) => {
            return Err(example_error_result(
                &format!("Error: 'edits' is not a valid JSON array (0 files modified): {detail}"),
                max_bytes,
            ));
        }
        Err(JsonArrayDecodeError::WrongType) => {
            return Err(example_error_result(
                "Error: 'edits' must be a non-empty JSON array string (or array) of file edit objects.",
                max_bytes,
            ));
        }
    };

    if raw_edits.is_empty() {
        return Err(corrupted_edits_error(
            &[CorruptedItem {
                label: "edits".to_string(),
                value: Value::Array(Vec::new()),
                expected: "a non-empty array of edit objects".to_string(),
            }],
            max_bytes,
        ));
    }
    if raw_edits.len() > MAX_EDITS_PER_CALL {
        return Err(ToolOutput::err(format!(
            "Error: 'edits' supports at most {MAX_EDITS_PER_CALL} file entries per call."
        )));
    }

    let mut corrupted_items = Vec::new();
    let mut invalid_hunk_result: Option<ToolOutput> = None;
    let mut parsed_edits = Vec::with_capacity(raw_edits.len());

    for (i, raw_entry) in raw_edits.iter().enumerate() {
        let Some(entry_obj) = raw_entry.as_object() else {
            corrupted_items.push(CorruptedItem {
                label: format!("edits[{i}]"),
                value: raw_entry.clone(),
                expected: "an edit object".to_string(),
            });
            continue;
        };

        let mut entry_errors = collect_unknown_edit_entry_key_errors(entry_obj);
        let mut normalized_hunks = Vec::new();
        let mut active_flat_keys: Vec<&str> = entry_obj
            .iter()
            .filter(|(k, v)| active_hunk_key(k, v))
            .map(|(k, _)| k.as_str())
            .collect();
        active_flat_keys.sort_unstable();
        let has_flat_hunk = !active_flat_keys.is_empty();

        let path = match entry_obj.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() && !s.contains('\0') => Some(s.clone()),
            _ => None,
        };
        let type_error = |key: &str, expected: &str, value: &Value| {
            // Validation already prefixes entries with edits[i] when the path is unusable.
            let field = if path.is_some() {
                format!("edits[{i}].{key}")
            } else {
                key.to_owned()
            };
            format!("'{field}' must be {expected} (got {})", value_kind(value))
        };
        let optional_string = |key: &str, errors: &mut Vec<String>| match entry_obj.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(value) => {
                errors.push(type_error(key, "a string", value));
                None
            }
        };
        let create = optional_string("create", &mut entry_errors);
        let mut flag = |key: &str| {
            bool_or_default(entry_obj.get(key)).unwrap_or_else(|value| {
                entry_errors.push(type_error(key, "a boolean", value));
                false
            })
        };
        let overwrite = flag("overwrite");
        let allow_truncation = flag("allow_truncation");
        let delete = flag("delete");
        let rename_to = match entry_obj.get("rename_to") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() && !s.contains('\0') => Some(s.clone()),
            Some(value) => {
                entry_errors.push(type_error("rename_to", "a non-empty string path", value));
                None
            }
        };

        let expected_rev = optional_string("expected_rev", &mut entry_errors);
        let patch = optional_string("patch", &mut entry_errors);
        let config_path = optional_string("config_path", &mut entry_errors);
        let ast_value = entry_obj.get("ast").filter(|value| !value.is_null());
        let ast = match ast_value
            .map(|raw| parse_ast_edit(raw, path.as_deref()))
            .transpose()
        {
            Ok(edit) => edit,
            Err(err) => {
                entry_errors.push(err);
                None
            }
        };
        let symbol_edits = match entry_obj
            .get("symbol_edits")
            .filter(|v| !v.is_null())
            .map(parse_symbol_edits)
            .transpose()
        {
            Ok(edits) => edits.unwrap_or_default(),
            Err(err) => {
                entry_errors.push(err);
                Vec::new()
            }
        };
        let symbol_key = ["replace_symbol", "insert_symbol", "delete_symbol"]
            .into_iter()
            .find(|key| entry_obj.get(*key).is_some_and(|value| !value.is_null()));
        let has_symbol_op = symbol_key.is_some();
        let mut replace_symbol = None;
        let mut insert_symbol = None;
        let has_other_op = ast.is_some()
            || !symbol_edits.is_empty()
            || config_path.is_some()
            || patch.is_some()
            || create.is_some()
            || delete
            || rename_to.is_some()
            || has_flat_hunk
            || has_symbol_op;
        let has_patch_conflicting_hunks = entry_obj
            .get("hunks")
            .is_some_and(|v| !v.is_null() && !matches!(v, Value::Array(arr) if arr.is_empty()));
        if let Some(op_name) = symbol_key {
            if patch.is_some() {
                entry_errors.push(format!("'{op_name}' cannot be combined with 'patch'"));
            }
            if create.is_some() {
                entry_errors.push(format!("'{op_name}' cannot be combined with 'create'"));
            }
            if delete {
                entry_errors.push(format!("'{op_name}' cannot be combined with 'delete'"));
            }
            for k in &active_flat_keys {
                if !matches!(*k, "replacement" | "insert") {
                    entry_errors.push(format!("'{op_name}' cannot be combined with '{k}'"));
                }
            }
            match parse_symbol_op(entry_obj) {
                Ok(op) => {
                    let mut payload = EditHunk {
                        replacement: op.replacement,
                        ..Default::default()
                    };
                    match op.kind {
                        SymbolEditKind::Insert(side) => {
                            insert_symbol = Some(op.symbol);
                            payload.insert = Some(side);
                        }
                        SymbolEditKind::Replace => replace_symbol = Some(op.symbol),
                    }
                    normalized_hunks.push(payload);
                }
                Err(err) => entry_errors.push(err),
            }
        }
        let patch_ignore_indentation = if patch.is_some() {
            parse_bool_field(entry_obj, "ignore_indentation", &mut entry_errors)
        } else {
            false
        };
        let has_patch_conflicting_flat =
            active_flat_keys.iter().any(|k| *k != "ignore_indentation");
        let has_effective_flat_hunk =
            has_flat_hunk && !(patch.is_some() && !has_patch_conflicting_flat);
        if patch.is_some()
            && (has_patch_conflicting_flat
                || has_patch_conflicting_hunks
                || create.is_some()
                || delete)
        {
            entry_errors.push(
                "'patch' is exclusive with flat hunk fields, 'hunks', 'create', and 'delete'"
                    .to_string(),
            );
        }
        if let Some(pointer) = config_path {
            if has_symbol_op
                || !symbol_edits.is_empty()
                || ast.is_some()
                || has_patch_conflicting_hunks
                || active_flat_keys != ["replacement"]
            {
                entry_errors
                    .push("'config_path' requires only 'replacement' as its literal value".into());
            } else if let Some(Value::String(value)) = entry_obj.get("replacement") {
                normalized_hunks.push(EditHunk {
                    config_path: Some(pointer),
                    replacement: value.clone(),
                    ..Default::default()
                });
            } else {
                entry_errors.push("'config_path' requires a 'replacement' string".into());
            }
        } else if has_effective_flat_hunk && !has_symbol_op {
            let listed_keys = active_flat_keys
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(", ");
            let has_flat_text_key = active_flat_keys
                .iter()
                .any(|k| matches!(*k, "target" | "replacement"));
            if has_patch_conflicting_hunks {
                if has_flat_text_key {
                    entry_errors.push(format!(
                        "cannot combine flat hunk fields ({listed_keys}) with 'hunks'"
                    ));
                } else {
                    entry_errors.push(format!(
                        "hunk option field(s) {listed_keys} cannot be set alongside 'hunks'; place them inside each item of 'hunks[]' instead"
                    ));
                }
            } else if create.is_some() || delete {
                entry_errors.push(format!(
                    "cannot combine flat hunk fields ({listed_keys}) with 'create' or 'delete'"
                ));
            } else if patch.is_none() {
                let flat_hunk_map: Map<String, Value> = entry_obj
                    .iter()
                    .filter(|(k, v)| is_flat_hunk_key(k) && !v.is_null())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                match normalize_edit_hunk(&flat_hunk_map) {
                    Ok(hunk) => normalized_hunks.push(hunk),
                    Err(errs) => {
                        entry_errors.extend(errs.into_iter().map(|m| format!("hunk #1: {m}")));
                    }
                }
            }
        }
        if let Some(raw_hunks) = entry_obj.get("hunks")
            && !(raw_hunks.is_null() && has_other_op)
            && (!has_effective_flat_hunk || has_symbol_op)
        {
            match decode_json_array_or_corrupt(Some(raw_hunks)) {
                Err(JsonArrayDecodeError::Corrupted(value)) => {
                    corrupted_items.push(CorruptedItem {
                        label: format!("edits[{i}].hunks"),
                        value,
                        expected: "an array of hunk objects".to_string(),
                    });
                    continue;
                }
                Err(JsonArrayDecodeError::InvalidJson(detail)) => {
                    invalid_hunk_result.get_or_insert_with(|| {
                        example_error_result(
                            &format!(
                                "Error: 'edits[{i}].hunks' is not a valid JSON array (0 files modified): {detail}"
                            ),
                            max_bytes,
                        )
                    });
                    continue;
                }
                Err(JsonArrayDecodeError::WrongType) => {
                    invalid_hunk_result.get_or_insert_with(|| {
                        example_error_result(
                            &format!(
                                "Error: 'edits[{i}].hunks' must be a JSON array string (or array) of hunk objects (0 files modified)."
                            ),
                            max_bytes,
                        )
                    });
                    continue;
                }
                Ok(hunk_arr) => {
                    let mut hunk_corrupted = false;
                    let mut resolved = Vec::with_capacity(hunk_arr.len());
                    for (j, raw_hunk) in hunk_arr.iter().enumerate() {
                        let Some(hunk_obj) = raw_hunk.as_object() else {
                            corrupted_items.push(CorruptedItem {
                                label: format!("edits[{i}].hunks[{j}]"),
                                value: raw_hunk.clone(),
                                expected: "a hunk object".to_string(),
                            });
                            hunk_corrupted = true;
                            continue;
                        };
                        match normalize_edit_hunk(hunk_obj) {
                            Ok(hunk) => resolved.push(hunk),
                            Err(errs) => {
                                entry_errors.extend(
                                    errs.into_iter().map(|m| format!("hunk #{}: {m}", j + 1)),
                                );
                            }
                        }
                    }
                    if hunk_corrupted {
                        continue;
                    }
                    normalized_hunks.extend(resolved);
                }
            }
        }

        if (has_symbol_op || !symbol_edits.is_empty() || ast.is_some())
            && normalized_hunks.iter().any(|h| h.config_path.is_some())
        {
            entry_errors
                .push("'config_path' requires only 'replacement' as its literal value".into());
        }

        parsed_edits.push(ParsedJsonEdit {
            path,
            patch,
            ast,
            ignore_indentation: patch_ignore_indentation,
            expected_rev,
            hunks: normalized_hunks,
            create,
            overwrite,
            allow_truncation,
            delete,
            rename_to,
            replace_symbol,
            insert_symbol,
            symbol_edits,
            entry_errors,
        });
    }

    if !corrupted_items.is_empty() {
        return Err(corrupted_edits_error(&corrupted_items, max_bytes));
    }
    if let Some(err_out) = invalid_hunk_result {
        return Err(err_out);
    }
    Ok(parsed_edits)
}
