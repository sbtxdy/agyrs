mod manifests;

use self::manifests::{Kind, Manifest, Membership};
use super::{Context, MAX_FILE_BYTES, WalkedFile, read_current_text};
use crate::affected_tests::rust_source_has_tests;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::lang::is_test_path;
use agyrs_core::paths::parent_posix;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) fn is_manifest(path: &str) -> bool {
    Kind::manifest(path).is_some()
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
        Some("main" | "lib" | "index" | "__init__" | "__main__" | "Program") => 0,
        Some("mod" | "app" | "server") => 1,
        _ => 2,
    };
    (rank, path.len(), path)
}

fn is_module_test(path: &str) -> bool {
    let file = Path::new(path);
    if is_test_path(file) || path.starts_with("tests/") {
        return true;
    }
    let stem = file
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    match Kind::source(path) {
        Some(Kind::Cmake | Kind::Dotnet | Kind::Python) => {
            path.split('/')
                .any(|dir| dir.eq_ignore_ascii_case("tests") || dir.eq_ignore_ascii_case("test"))
                || stem.ends_with("Tests")
                || stem.ends_with("Test")
                || stem.starts_with("test_")
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
        }
        _ => false,
    }
}

#[derive(Default)]
struct Module<'a> {
    count: usize,
    entry: Option<&'a str>,
    tests: Vec<&'a str>,
    rust_files: Vec<&'a str>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Project {
    Loose,
    Single(usize),
    Shared(Vec<usize>),
    Ambiguous(Vec<usize>),
    Incomplete,
}

fn project_dir(path: &str) -> &str {
    let parent = parent_posix(path);
    if parent.is_empty() { "." } else { parent }
}

fn dotnet_project(
    path: &str,
    local: &[usize],
    linked: &[usize],
    manifests: &[Manifest<'_>],
) -> Option<Project> {
    let mut owners = Vec::new();
    let mut implicit = false;
    let mut unknown = false;
    for &index in local {
        match manifests[index].membership(path) {
            Membership::Removed => continue,
            Membership::Default => implicit = true,
            Membership::Unknown => unknown = true,
            Membership::Included => {}
        }
        owners.push(index);
    }
    // A linked source may live outside its project. Only an explicit item can
    // claim it, and only if it was already visible to the workspace walk.
    for &index in linked {
        if !local.contains(&index) && manifests[index].membership(path) == Membership::Included {
            owners.push(index);
        }
    }
    match owners.as_slice() {
        [] if local.is_empty() => Some(Project::Loose),
        [] => None,
        [index] if !unknown => Some(Project::Single(*index)),
        _ if implicit || unknown => Some(Project::Ambiguous(owners)),
        _ => Some(Project::Shared(owners)),
    }
}

pub(super) fn modules(context: &mut Context<'_>, files: &[WalkedFile]) -> Vec<String> {
    let mut manifests = Vec::new();
    let mut projects = BTreeMap::<_, Vec<usize>>::new();
    let mut missing_projects = BTreeMap::new();
    for (index, (file, kind)) in files
        .iter()
        .filter_map(|file| Some((file, Kind::manifest(&file.rel_path)?)))
        .enumerate()
    {
        if context.expired() {
            context.incomplete = true;
            break;
        }
        let source = if index < 128 {
            read_current_text(&file.abs_path, MAX_FILE_BYTES, None)
        } else {
            None
        };
        let Some((text, _)) = source else {
            context.incomplete = true;
            if kind == Kind::Dotnet {
                // A skipped sibling still prevents proving exclusive ownership.
                let dir = project_dir(&file.rel_path);
                projects.entry((dir, kind)).or_default();
                missing_projects
                    .entry(dir)
                    .or_insert(file.rel_path.as_str());
            }
            continue;
        };
        if let Some(info) = Manifest::parse(&file.rel_path, &text, kind) {
            manifests.push(info);
        }
    }
    // Keep projects of different ecosystems distinct even at the same root.
    let mut linked = Vec::new();
    let mut names = BTreeMap::new();
    let mut groups = BTreeMap::<(&str, Project), Module<'_>>::new();
    for (index, info) in manifests.iter().enumerate() {
        let dir = project_dir(info.path);
        projects.entry((dir, info.kind)).or_default().push(index);
        if info.links_sources() {
            linked.push(index);
        }
        if !matches!(info.kind, Kind::Cargo | Kind::Node) {
            groups.entry((dir, Project::Single(index))).or_default();
        }
        for target in &info.targets {
            let label = match info.kind {
                Kind::Cmake if target != info.path => target.as_str(),
                _ => info.name.as_deref().unwrap_or(target),
            };
            names.insert((info.kind, target.as_str()), label);
        }
    }
    for file in files {
        if context.expired() {
            context.incomplete = true;
            break;
        }
        let path = file.rel_path.as_str();
        if is_manifest(path) {
            continue;
        }
        let kind = Kind::source(path);
        let (dir, local) = kind
            .and_then(|kind| {
                path.rmatch_indices('/')
                    .map(|(offset, _)| &path[..offset])
                    .chain(["."])
                    .find_map(|dir| {
                        projects
                            .get(&(dir, kind))
                            .map(|indices| (dir, indices.as_slice()))
                    })
            })
            .unwrap_or_else(|| (group(path), &[]));
        let project = match kind {
            Some(Kind::Dotnet) if missing_projects.contains_key(dir) => Project::Incomplete,
            Some(Kind::Dotnet) => {
                let Some(project) = dotnet_project(path, local, &linked, &manifests) else {
                    continue;
                };
                project
            }
            _ => local
                .first()
                .map_or(Project::Loose, |&index| Project::Single(index)),
        };
        let dir = match &project {
            Project::Single(index) => project_dir(manifests[*index].path),
            _ => dir,
        };
        let module = groups.entry((dir, project)).or_default();
        if is_module_test(path) {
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
    for ((dir, project), mut module) in groups {
        if context.expired() {
            context.incomplete = true;
            break;
        }
        let info = match &project {
            Project::Single(index) => Some(&manifests[*index]),
            _ => None,
        };
        let path = module
            .entry
            .or_else(|| info.map(|item| item.path))
            .or_else(|| {
                module.tests.first().copied().filter(|_| {
                    matches!(
                        project,
                        Project::Shared(_) | Project::Ambiguous(_) | Project::Incomplete
                    )
                })
            });
        let Some(path) = path else {
            continue;
        };
        let mut entry = format!("{dir} ({})  {path}", module.count);
        let mut description = info.and_then(|info| info.description.clone());
        if description.is_none()
            && module.entry.is_some()
            && entries.len() < 64
            && !context.expired()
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
            let deps: BTreeSet<_> = info
                .dependencies
                .iter()
                .filter(|name| !info.targets.contains(*name))
                .filter_map(|name| names.get(&(info.kind, name.as_str())).copied())
                .collect();
            if !deps.is_empty() {
                entry.push_str(&format!(
                    "  deps: {}",
                    deps.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        if let Some(test) = module.tests.iter().min_by_key(|path| priority(path)) {
            entry.push_str(&format!("  test files ({}): {test}", module.tests.len()));
        } else {
            module.rust_files.sort_by_key(|path| priority(path));
            for candidate in module.rust_files.into_iter().take(8) {
                if probes == 0 || context.expired() {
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
        if let Some(info) = info
            && !matches!(info.kind, Kind::Cargo | Kind::Node)
            && let Some(name) = &info.name
        {
            entry.push_str(&format!("  project: {}", slice_safe_chars(name, 120)));
        }
        if project == Project::Incomplete {
            entry.push_str(&format!(
                "  ambiguous projects: incomplete scan of {}",
                missing_projects[dir]
            ));
        } else if let Project::Shared(indices) | Project::Ambiguous(indices) = &project {
            entry.push_str(if matches!(project, Project::Shared(_)) {
                "  shared projects: "
            } else {
                "  ambiguous projects: "
            });
            let candidates: Vec<_> = indices.iter().take(4).map(|&i| manifests[i].path).collect();
            entry.push_str(&candidates.join(", "));
            if indices.len() > candidates.len() {
                entry.push_str(&format!(", +{} more", indices.len() - candidates.len()));
            }
        }
        entries.push(entry);
    }
    entries
}
