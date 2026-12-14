//! Static evidence for a reference to a specific declaration. Only a conflicting
//! binding rules a name out. A bare name in another file is not a proven call.
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
use agyrs_core::{CallFunction, ImportedModule};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Resolution {
    Unrelated,
    Unknown,
    Bound,
    SameModule,
    Local,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SiteKind {
    Direct,
    Registration,
    FunctionValue,
    Reference,
    Unconfirmed,
}

impl SiteKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Registration => "registration",
            Self::FunctionValue => "function value",
            Self::Reference => "reference",
            Self::Unconfirmed => "unconfirmed",
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Bindings {
    pub files: HashSet<String>,
    pub lines: HashSet<usize>,
    names: HashMap<String, HashSet<String>>,
    aliases: HashMap<String, String>,
    modules: HashMap<String, String>,
    pub exports: Reexports,
}

/// Exported name to the original symbol and file, including files with no functions.
pub(crate) type Reexports = HashMap<String, Vec<(String, String)>>;

impl Bindings {
    /// Approximate retained bytes after trace has taken the re-export table.
    pub(crate) fn link_weight(&self) -> usize {
        fn strings(values: &HashSet<String>) -> usize {
            values.capacity() * 32 + values.iter().map(String::capacity).sum::<usize>()
        }
        debug_assert!(self.exports.is_empty());
        size_of::<Self>()
            + strings(&self.files)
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
            }
            let Some(ResolvedImport::Local(paths)) = resolver.map(|r| r.resolve(source, import))
            else {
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
    pub fn expand_reexports<'a>(&mut self, lookup: impl Fn(&str, &str) -> Option<&'a Reexports>) {
        for (local, paths) in &mut self.names {
            let original = self.aliases.get(local).map_or_else(
                || local.rsplit("::").next().unwrap_or(local),
                String::as_str,
            );
            let mut extra = Vec::new();
            let mut alias = None;
            for path in paths.iter() {
                let Some(exports) = lookup(path, original) else {
                    continue;
                };
                let Some(origins) = exports.get(original).or_else(|| exports.get("*")) else {
                    continue;
                };
                for (name, target) in origins {
                    if name != "*" && name != original {
                        alias = Some(name.clone());
                    }
                    extra.push(target.clone());
                }
            }
            if let Some(name) = alias {
                self.aliases.insert(local.clone(), name);
            }
            self.files.extend(extra.iter().cloned());
            paths.extend(extra);
        }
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

    pub fn resolve(
        &self,
        source: &str,
        target: &str,
        name: &str,
        qualifier: Option<&str>,
    ) -> Resolution {
        if let Some(qualifier) = qualifier
            && let Some(paths) = self.names.get(&format!("{qualifier}::{name}"))
        {
            if paths.contains(target) {
                return Resolution::Bound;
            }
            // A known module wins over an unrelated crate's file of the same name.
            // A bare root qualifier alone does not identify the defining module.
            if source != target && !matches!(qualifier, "crate" | "self" | "super") {
                return Resolution::Unrelated;
            }
        }
        let first = qualifier
            .and_then(|path| path.split("::").next())
            .unwrap_or(name);
        if let Some(paths) = self.names.get(first) {
            return if paths.contains(target) {
                Resolution::Bound
            } else {
                Resolution::Unrelated
            };
        }
        if let Some(module) = qualifier.and_then(|path| path.rsplit("::").next()) {
            let path = Path::new(target);
            let stem = if path.ends_with("mod.rs") {
                path.parent().and_then(Path::file_name)
            } else {
                path.file_stem()
            };
            return if stem.is_some_and(|s| s == module) {
                Resolution::Bound
            } else if matches!(module, "crate" | "self" | "super") {
                Resolution::Unknown
            } else {
                Resolution::Unrelated
            };
        }
        if source == target
            || self
                .names
                .get("*")
                .is_some_and(|paths| paths.contains(target))
            || !source.ends_with(".rs") && self.files.contains(target)
        {
            Resolution::Bound
        } else {
            Resolution::Unknown
        }
    }
}
