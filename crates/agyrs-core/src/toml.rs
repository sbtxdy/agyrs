//! Lightweight TOML line/array helpers and `Cargo.toml` metadata parser shared across crates.

/// Strips a trailing `# ...` TOML comment while respecting single- and double-quoted strings.
pub fn strip_toml_comment(line: &str) -> &str {
    let (mut in_double, mut in_single, mut escaped) = (false, false, false);
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

/// Parses a single-line TOML basic (`"..."`) or literal (`'...'`) quoted string value.
pub fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split_once('\'').map(|(val, _)| val.to_string())
    } else {
        None
    }
}

/// Extracts non-empty quoted string literals up to the first closing `]` in a TOML array fragment.
pub fn extract_toml_string_array(raw: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                let mut val = String::new();
                let mut escaped = false;
                for c in chars.by_ref() {
                    if escaped {
                        val.push(c);
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        break;
                    } else {
                        val.push(c);
                    }
                }
                if !val.is_empty() {
                    items.push(val);
                }
            }
            '\'' => {
                let mut val = String::new();
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    val.push(c);
                }
                if !val.is_empty() {
                    items.push(val);
                }
            }
            ']' => break,
            _ => {}
        }
    }
    items
}

/// Subset of `Cargo.toml` fields needed for snapshots and Rust workspace resolution.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CargoManifestInfo {
    pub package_name: Option<String>,
    pub lib_name: Option<String>,
    pub lib_path: Option<String>,
    pub is_workspace: bool,
    pub workspace_members: Vec<String>,
    pub workspace_exclude: Vec<String>,
}

/// Returns true if `raw` contains a closing `]` outside quoted TOML strings.
fn contains_unquoted_close_bracket(raw: &str) -> bool {
    let (mut in_double, mut in_single, mut escaped) = (false, false, false);
    for ch in raw.chars() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                ']' => return true,
                _ => {}
            }
        }
    }
    false
}

/// Parses `[package].name`, `[lib].path`, `[workspace].members`, and `[workspace].exclude` from `Cargo.toml` text.
pub fn parse_cargo_toml_str(raw: &str) -> CargoManifestInfo {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    #[derive(Clone, Copy)]
    enum ActiveArray {
        Members,
        Exclude,
    }

    let mut info = CargoManifestInfo::default();
    let mut section = String::new();
    let mut active_array: Option<ActiveArray> = None;
    let mut members_buf = String::new();
    let mut exclude_buf = String::new();

    for line in raw.lines() {
        let cleaned = strip_toml_comment(line).trim();
        if cleaned.is_empty() {
            continue;
        }
        if let Some(inner) = cleaned.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            active_array = None;
            if inner.starts_with('[') && inner.ends_with(']') {
                section.clear();
            } else if !inner.starts_with('[') {
                section = inner.trim().to_string();
                if section == "workspace" {
                    info.is_workspace = true;
                }
            }
            continue;
        }
        if let Some(kind) = active_array {
            let buf = match kind {
                ActiveArray::Members => &mut members_buf,
                ActiveArray::Exclude => &mut exclude_buf,
            };
            buf.push(' ');
            buf.push_str(cleaned);
            if contains_unquoted_close_bracket(cleaned) {
                active_array = None;
            }
            continue;
        }
        let Some((key, val)) = cleaned.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match (section.as_str(), key) {
            ("package", "name") if info.package_name.is_none() => {
                info.package_name = parse_toml_string(val);
            }
            ("lib", "name") if info.lib_name.is_none() => {
                info.lib_name = parse_toml_string(val);
            }
            ("lib", "path") if info.lib_path.is_none() => {
                info.lib_path = parse_toml_string(val);
            }
            ("workspace", "members") if members_buf.is_empty() => {
                if let Some(after_bracket) = val.strip_prefix('[') {
                    members_buf.push_str(after_bracket);
                    if !contains_unquoted_close_bracket(after_bracket) {
                        active_array = Some(ActiveArray::Members);
                    }
                }
            }
            ("workspace", "exclude") if exclude_buf.is_empty() => {
                if let Some(after_bracket) = val.strip_prefix('[') {
                    exclude_buf.push_str(after_bracket);
                    if !contains_unquoted_close_bracket(after_bracket) {
                        active_array = Some(ActiveArray::Exclude);
                    }
                }
            }
            _ => {}
        }
    }

    if !members_buf.is_empty() {
        info.workspace_members = extract_toml_string_array(&members_buf);
    }
    if !exclude_buf.is_empty() {
        info.workspace_exclude = extract_toml_string_array(&exclude_buf);
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_manifest_package_lib_and_workspace_members() {
        assert_eq!(
            parse_cargo_toml_str("\u{feff}[package]\nname = 'demo'")
                .package_name
                .as_deref(),
            Some("demo")
        );
        let raw = r#"
[package]
name = "demo-crate" # inline comment

[lib]
path = 'src/custom_lib.rs'

[workspace]
members = [
  "crates/a",
  'crates/b',
]
"#;
        let info = parse_cargo_toml_str(raw);
        assert_eq!(info.package_name.as_deref(), Some("demo-crate"));
        assert_eq!(info.lib_path.as_deref(), Some("src/custom_lib.rs"));
        assert!(info.is_workspace);
        assert_eq!(info.workspace_members, vec!["crates/a", "crates/b"]);
    }

    #[test]
    fn array_of_tables_resets_section_and_parses_lib_name_and_inline_members() {
        let raw = r#"
[workspace]
members = ["crates/one", "crates/two"]

[package]
name = "svc-pkg"

[lib]
name = "svc_custom"
crate-type = ["rlib"]

[[bin]]
name = "svc-cli"
path = "src/bin/cli.rs"

[[test]]
name = "it"
path = "tests/it.rs"

[[bench]]
name = "perf"
path = "benches/perf.rs"
"#;
        let info = parse_cargo_toml_str(raw);
        assert_eq!(info.package_name.as_deref(), Some("svc-pkg"));
        assert_eq!(info.lib_name.as_deref(), Some("svc_custom"));
        assert_eq!(
            info.lib_path, None,
            "[[bin]]/[[test]]/[[bench]] path must not leak into [lib].path"
        );
        assert!(info.is_workspace);
        assert_eq!(info.workspace_members, vec!["crates/one", "crates/two"]);
        assert!(info.workspace_exclude.is_empty());
    }

    #[test]
    fn parses_workspace_exclude_without_confusing_package_exclude_or_comments() {
        let raw = r#"
[package]
name = "root-pkg"
exclude = ["fixtures/**", "docs/**"]

[workspace]
# exclude = ["commented-out"]
members = ["crates/*"]
exclude = [
  "crates/excluded",
  'examples/sandbox',
]
"#;
        let info = parse_cargo_toml_str(raw);
        assert!(info.is_workspace);
        assert_eq!(info.workspace_members, vec!["crates/*"]);
        assert_eq!(
            info.workspace_exclude,
            vec!["crates/excluded", "examples/sandbox"]
        );
    }
}
