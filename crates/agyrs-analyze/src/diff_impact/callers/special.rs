//! Additional caller patterns for import aliases and constructors.
use super::{Bindings, CallerMatchKind, CallerTarget, SiteKind, overlaps_noise};
use crate::dep_graph::bindings::origins::call_binding;
use crate::diff_impact::callers_ctor::is_target_lang_compatible;
use crate::diff_impact::callers_filter::is_python_class_def_at;
use agyrs_core::lang::FileLang;
use regex::Regex;
use std::collections::{BTreeMap, HashSet};

pub(super) fn alias_pattern(
    bindings: &Bindings,
    bare_index: &BTreeMap<&str, Vec<usize>>,
    js: bool,
) -> Option<Regex> {
    let aliases: Vec<_> = bindings
        .aliases()
        .filter(|(_, name)| bare_index.contains_key(*name))
        .map(|(local, _)| {
            let escaped = regex::escape(local);
            if js && local.contains('$') {
                // A dollar-prefixed or suffixed alias may have no regex
                // word boundary. The token scan in callers checks the full name.
                escaped
            } else {
                format!(r"\b{escaped}\b")
            }
        })
        .collect();
    if aliases.is_empty() {
        None
    } else {
        Regex::new(&aliases.join("|")).ok()
    }
}

pub(super) fn may_use_alias(
    language: Option<FileLang>,
    text: &str,
    targets: &[CallerTarget],
) -> bool {
    language == Some(FileLang::Python) && text.contains("import") && targets.iter().any(|t| {
        matches!(&t.match_kind, CallerMatchKind::PythonInit { class_name } if text.contains(class_name))
    })
}

pub(super) fn constructor_aliases(
    language: Option<FileLang>,
    targets: &[CallerTarget],
    patterns: &[(usize, Regex)],
    bindings: &Bindings,
    paths: &[HashSet<String>],
) -> Vec<(usize, Regex)> {
    if language != Some(FileLang::Python) {
        return Vec::new();
    }
    patterns
        .iter()
        .filter_map(|(index, _)| {
            let CallerMatchKind::PythonInit { class_name } = &targets[*index].match_kind else {
                return None;
            };
            let locals: Vec<_> = bindings
                .aliases()
                .filter(|&(local, name)| {
                    name == class_name
                        && bindings.unique_import(local, true).is_none()
                        && (paths[*index].is_empty()
                            || paths[*index]
                                .iter()
                                .any(|p| bindings.binds_file(local, p) == Some(true)))
                })
                .map(|(local, _)| regex::escape(local))
                .collect();
            if locals.is_empty() {
                return None;
            }
            let pattern = format!(r"\b(?:{})(?:\s*\(|\s*\.\s*__init__\s*\()", locals.join("|"));
            Some((*index, Regex::new(&pattern).ok()?))
        })
        .collect()
}

pub(super) struct ConstructorScan<'a> {
    pub language: Option<FileLang>,
    pub targets: &'a [CallerTarget],
    pub patterns: &'a [(usize, Regex)],
    pub aliases: &'a [(usize, Regex)],
    pub rebound: &'a HashSet<&'a str>,
}

impl ConstructorScan<'_> {
    pub fn scan_line(
        &self,
        line: &str,
        noise: Option<&Vec<(usize, usize)>>,
        expired: impl Fn(usize) -> bool,
        mut push: impl FnMut(usize, SiteKind),
    ) -> bool {
        for (n, (index, re)) in self.patterns.iter().chain(self.aliases).enumerate() {
            let target = &self.targets[*index];
            if !is_target_lang_compatible(&target.match_kind, self.language) {
                continue;
            }
            for (i, m) in re.find_iter(line).enumerate() {
                if i != 0 && expired(i) {
                    return false;
                }
                if overlaps_noise(noise, m.start(), m.end()) {
                    continue;
                }
                if matches!(target.match_kind, CallerMatchKind::PythonInit { .. }) {
                    let prefix = line[..m.start()].trim_end();
                    // Only an unqualified call uses a local class alias.
                    if is_python_class_def_at(line, m.start())
                        || (n >= self.patterns.len() && prefix.ends_with('.'))
                    {
                        continue;
                    }
                    let name = m
                        .as_str()
                        .split(['(', '.'])
                        .next()
                        .unwrap_or_default()
                        .trim_end();
                    if !self.rebound.is_empty()
                        && call_binding(prefix, name)
                            .is_some_and(|(local, _)| self.rebound.contains(local))
                    {
                        push(*index, SiteKind::Unconfirmed);
                        // A later receiver on this line may have a unique binding.
                        continue;
                    }
                }
                push(*index, SiteKind::Direct);
                break;
            }
        }
        true
    }
}
