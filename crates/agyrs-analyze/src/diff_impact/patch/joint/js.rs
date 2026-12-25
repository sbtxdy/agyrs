//! Resolve ESM names against the proposed file set, with at most one forwarding hop.
use super::super::FileDiffStatus;
use super::super::overlay::Snapshot;
use super::{Analysis, Definition, Edited, Hints, Link, Priority, Report, is_ts_source};
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
use crate::diff_impact::callers::CallerMatchKind;
use crate::identity::Bindings;
use agyrs_core::{AstAnalyzer, CallDispatch, JsBinding, JsCallSpan, JsModuleNames, JsPreview};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;
use std::time::Instant;

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        return Err("preview deadline exceeded during joint analysis".to_owned());
    }
    Ok(())
}

fn missing_names(notes: &mut Report, path: &str) {
    notes.coverage.scan_gap("joint_module_names");
    let _ = writeln!(
        notes.text,
        "[partial] Joint module names unavailable: {path}"
    );
}

struct Modules<'a> {
    live: ImportResolver,
    gone: ImportResolver,
    removed: HashMap<&'a str, (usize, &'static str)>,
    sources: HashMap<&'a str, &'a str>,
    files: HashMap<&'a str, Option<JsPreview<'a>>>,
    former: HashMap<&'a str, HashMap<&'a str, &'a str>>,
    analyzer: &'a dyn AstAnalyzer,
}

impl<'a> Modules<'a> {
    fn new(
        snapshot: &'a mut Snapshot,
        edits: &'a [Edited<'_>],
        analyzer: &'a dyn AstAnalyzer,
    ) -> Self {
        let removed: HashMap<_, _> = edits
            .iter()
            .filter_map(|edit| {
                let diff = &edit.pair.diff;
                let label = match diff.status {
                    FileDiffStatus::Deleted => "deleted",
                    FileDiffStatus::Renamed => "moved",
                    _ => return None,
                };
                Some((diff.old_path.as_str(), (edit.owners.blocks[0], label)))
            })
            .collect();
        Self {
            live: ImportResolver::files_only(std::mem::take(&mut snapshot.known)),
            gone: ImportResolver::files_only(removed.keys().map(|p| p.to_string()).collect()),
            removed,
            sources: snapshot
                .files
                .iter()
                .map(|(p, s)| (p.as_str(), s.as_str()))
                .collect(),
            files: HashMap::new(),
            former: HashMap::new(),
            analyzer,
        }
    }

    // A removed path counts only when no live file (including directory indexes) resolves.
    fn resolve(&self, path: &str, specifier: &str) -> Option<&'a str> {
        match self.live.resolve_js_ts(path, specifier, None) {
            ResolvedImport::Local(paths) => {
                let [p] = paths.as_slice() else { return None };
                self.sources.get_key_value(p.as_str()).map(|(&key, _)| key)
            }
            ResolvedImport::External(_) if !self.removed.is_empty() => {
                let ResolvedImport::Local(paths) = self.gone.resolve_js_ts(path, specifier, None)
                else {
                    return None;
                };
                let [p] = paths.as_slice() else { return None };
                self.removed.get_key_value(p.as_str()).map(|(&key, _)| key)
            }
            _ => None,
        }
    }

    fn load(&mut self, path: &str, calls: bool, notes: &mut Report) -> Option<&mut JsPreview<'a>> {
        let (&path, &source) = self.sources.get_key_value(path)?;
        self.files
            .entry(path)
            .or_insert_with(|| {
                let syntax = self.analyzer.js_preview(Path::new(path), source, calls);
                if syntax.is_none() {
                    missing_names(notes, path);
                }
                syntax
            })
            .as_mut()
    }

    // Resolve the public name before consulting changed local declarations. A private
    // namesake must never win over an explicit re-export or a wildcard export.
    fn public<'n>(&mut self, module: &str, name: &'n str, notes: &mut Report) -> Option<Public<'n>>
    where
        'a: 'n,
    {
        let former = self
            .former
            .get(module)
            .and_then(|names| names.get(name))
            .copied();
        if self.removed.contains_key(module) {
            return former.map(Public::Former);
        }
        let file = self.load(module, false, notes)?;
        let mut binding = file.exports.get(name).copied();
        if let Some(JsBinding::Local(local)) = binding {
            binding = file.bindings.get(local).copied().or(binding);
        }
        match binding {
            Some(JsBinding::Local(local)) => Some(Public::Local(local)),
            Some(JsBinding::Named { module: from, name }) => {
                Some(Public::Forward(self.resolve(module, from)?, name))
            }
            Some(JsBinding::Unknown | JsBinding::Namespace(_)) => None,
            None if file.type_exports.contains(name) => None,
            None if name != "default" && !file.stars.is_empty() => {
                let [from] = file.stars.as_slice() else {
                    return None;
                };
                let from = *from;
                Some(Public::Forward(self.resolve(module, from)?, name))
            }
            None if file.names.other_exports => None,
            None => former.map(Public::Former),
        }
    }

    fn stale_imports(&self, edit: &Edited<'_>, file: &JsPreview<'_>, hints: &mut Hints) {
        if self.removed.is_empty() {
            return;
        }
        let path = &edit.pair.diff.new_path;
        for import in &file.imports {
            let Some(old) = self.resolve(path, &import.specifier) else {
                continue;
            };
            let Some(&(from, label)) = self.removed.get(old) else {
                continue;
            };
            for line in import.line..=import.end_line_or_start() {
                if let Some(to) = edit.owner(line)
                    && to != from
                {
                    let row = format!(
                        "- P{to} check {label} import: {old} at {path}:{line} ({label} by P{from})\n"
                    );
                    hints.push(Priority::StaleImport, path, (line, None), row);
                    break;
                }
            }
        }
    }
}

enum Public<'a> {
    Local(&'a str),
    Forward(&'a str, &'a str),
    Former(&'a str),
}

// Reference the exact deleted alias token, keeping edits in the same file independent.
fn lost_names<'a>(
    edit: &Edited<'_>,
    before: JsModuleNames<'a>,
    after: &JsPreview<'_>,
) -> HashMap<&'a str, usize> {
    if after.names.other_exports {
        return HashMap::new();
    }
    before
        .forwarded
        .into_iter()
        .filter(|(name, _)| !after.exports.contains_key(name))
        .filter_map(|(name, line)| {
            Some((
                name,
                edit.owner_in(line, &edit.pair.diff.old_ranges, &edit.owners.old)?,
            ))
        })
        .collect()
}

fn inspect_reexports(
    edit: &Edited<'_>,
    file: &JsPreview<'_>,
    modules: &Modules<'_>,
    lost: &HashMap<&str, HashMap<&str, usize>>,
    hints: &mut Hints,
) {
    if lost.is_empty() {
        return;
    }
    let path = &edit.pair.diff.new_path;
    for (specifier, requested) in &file.names.imports {
        let Some(module) = modules.resolve(path, specifier) else {
            continue;
        };
        let Some(missing) = lost.get(module) else {
            continue;
        };
        for &(name, line) in requested {
            if let Some(&from) = missing.get(name)
                && let Some(to) = edit.owner(line)
                && to != from
            {
                let row = format!(
                    "- P{from} -> P{to} removed re-export: {path}:{line} still requests {name} from {module}\n"
                );
                hints.push(Priority::StaleImport, path, (line, None), row);
            }
        }
    }
}

#[derive(Default)]
struct Declarations<'a> {
    values: Vec<&'a Definition<'a>>,
    constructors: Vec<&'a Definition<'a>>,
}

type Definitions<'a> = HashMap<&'a str, HashMap<&'a str, Declarations<'a>>>;
type Targets<'a> = (&'a [&'a Definition<'a>], Link);

// A constructor signature is looked up by the class that is constructed. Deleting a
// class can also remove its constructor, in which case show the class removal once.
fn lookup<'a>(
    defs: &'a Definitions<'a>,
    path: &str,
    name: &str,
    constructor: bool,
) -> Option<Targets<'a>> {
    let declarations = defs.get(path)?.get(name)?;
    let group = if constructor && declarations.values.is_empty() {
        &declarations.constructors
    } else {
        &declarations.values
    };
    let link = if group.first()?.path() == path {
        Link::Direct
    } else {
        Link::Moved
    };
    Some((group, link))
}

fn imported<'a>(
    modules: &mut Modules<'_>,
    defs: &'a Definitions<'a>,
    module: &str,
    name: &str,
    constructor: bool,
    notes: &mut Report,
) -> Option<Targets<'a>> {
    let (mut module, mut name) = (module, name);
    for hop in 0..=1 {
        let (local, missing) = match modules.public(module, name, notes)? {
            Public::Local(local) => (local, false),
            Public::Former(local) => (local, true),
            Public::Forward(path, original) => {
                module = path;
                name = original;
                continue;
            }
        };
        let (group, link) = lookup(defs, module, local, constructor)?;
        if missing && !matches!(link, Link::Moved) && !group.iter().all(|d| d.removed) {
            return None;
        }
        return Some((
            group,
            if hop == 0 || matches!(link, Link::Moved) {
                link
            } else {
                Link::Forwarded
            },
        ));
    }
    None
}

fn in_instance(file: &JsPreview<'_>, line: usize) -> bool {
    file.instance_spans
        .iter()
        .any(|&(start, end)| (start..=end).contains(&line))
}

fn call_target<'a>(
    modules: &mut Modules<'_>,
    defs: &'a Definitions<'a>,
    path: &str,
    requires: &Bindings,
    call: &JsCallSpan<'_>,
    notes: &mut Report,
) -> Option<(Vec<&'a Definition<'a>>, Link)> {
    let site = &call.site;
    let file = modules.files.get(path)?.as_ref()?;
    let constructor = site.dispatch == CallDispatch::Constructor;
    let receiver = site.receiver.as_deref();
    let local = receiver.unwrap_or(&site.name);
    if receiver.is_none()
        && !matches!(
            site.dispatch,
            CallDispatch::Direct | CallDispatch::Constructor
        )
    {
        return None;
    }
    let binding = call
        .instance_binding
        .or_else(|| file.bindings.get(local).copied());
    let (module, name) = match (binding, receiver) {
        (Some(JsBinding::Namespace(spec)), Some(_)) => {
            (modules.resolve(path, spec)?, site.name.as_str())
        }
        (Some(JsBinding::Named { module, name }), None) => (modules.resolve(path, module)?, name),
        (None | Some(JsBinding::Local(_)), _) => {
            if let Some(module) = requires.unique_import(local, receiver.is_some()) {
                let name = if receiver.is_some() {
                    site.name.as_str()
                } else {
                    requires.original(local)
                };
                (module, name)
            } else if receiver.is_none() {
                let local_bound = matches!(binding, Some(JsBinding::Local(_)));
                let instance_local = matches!(call.instance_binding, Some(JsBinding::Local(_)));
                let (group, link) = lookup(defs, path, local, constructor)?;
                let matched: Vec<_> = group
                    .iter()
                    .copied()
                    .filter(|def| {
                        let is_ctor = matches!(
                            def.target.match_kind,
                            CallerMatchKind::NewConstructor { .. }
                        );
                        if !is_ctor && local_bound && def.removed {
                            return false;
                        }
                        if !file.instance_spans.is_empty() && !def.removed {
                            let def_in_instance = in_instance(file, def.line);
                            if instance_local != def_in_instance {
                                return false;
                            }
                        }
                        true
                    })
                    .collect();
                return (!matched.is_empty()).then_some((matched, link));
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let (group, link) = imported(modules, defs, module, name, constructor, notes)?;
    Some((group.to_vec(), link))
}

impl Analysis<'_> {
    pub(in crate::diff_impact::patch) fn inspect_js(
        &mut self,
        snapshot: &mut Snapshot,
        analyzer: &dyn AstAnalyzer,
        deadline: Instant,
        notes: &mut Report,
    ) -> Result<(), String> {
        let has_js = self
            .definitions
            .iter()
            .flatten()
            .any(|d| is_ts_source(d.path()) && d.target.qualified_owner.is_none());
        if !has_js && !self.needs_imports() {
            return Ok(());
        }
        let mut modules = Modules::new(snapshot, &self.edits, analyzer);
        let old_paths: HashSet<_> = self
            .definitions
            .iter()
            .flatten()
            .filter(|d| d.removed || d.file.status == FileDiffStatus::Renamed)
            .map(|d| d.file.old_path.as_str())
            .collect();
        let mut lost = HashMap::new();
        for edit in &self.edits {
            let path = edit.pair.diff.new_path.as_str();
            check_deadline(deadline)?;
            if is_ts_source(path) {
                modules.load(path, has_js, notes);
            }
            let old = edit.pair.diff.old_path.as_str();
            if !is_ts_source(old) || !(edit.changed_reexport || old_paths.contains(old)) {
                continue;
            }
            let Some(before) = edit
                .pair
                .old_text
                .as_deref()
                .and_then(|source| analyzer.js_preview(Path::new(old), source, false))
            else {
                missing_names(notes, old);
                continue;
            };
            if edit.changed_reexport
                && let Some(Some(file)) = modules.files.get(path)
            {
                let names = lost_names(edit, before.names, file);
                if !names.is_empty() {
                    lost.insert(path, names);
                }
            }
            // Only an exact former public name can identify a moved or deleted value.
            if old_paths.contains(old) {
                let locals = before
                    .exports
                    .into_iter()
                    .filter_map(|(name, binding)| {
                        let JsBinding::Local(local) = binding else {
                            return None;
                        };
                        matches!(before.bindings.get(local), None | Some(JsBinding::Local(_)))
                            .then_some((name, local))
                    })
                    .collect();
                modules.former.insert(old, locals);
            }
        }
        let mut defs = Definitions::new();
        for def in self
            .definitions
            .iter_mut()
            .flatten()
            .filter(|d| is_ts_source(d.path()) && d.target.qualified_owner.is_none())
        {
            let ctor = matches!(
                def.target.match_kind,
                CallerMatchKind::NewConstructor { .. }
            );
            let name = def.target.trigger_literal();
            // Removing one overload can leave a callable implementation behind.
            if !ctor
                && let Some(Some(file)) = modules.files.get(def.path())
                && let Some(arity) = file.arities.get(name)
            {
                def.removed = false;
                def.arity = *arity;
            }
            let def = &*def;
            let old =
                (def.file.status == FileDiffStatus::Renamed).then_some(def.file.old_path.as_str());
            for path in std::iter::once(def.path()).chain(old) {
                let declarations = defs.entry(path).or_default().entry(name).or_default();
                let group = if ctor {
                    &mut declarations.constructors
                } else {
                    &mut declarations.values
                };
                if !group.iter().any(|other| other.block == def.block) {
                    group.push(def);
                }
            }
        }
        for edit in &self.edits {
            let path = edit.pair.diff.new_path.as_str();
            let Some(Some(file)) = modules.files.get(path) else {
                continue;
            };
            check_deadline(deadline)?;
            modules.stale_imports(edit, file, &mut self.hints);
            inspect_reexports(edit, file, &modules, &lost, &mut self.hints);
            if !has_js {
                continue;
            }
            // Keep CommonJS resolution separate from ESM. Only ESM has exact local nodes.
            let requires: Vec<_> = file
                .imports
                .iter()
                .filter(|i| i.kind == "require")
                .cloned()
                .collect();
            let requires = if requires.is_empty() {
                Bindings::default()
            } else {
                let source = modules.sources[path].trim_start_matches('\u{feff}');
                Bindings::collect_resolved(
                    path,
                    &source.lines().collect::<Vec<_>>(),
                    &requires,
                    None,
                    |_| "default",
                    |import| {
                        modules
                            .resolve(path, &import.specifier)
                            .map(|p| ResolvedImport::Local(vec![p.to_owned()]))
                    },
                )
            };
            let Some(calls) = modules
                .files
                .get_mut(path)
                .and_then(Option::as_mut)
                .and_then(|f| f.calls.take())
            else {
                notes.coverage.scan_gap("joint_call_sites");
                let _ = writeln!(notes.text, "[partial] Joint call sites unavailable: {path}");
                continue;
            };
            for call in calls {
                let site = &call.site;
                let mut owners = edit.call_owners(site.line, call.end_line).peekable();
                if owners.peek().is_none() {
                    continue;
                }
                check_deadline(deadline)?;
                if let Some((group, link)) =
                    call_target(&mut modules, &defs, path, &requires, &call, notes)
                {
                    for to in owners {
                        for def in &group {
                            def.record(
                                &mut self.hints,
                                to,
                                path,
                                (site.line, Some(site.byte_column0)),
                                link,
                                call.arguments,
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
