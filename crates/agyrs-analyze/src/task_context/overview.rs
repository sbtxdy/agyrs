use super::{Context, MAX_FILE_BYTES, WalkedFile, read_current_text};
use crate::affected_tests::rust_source_has_tests;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::test_base;
use agyrs_core::toml::{parse_toml_string, strip_toml_comment};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

pub(super) fn is_manifest(path: &str) -> bool {
    matches!(path.rsplit('/').next(), Some("Cargo.toml" | "package.json"))
}

#[derive(Default)]
struct Manifest {
    name: Option<String>,
    description: Option<String>,
    dependencies: BTreeSet<String>,
    rust: bool,
}

fn manifest(path: &str, text: &str) -> Option<Manifest> {
    if path.ends_with("package.json") {
        let package: Value = serde_json::from_str(text).ok()?;
        return Some(Manifest {
            rust: false,
            name: package["name"].as_str().map(str::to_owned),
            description: package["description"].as_str().map(str::to_owned),
            dependencies: package["dependencies"]
                .as_object()
                .into_iter()
                .flat_map(|deps| deps.keys().cloned())
                .collect(),
        });
    }
    let mut result = Manifest {
        rust: true,
        ..Default::default()
    };
    let mut section = "";
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = strip_toml_comment(raw).trim();
        if line.starts_with('[') {
            section = line;
        } else if let Some((key, value)) = line.split_once('=') {
            match (section, key.trim()) {
                ("[package]", "name") => result.name = parse_toml_string(value),
                ("[package]", "description") => result.description = parse_toml_string(value),
                ("[dependencies]", name) => {
                    let name = name
                        .split_once('.')
                        .map_or(name, |(name, _)| name.trim_end());
                    result
                        .dependencies
                        .insert(name.trim_matches(['\'', '"']).to_owned());
                }
                _ => {}
            }
        }
    }
    result.name.as_ref()?;
    Some(result)
}

fn group(path: &str) -> &str {
    let mut parts = path.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (_, None, _) => ".",
        (
            Some(first @ ("crates" | "packages" | "apps" | "src" | "libs")),
            Some(second),
            Some(_),
        ) => &path[..first.len() + 1 + second.len()],
        (Some(first), ..) => first,
        _ => ".",
    }
}

fn priority(path: &str) -> (u8, usize, &str) {
    let stem = Path::new(path).file_stem().and_then(|name| name.to_str());
    let rank = match stem {
        Some("main" | "lib" | "index" | "__init__" | "__main__") => 0,
        Some("mod" | "app" | "server") => 1,
        _ => 2,
    };
    (rank, path.len(), path)
}

#[derive(Default)]
struct Module<'a> {
    count: usize,
    entry: Option<&'a str>,
    tests: Vec<&'a str>,
    rust_files: Vec<&'a str>,
}

pub(super) fn modules(context: &mut Context<'_>, files: &[WalkedFile]) -> Vec<String> {
    let mut manifests = BTreeMap::new();
    for (index, file) in files
        .iter()
        .filter(|file| is_manifest(&file.rel_path))
        .enumerate()
    {
        if index >= 128 || Instant::now() >= context.deadline {
            context.incomplete = true;
            break;
        }
        if let Some((text, _)) = read_current_text(&file.abs_path, MAX_FILE_BYTES, None)
            && let Some(info) = manifest(&file.rel_path, &text)
        {
            let dir = file.rel_path.rsplit_once('/').map_or(".", |(dir, _)| dir);
            manifests.insert(dir, info);
        }
    }
    let names: BTreeSet<_> = manifests
        .values()
        .filter_map(|info| Some((info.rust, info.name.as_deref()?)))
        .collect();
    let mut groups = BTreeMap::<&str, Module<'_>>::new();
    for file in files {
        let path = file.rel_path.as_str();
        if is_manifest(path) {
            continue;
        }
        let directory = path
            .rmatch_indices('/')
            .map(|(offset, _)| &path[..offset])
            .chain(["."])
            .find(|dir| manifests.contains_key(dir))
            .unwrap_or_else(|| group(path));
        let module = groups.entry(directory).or_default();
        if test_base(Path::new(path)).is_some() || path.starts_with("tests/") {
            module.tests.push(path);
        } else {
            module.count += 1;
            if path.ends_with(".rs") {
                module.rust_files.push(path);
            }
            if module
                .entry
                .is_none_or(|old| priority(path) < priority(old))
            {
                module.entry = Some(path);
            }
        }
    }
    let mut entries = Vec::new();
    let mut probes = 64;
    for (dir, mut module) in groups {
        let Some(path) = module.entry else { continue };
        let info = manifests.get(dir);
        let mut entry = format!("{dir} ({})  {path}", module.count);
        let mut description = info.and_then(|info| info.description.clone());
        if description.is_none()
            && entries.len() < 64
            && Instant::now() < context.deadline
            && let Some((text, _)) =
                read_current_text(&context.root.join(path), MAX_FILE_BYTES, None)
        {
            description = text.lines().take(12).find_map(|line| {
                line.strip_prefix("//!")
                    .or_else(|| line.strip_prefix("///"))
                    .or_else(|| {
                        ["\"\"\"", "'''"].into_iter().find_map(|quote| {
                            line.strip_prefix(quote)
                                .map(|doc| doc.trim_end().trim_end_matches(quote))
                        })
                    })
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
            });
        }
        if let Some(description) = description {
            entry.push_str("  ");
            entry.push_str(slice_safe_chars(
                description.lines().next().unwrap_or_default(),
                160,
            ));
        }
        if let Some(info) = info {
            let deps: Vec<_> = info
                .dependencies
                .iter()
                .map(String::as_str)
                .filter(|name| names.contains(&(info.rust, *name)))
                .collect();
            if !deps.is_empty() {
                entry.push_str(&format!("  deps: {}", deps.join(", ")));
            }
        }
        if let Some(test) = module.tests.iter().min_by_key(|path| priority(path)) {
            entry.push_str(&format!("  test files ({}): {test}", module.tests.len()));
        } else {
            module.rust_files.sort_by_key(|path| priority(path));
            for candidate in module.rust_files.into_iter().take(8) {
                if probes == 0 || Instant::now() >= context.deadline {
                    break;
                }
                probes -= 1;
                if let Some((source, _)) =
                    read_current_text(&context.root.join(candidate), MAX_FILE_BYTES, None)
                    && rust_source_has_tests(&source)
                {
                    entry.push_str(&format!("  inline tests: {candidate}"));
                    break;
                }
            }
        }
        entries.push(entry);
    }
    entries
}
