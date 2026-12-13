//! Static evidence for a reference to a specific declaration. Only a conflicting
//! binding rules a name out. A bare name in another file is not a proven call.
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
use agyrs_core::ImportedModule;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Resolution {
    Unrelated,
    Unknown,
    Bound,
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

#[derive(Default, Debug)]
pub(crate) struct Bindings {
    pub files: HashSet<String>,
    pub lines: HashSet<usize>,
    names: HashMap<String, HashSet<String>>,
    aliases: HashMap<String, String>,
}

impl Bindings {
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
            if import.kind == "use" && source.ends_with(".rs") {
                let original = import.specifier.rsplit("::").next().unwrap_or_default();
                let local = import.alias.as_deref().unwrap_or(original);
                bindings.bind(original, local, &paths);
            } else if import.kind == "import" {
                let raw = statement.join(" ");
                let named = raw
                    .split_once('{')
                    .and_then(|(_, names)| names.split_once('}').map(|(names, _)| names))
                    .or_else(|| {
                        raw.trim()
                            .strip_prefix("from ")?
                            .split_once(" import ")
                            .map(|(_, names)| names)
                    });
                if let Some(named) = named {
                    for name in named
                        .split(',')
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    {
                        let (original, local) = name.split_once(" as ").unwrap_or((name, name));
                        bindings.bind(original, local, &paths);
                    }
                }
            }
            bindings.files.extend(paths);
        }
        bindings
    }

    fn bind(&mut self, original: &str, local: &str, paths: &[String]) {
        self.names
            .entry(local.to_owned())
            .or_default()
            .extend(paths.iter().cloned());
        if local != original {
            self.aliases.insert(local.to_owned(), original.to_owned());
        }
    }

    pub fn original<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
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
