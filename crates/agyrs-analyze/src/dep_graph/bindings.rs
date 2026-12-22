//! File-level imports and reexports shared by static analysis and the call cache.
use super::resolve::js_ts::TsProject;
use super::resolve::{ImportResolver, ResolvedImport};
use agyrs_core::{CallFunction, ImportedModule};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Bindings {
    pub files: HashSet<String>,
    pub lines: HashSet<usize>,
    pub(crate) names: HashMap<String, HashSet<String>>,
    aliases: HashMap<String, String>,
    modules: HashMap<String, String>,
    namespaces: HashSet<String>,
    pub exports: Reexports,
}

/// Exported name to the original symbol and file, including files with no functions.
pub(crate) type Reexports = HashMap<String, Vec<(String, String)>>;

impl Bindings {
    /// The syntax cache accounts for shared bindings independently of link snapshots.
    pub(crate) fn link_weight(&self) -> usize {
        fn strings(values: &HashSet<String>) -> usize {
            values.capacity() * 32 + values.iter().map(String::capacity).sum::<usize>()
        }
        size_of::<Self>()
            + self.exports.capacity() * 64
            + self
                .exports
                .iter()
                .map(|(name, entries)| {
                    name.capacity()
                        + entries.capacity() * size_of::<(String, String)>()
                        + entries
                            .iter()
                            .map(|(original, path)| original.capacity() + path.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>()
            + strings(&self.files)
            + strings(&self.namespaces)
            + self.lines.capacity() * 16
            + self.names.capacity() * 96
            + self
                .names
                .iter()
                .map(|(key, paths)| key.capacity() + strings(paths))
                .sum::<usize>()
            + (self.aliases.capacity() + self.modules.capacity()) * 64
            + self
                .aliases
                .iter()
                .chain(&self.modules)
                .map(|(name, target)| name.capacity() + target.capacity())
                .sum::<usize>()
    }

    pub fn collect(
        source: &str,
        lines: &[&str],
        imports: &[ImportedModule],
        resolver: Option<&ImportResolver>,
    ) -> Self {
        Self::collect_in_project(source, lines, imports, resolver, None)
    }

    pub(crate) fn collect_in_project(
        source: &str,
        lines: &[&str],
        imports: &[ImportedModule],
        resolver: Option<&ImportResolver>,
        project: Option<&TsProject>,
    ) -> Self {
        let mut bindings = Self::default();
        for import in imports {
            if import.kind != "path" {
                bindings
                    .lines
                    .extend(import.line..=import.end_line_or_start());
            }
            let rust_use = import.kind == "use" && source.ends_with(".rs");
            if rust_use && let Some((prefix, name)) = import.specifier.rsplit_once("::") {
                let local = import.alias.as_deref().unwrap_or(name);
                let module = prefix.rsplit("::").next().unwrap_or(prefix);
                bindings.modules.insert(local.to_owned(), module.to_owned());
                // Git snapshots have no workspace resolver. The use item still
                // identifies the original name without proving a file edge.
                if resolver.is_none() && local != name {
                    bindings.aliases.insert(local.to_owned(), name.to_owned());
                }
            }
            let Some(ResolvedImport::Local(paths)) = resolver.map(|r| match project {
                Some(project) => r.resolve_js_ts(source, &import.specifier, Some(project)),
                None => r.resolve(source, import),
            }) else {
                continue;
            };
            if paths.is_empty() {
                continue;
            }
            let statement = lines
                .get(import.line.saturating_sub(1)..import.end_line_or_start())
                .unwrap_or_default();
            let reexport = import.is_reexport || source.ends_with("__init__.py");
            // The Rust extractor omits a qualified path already seen in `use`.
            if (rust_use || import.kind == "path") && import.specifier.contains("::") {
                bindings
                    .names
                    .entry(import.specifier.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
            if rust_use {
                let original = import.specifier.rsplit("::").next().unwrap_or_default();
                let local = import.alias.as_deref().unwrap_or(original);
                bindings.bind(original, local, &paths, reexport);
            } else if import.kind == "import" && source.ends_with(".py") {
                // Each `from` item already has its own specifier and alias in the AST.
                if statement
                    .first()
                    .is_some_and(|line| line.trim_start().starts_with("from "))
                {
                    let original = if import.alias.as_deref() == Some("*") {
                        "*"
                    } else {
                        import.specifier.rsplit('.').next().unwrap_or_default()
                    };
                    let local = import.alias.as_deref().unwrap_or(original);
                    bindings.bind(original, local, &paths, reexport);
                } else {
                    let original = import.specifier.split('.').next().unwrap_or_default();
                    let local = import.alias.as_deref().unwrap_or(original);
                    bindings.bind(original, local, &paths, false);
                    bindings.namespaces.insert(local.to_owned());
                }
            } else if matches!(import.kind.as_str(), "import" | "reexport") {
                let raw = statement.join(" ");
                let raw = raw
                    .split(';')
                    .find(|part| part.contains(&import.specifier))
                    .unwrap_or(&raw);
                let named = raw
                    .split_once('{')
                    .and_then(|(_, names)| names.split_once('}').map(|(names, _)| names))
                    .or_else(|| (reexport && raw.contains('*')).then_some("*"));
                if !reexport && let Some((clause, _)) = raw.split_once(" from ") {
                    let clause = clause
                        .trim()
                        .strip_prefix("import ")
                        .unwrap_or_default()
                        .trim();
                    if let Some(namespace) = clause
                        .rsplit(',')
                        .next()
                        .and_then(|part| part.trim().strip_prefix("* as "))
                    {
                        let local = namespace.trim();
                        bindings.bind(local, local, &paths, false);
                        bindings.namespaces.insert(local.to_owned());
                    }
                    if let Some(default) = clause.split(',').next().map(str::trim)
                        && !default.is_empty()
                        && !default.starts_with('{')
                        && !default.contains(' ')
                    {
                        bindings.bind(default, default, &paths, false);
                    }
                }
                if let Some(named) = named {
                    for name in named
                        .split(',')
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    {
                        let (original, local) = name.split_once(" as ").unwrap_or((name, name));
                        bindings.bind(original.trim(), local.trim(), &paths, reexport);
                    }
                }
            }
            bindings.files.extend(paths);
        }
        bindings
    }

    fn bind(&mut self, original: &str, local: &str, paths: &[String], reexport: bool) {
        self.names
            .entry(local.to_owned())
            .or_default()
            .extend(paths.iter().cloned());
        if local != original {
            self.aliases.insert(local.to_owned(), original.to_owned());
        }
        if reexport {
            self.exports
                .entry(local.to_owned())
                .or_default()
                .extend(paths.iter().map(|path| (original.to_owned(), path.clone())));
        }
    }

    pub fn imported_module(&self, local: &str) -> Option<&str> {
        self.modules.get(local).map(String::as_str)
    }

    pub(crate) fn binds_file(&self, local: &str, path: &str) -> Option<bool> {
        self.names.get(local).map(|paths| paths.contains(path))
    }

    pub(crate) fn imports_any<T>(&self, exports: &HashMap<String, T>) -> bool {
        self.files.iter().any(|path| exports.contains_key(path))
    }

    /// Only a namespace import exposes module-level functions as members.
    pub(crate) fn bind_namespace_members(&mut self, functions: &[CallFunction]) {
        if self.namespaces.is_empty() {
            return;
        }
        for site in functions.iter().flat_map(|f| &f.calls) {
            let Some(receiver) = site
                .receiver
                .as_ref()
                .filter(|r| self.namespaces.contains(*r))
            else {
                continue;
            };
            if let Some(paths) = self.names.get(receiver) {
                self.names
                    .insert(format!("{receiver}::{}", site.name), paths.clone());
            }
        }
    }

    pub(crate) fn namespace_member(&self, receiver: &str, name: &str, path: &str) -> bool {
        self.namespaces.contains(receiver)
            && self.binds_file(&format!("{receiver}::{name}"), path) == Some(true)
    }

    pub(crate) fn same_type_origin(&self, local: &str, other: &Self, owner: &str) -> bool {
        self.names
            .get(local)
            .zip(other.names.get(owner))
            .is_some_and(|(left, right)| {
                self.original(local) == other.original(owner) && !left.is_disjoint(right)
            })
    }

    /// The file resolver intentionally omits self-edges. Only recover an alias
    /// when the corresponding inline module actually declares that function.
    pub fn bind_inline_aliases(&mut self, imports: &[ImportedModule], functions: &[CallFunction]) {
        let inline: HashSet<_> = functions
            .iter()
            .filter(|function| function.module_scope.is_some())
            .map(|function| (function.owner.as_deref(), function.name.as_str()))
            .collect();
        if inline.is_empty() {
            return;
        }
        for import in imports {
            if import.kind == "use"
                && let Some(alias) = &import.alias
                && !self.names.contains_key(alias)
                && let Some((_, original)) = import.specifier.rsplit_once("::")
                && inline.contains(&(self.imported_module(alias), original))
            {
                self.aliases.insert(alias.clone(), original.to_owned());
            }
        }
    }

    /// Expand only the named binding, never every import of a forwarding module.
    pub fn expand_reexports<'a>(
        &mut self,
        mut lookup: impl FnMut(&str, &str) -> Option<&'a Reexports>,
    ) -> bool {
        let mut complete = true;
        for (local, paths) in &mut self.names {
            let original = self.aliases.get(local).map_or_else(
                || local.rsplit("::").next().unwrap_or(local),
                String::as_str,
            );
            let mut pending: Vec<_> = paths
                .iter()
                .map(|p| (original.to_owned(), p.clone()))
                .collect();
            let mut seen = HashSet::new();
            let mut leaves = HashSet::new();
            // Follow the selected name only. Cycles are keyed by both the
            // exporting file and the name, since one file can reexport aliases.
            while let Some((name, path)) = pending.pop() {
                if seen.len() == 256 {
                    complete = false;
                    break;
                }
                if !seen.insert((name.clone(), path.clone())) {
                    continue;
                }
                let origins = lookup(&path, &name)
                    .and_then(|exports| exports.get(&name).or_else(|| exports.get("*")));
                let Some(origins) = origins else {
                    leaves.insert(name);
                    continue;
                };
                let room = 256usize.saturating_sub(pending.len());
                complete &= origins.len() <= room;
                for (exported, target) in origins.iter().take(room) {
                    let next = if exported == "*" { &name } else { exported };
                    pending.push((next.clone(), target.clone()));
                    paths.insert(target.clone());
                    self.files.insert(target.clone());
                }
            }
            if leaves.len() == 1
                && let Some(name) = leaves.into_iter().next()
                && name != original
            {
                self.aliases.insert(local.clone(), name);
            }
        }
        complete
    }

    pub fn original<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    pub fn call_name<'a>(&'a self, name: &'a str, qualifier: Option<&str>) -> &'a str {
        match qualifier {
            Some(prefix) => self
                .aliases
                .get(&format!("{prefix}::{name}"))
                .map_or(name, String::as_str),
            None => self.original(name),
        }
    }

    pub fn aliases(&self) -> impl Iterator<Item = (&str, &str)> {
        self.aliases
            .iter()
            .map(|(alias, original)| (alias.as_str(), original.as_str()))
    }
}
