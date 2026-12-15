//! Static evidence for a reference to a specific declaration. Only a conflicting
//! binding rules a name out. A bare name in another file is not a proven call.
pub(crate) use crate::dep_graph::bindings::Bindings;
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

impl Bindings {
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
