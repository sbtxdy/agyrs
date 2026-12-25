//! Per-file import evidence for task_context and pinned symbol_refs. Keep it out of cached Bindings.
use super::{ImportedModule, ResolvedImport};
use crate::symbol_query::is_ident_char;
use agyrs_core::lang::{DepLangFamily, FileLang, detect_file_lang};
use agyrs_core::paths::{join_posix, normalize_rel_posix, parent_posix};
use agyrs_core::workspace::FileFingerprint;
use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportForm {
    Named,
    Namespace,
    Default,
    Rust,
}

#[derive(Debug)]
pub(crate) struct ImportClue {
    pub fingerprint: FileFingerprint,
    pub line: usize,
    pub local: String,
    pub description: String,
    pub uncertain: bool,
}

pub(crate) struct Origins<'a> {
    target: &'a str,
    fingerprint: FileFingerprint,
    // Multiple declarations of a name require scope information we don't have.
    names: HashMap<String, Option<(ImportForm, Arc<ImportClue>)>>,
}

impl<'a> Origins<'a> {
    pub(crate) fn new(target: &'a str, fingerprint: FileFingerprint) -> Self {
        Self {
            target,
            fingerprint,
            names: HashMap::new(),
        }
    }

    pub(super) fn record(
        &mut self,
        import: &ImportedModule,
        original: &str,
        local: &str,
        form: ImportForm,
        paths: &[String],
    ) {
        if local == "*" {
            return;
        }
        let unique = paths.len() == 1 && paths[0] == self.target;
        let clue = unique.then(|| {
            let mut description = import.specifier.clone();
            if import.kind == "import"
                && !self.target.ends_with(".py")
                && !self.target.ends_with(".pyi")
            {
                description.push(' ');
                description.push_str(original);
            }
            if original != local {
                description.push_str(&format!(" as {local}"));
            }
            description
        });
        self.insert(import.line, local, form, clue, false);
    }

    fn insert(
        &mut self,
        line: usize,
        local: &str,
        form: ImportForm,
        text: Option<String>,
        uncertain: bool,
    ) {
        self.names
            .entry(local.to_owned())
            .and_modify(|entry| *entry = None)
            .or_insert_with(|| {
                let description =
                    text.filter(|s| s.len() <= 120 && !s.contains(char::is_control))?;
                Some((
                    form,
                    Arc::new(ImportClue {
                        fingerprint: self.fingerprint,
                        line,
                        local: local.to_owned(),
                        description,
                        uncertain,
                    }),
                ))
            });
    }

    pub(super) fn require(
        &mut self,
        source: &str,
        import: &ImportedModule,
        resolved: Option<&ResolvedImport>,
        local: &str,
        member: Option<&str>,
    ) {
        let form = if member.is_some() {
            ImportForm::Named
        } else {
            ImportForm::Namespace
        };
        // A directory may redirect through package.json. Another import of
        // the target in this file cannot make the directory binding certain.
        let uncertain = matches!(resolved, Some(ResolvedImport::External(_)))
            && self.may_use_index(source, &import.specifier);
        let exact = matches!(resolved, Some(ResolvedImport::Local(paths))
            if paths.len() == 1 && paths[0] == self.target);
        let text = (exact || uncertain).then(|| {
            let mut value = format!("{local}=require('{}')", import.specifier);
            if let Some(name) = member {
                value.push('.');
                value.push_str(name);
            }
            if uncertain {
                value.push_str(" ?");
            }
            value
        });
        self.insert(import.line, local, form, text, uncertain);
    }

    fn may_use_index(&self, source: &str, specifier: &str) -> bool {
        if !matches!(specifier.split('/').next(), Some("." | ".."))
            || !Path::new(self.target)
                .file_stem()
                .is_some_and(|stem| stem == "index")
        {
            return false;
        }
        let directory = join_posix(parent_posix(source), specifier);
        normalize_rel_posix(&directory).as_deref() == Some(parent_posix(self.target))
    }

    pub(crate) fn at_call(&self, prefix: &str, token: &str) -> Option<Arc<ImportClue>> {
        let (local, member) = call_binding(prefix, token)?;
        let (form, clue) = self.names.get(local)?.as_ref()?;
        match form {
            ImportForm::Named if member => None,
            ImportForm::Namespace if !member => None,
            _ => Some(Arc::clone(clue)),
        }
    }
}

// Use the same local for checking the target and rendering its evidence.
pub(crate) fn call_binding<'a>(prefix: &'a str, token: &'a str) -> Option<(&'a str, bool)> {
    if let Some(receiver) = prefix.strip_suffix('.') {
        return Some((trailing_name(receiver.trim_end())?, true));
    }
    if let Some(path) = prefix.strip_suffix("::") {
        let path = path
            .trim_end()
            .rsplit(|c| !is_ident_char(c) && c != ':')
            .next()?;
        return Some((path.split("::").next()?, true));
    }
    Some((token, false))
}

fn trailing_name(receiver: &str) -> Option<&str> {
    let name = receiver.rsplit(|c| !is_ident_char(c) && c != '$').next()?;
    let before = receiver.strip_suffix(name)?.trim_end();
    (!name.is_empty() && !before.ends_with(['.', '#'])).then_some(name)
}

// The AST identifies the static require and its span, but not its LHS.
// Accept only a complete single declaration with that exact specifier.
pub(super) fn require_declaration<'a>(
    source: &str,
    lines: &[&'a str],
    import: &ImportedModule,
) -> Option<(&'a str, Option<&'a str>)> {
    if import.line != import.end_line_or_start()
        || detect_file_lang(Path::new(source)).and_then(FileLang::dep_family)
            != Some(DepLangFamily::JsTs)
    {
        return None;
    }
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^\s*(?:const|let|var)\s+([\w$]+)\s*=\s*",
            r#"require\s*\(\s*['"]([^'"]+)['"]\s*\)"#,
            r"\s*(?:\.\s*([\w$]+))?\s*;?\s*(?://.*)?$",
        ))
        .expect("static require declaration")
    });
    let parts = lines
        .get(import.line.saturating_sub(1))
        .and_then(|line| DECL.captures(line))?;
    if parts[2] != import.specifier {
        return None;
    }
    Some((parts.get(1)?.as_str(), parts.get(3).map(|m| m.as_str())))
}
