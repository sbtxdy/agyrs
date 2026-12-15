//! Resolve existing configuration values to byte ranges on the original, normalized snapshot.
use jsonc_parser::{ParseOptions, ast::Value, common::Ranged, parse_to_ast};
use std::ops::Range;
use std::path::Path;

pub(super) enum Document<'a> {
    Json(Value<'a>),
    Toml(toml_edit::Document<&'a str>),
}

fn pointer_segment(part: &str) -> Result<String, &'static str> {
    if part.split('~').skip(1).any(|s| !s.starts_with(['0', '1'])) {
        return Err("invalid JSON Pointer escape, use ~0 or ~1");
    }
    Ok(part.replace("~1", "/").replace("~0", "~"))
}

fn array_index(key: &str) -> Result<usize, &'static str> {
    let invalid = "array index must be a 0-based integer";
    if key.starts_with('+') || (key.len() > 1 && key.starts_with('0')) {
        return Err(invalid);
    }
    key.parse().map_err(|_| invalid)
}

fn allows_json_comments(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.starts_with("tsconfig")
        || name.starts_with("jsconfig")
        || name == "biome.json"
        || path
            .parent()
            .and_then(Path::file_name)
            .and_then(|dir| dir.to_str())
            .is_some_and(|dir| dir.eq_ignore_ascii_case(".vscode"))
}

impl<'a> Document<'a> {
    pub(super) fn parse(path: &Path, source: &'a str) -> Result<Self, String> {
        let extension = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "toml" => toml_edit::Document::parse(source)
                .map(Self::Toml)
                .map_err(|err| format!("invalid TOML: {}", err.message())),
            "json" | "jsonc" => {
                let comments = extension == "jsonc" || allows_json_comments(path);
                let options = ParseOptions {
                    allow_comments: comments,
                    allow_trailing_commas: comments,
                    allow_loose_object_property_names: false,
                    allow_missing_commas: false,
                    allow_single_quoted_strings: false,
                    allow_hexadecimal_numbers: false,
                    allow_unary_plus_numbers: false,
                    allow_bare_decimal_point_numbers: false,
                    allow_non_finite_numbers: false,
                    allow_extended_string_escapes: false,
                };
                parse_to_ast(source, &Default::default(), &options)
                    .map_err(|err| format!("invalid {extension}: {err}"))?
                    .value
                    .map(Self::Json)
                    .ok_or_else(|| "missing JSON value".into())
            }
            _ => Err("config_path supports .json, .jsonc and .toml".into()),
        }
    }

    pub(super) fn value_range(
        &self,
        pointer: &str,
        literal: &str,
    ) -> Result<Range<usize>, &'static str> {
        let parts = pointer
            .strip_prefix('/')
            .ok_or("use a JSON Pointer, e.g. /server/port")?
            .split('/')
            .map(pointer_segment);
        let missing = "path does not resolve to an existing value";
        match self {
            Self::Json(root) => {
                serde_json::from_str::<serde_json::Value>(literal)
                    .map_err(|_| "replacement must be one JSON value")?;
                let mut value = root;
                for part in parts {
                    let key = part?;
                    value = match value {
                        Value::Array(array) => {
                            array.elements.get(array_index(&key)?).ok_or(missing)?
                        }
                        Value::Object(object) => {
                            let mut named =
                                object.properties.iter().filter(|p| p.name.as_str() == key);
                            let property = named.next().ok_or(missing)?;
                            if named.next().is_some() {
                                return Err("ambiguous duplicate JSON key");
                            }
                            &property.value
                        }
                        _ => return Err(missing),
                    };
                }
                let range = value.range();
                Ok(range.start..range.end)
            }
            Self::Toml(document) => {
                // Require the full literal to be the value, excluding trailing keys or comments.
                let invalid = "replacement must be one TOML value";
                let assignment = format!("v={literal}");
                let parsed =
                    toml_edit::Document::parse(assignment.as_str()).map_err(|_| invalid)?;
                if parsed.get("v").and_then(toml_edit::Item::span) != Some(2..assignment.len()) {
                    return Err(invalid);
                }
                let mut value = document.as_item();
                for part in parts {
                    let key = part?;
                    value = if value.is_array() || value.is_array_of_tables() {
                        value.get(array_index(&key)?)
                    } else {
                        value.get(&key)
                    }
                    .ok_or(missing)?;
                }
                // An implicit dotted prefix spans the key token itself.
                if value
                    .as_inline_table()
                    .is_some_and(toml_edit::InlineTable::is_dotted)
                {
                    return Err(missing);
                }
                value
                    .as_value()
                    .and_then(toml_edit::Value::span)
                    .ok_or(missing)
            }
        }
    }
}
