//! Attribute static candidates only to changed lines in the final overlay.
use super::super::callers::{CallerHit, CallerTarget};
use super::super::diff_parse::LineRange;
use super::super::symbols::{FileImpactSummary, SymbolChangeKind};
use super::parse::Owners;
use super::{FileVersionPair, Report};
use crate::dep_graph::bindings::Reexports;
use crate::dep_graph::resolve::js_ts::is_ts_source;
use crate::dep_graph::resolve::{ImportResolver, ResolvedImport};
use crate::identity::{Bindings, SiteKind};
use agyrs_core::{AstAnalyzer, CallDispatch};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;

fn definition<'a>(
    target: &CallerTarget,
    summaries: &'a [FileImpactSummary],
    owners: &[Owners],
) -> Option<(usize, &'a FileImpactSummary, &'a SymbolChangeKind)> {
    // A single move has two names. Several declarations with the same
    // name are ambiguous, even if their caller scan was grouped.
    let index = summaries.iter().position(|s| {
        !target.source_paths.is_empty()
            && target
                .source_paths
                .iter()
                .all(|p| *p == s.old_path || *p == s.new_path)
    })?;
    let mut changes = summaries[index].changes.iter().filter(|s| {
        s.qualified_name == target.display_name
            && matches!(
                s.change,
                SymbolChangeKind::Removed | SymbolChangeKind::SignatureChanged { .. }
            )
    });
    let symbol = changes.next()?;
    if changes.next().is_some() {
        return None;
    }
    let origin = &owners[index];
    let block = if let [only] = origin.blocks.as_slice() {
        *only
    } else {
        let mut ids = origin
            .old
            .iter()
            .filter(|(range, _)| match symbol.change {
                SymbolChangeKind::Removed => range.overlaps(
                    symbol.start_line,
                    symbol.sig_end_line.max(symbol.start_line),
                ),
                _ => symbol
                    .old_signature
                    .is_some_and(|old| range.overlaps(old.start, old.end)),
            })
            .chain(origin.new.iter().filter(|(range, _)| {
                !matches!(symbol.change, SymbolChangeKind::Removed)
                    && range.overlaps(
                        symbol.start_line,
                        symbol.sig_end_line.max(symbol.start_line),
                    )
            }))
            .map(|(_, id)| *id);
        let first = ids.next()?;
        if ids.any(|id| id != first) {
            return None;
        }
        first
    };
    Some((block, &summaries[index], &symbol.change))
}

const MAX_HINTS: usize = 12;

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum Priority {
    BreakingCall,
    StaleImport,
    Uncertain,
    Matching,
}

type Location = (usize, Option<usize>);

// Keep only the strongest hints even if an earlier edit has thousands of calls.
#[derive(Default)]
struct Hints {
    rows: BTreeSet<(Priority, String, Location, String)>,
    omitted: bool,
}

impl Hints {
    fn push(&mut self, rank: Priority, path: &str, location: Location, text: String) {
        self.rows.insert((rank, path.to_owned(), location, text));
        if self.rows.len() > MAX_HINTS {
            self.rows.pop_last();
            self.omitted = true;
        }
    }
}

struct Definition<'a> {
    block: usize,
    file: &'a FileImpactSummary,
    change: &'a SymbolChangeKind,
    target: &'a CallerTarget,
    arity: Option<usize>,
}

impl Definition<'_> {
    fn path(&self) -> &str {
        if self.file.new_path.is_empty() {
            &self.file.old_path
        } else {
            &self.file.new_path
        }
    }

    fn record(
        &self,
        hints: &mut Hints,
        to: usize,
        path: &str,
        location: Location,
        link: Link,
        args: Option<usize>,
    ) {
        if self.block == to {
            return;
        }
        let (line, byte_column) = location;
        let column = byte_column
            .map(|n| format!(":{}", n + 1))
            .unwrap_or_default();
        use Priority::{BreakingCall, Matching, Uncertain};
        let forwarded = matches!(link, Link::Forwarded);
        let (rank, label, detail) = match (link, self.change) {
            (Link::Moved, _) => (BreakingCall, "check moved import", ""),
            (Link::Direct, SymbolChangeKind::Removed) => (BreakingCall, "removed symbol", ""),
            (_, SymbolChangeKind::Removed) => (Uncertain, "check removed symbol binding", ""),
            (Link::Direct | Link::Forwarded, _) => match self.arity.zip(args) {
                Some((a, b)) if a != b && forwarded => (
                    BreakingCall,
                    "check signature",
                    " (forwarded, arity mismatch)",
                ),
                Some((a, b)) if a != b => (BreakingCall, "arity mismatch", ""),
                Some(_) if forwarded => {
                    (Matching, "check signature", " (forwarded, arity matches)")
                }
                Some(_) => (Matching, "arity matches", ""),
                None => (Uncertain, "check signature", ""),
            },
            _ => (Uncertain, "check signature", ""),
        };
        hints.push(
            rank,
            path,
            location,
            format!(
                "- P{} -> P{to} {label}: {} at {path}:{line}{column}{detail}\n",
                self.block, self.target.display_name
            ),
        );
    }
}

#[derive(Clone, Copy)]
enum Link {
    Direct,
    Forwarded,
    Moved,
    Unknown,
}

// Signature fingerprints are for display. Accept only complete, fixed, typed parameters.
fn parameter_count(change: &SymbolChangeKind, name: &str) -> Option<usize> {
    let SymbolChangeKind::SignatureChanged { after, .. } = change else {
        return None;
    };
    let list = after
        .strip_prefix("export ")
        .unwrap_or(after)
        .strip_prefix("function ")?
        .strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    if list.trim().is_empty() {
        return Some(0);
    }
    let simple =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let mut n = 0;
    for item in list.split(',') {
        let (name, ty) = item.split_once(':')?;
        if name.trim() == "this" || !simple(name.trim()) || !simple(ty.trim()) {
            return None;
        }
        n += 1;
    }
    Some(n)
}

struct Edited<'a> {
    pair: &'a FileVersionPair,
    owners: &'a Owners,
    changed_reexport: bool,
}

impl Edited<'_> {
    fn owner(&self, line: usize) -> Option<usize> {
        self.owner_in(line, &self.pair.diff.new_ranges, &self.owners.new)
    }

    fn owner_in(
        &self,
        line: usize,
        ranges: &[LineRange],
        attributed: &[(LineRange, usize)],
    ) -> Option<usize> {
        if let [only] = self.owners.blocks.as_slice() {
            let i = ranges.partition_point(|r| r.end < line);
            return (ranges.get(i)?.start <= line).then_some(*only);
        }
        let i = attributed.partition_point(|(r, _)| r.end < line);
        let (range, block) = attributed.get(i)?;
        (range.start <= line).then_some(*block)
    }
}

pub(super) struct Analysis<'a> {
    blocks: usize,
    edits: Vec<Edited<'a>>,
    definitions: Vec<Option<Definition<'a>>>,
    hints: Hints,
}

impl<'a> Analysis<'a> {
    pub(super) fn new(
        pairs: &'a [FileVersionPair],
        owners: &'a [Owners],
        summaries: &'a [FileImpactSummary],
        targets: &'a [CallerTarget],
    ) -> Self {
        let blocks = owners
            .iter()
            .flat_map(|o| &o.blocks)
            .copied()
            .max()
            .unwrap_or(0);
        let mut result = Self {
            blocks,
            edits: Vec::new(),
            definitions: Vec::new(),
            hints: Hints::default(),
        };
        if blocks > 1 {
            result.edits = pairs
                .iter()
                .zip(owners)
                .zip(summaries)
                .map(|((pair, owners), summary)| Edited {
                    pair,
                    owners,
                    changed_reexport: summary.status == super::FileDiffStatus::Modified
                        && is_ts_source(&summary.new_path)
                        && summary.changes.iter().any(|c| {
                            // A long list can keep the same abbreviated outline name
                            // after an alias changes. Compare full AST names in that case too.
                            c.kind == "reexport" && !matches!(c.change, SymbolChangeKind::Added)
                        }),
                })
                .collect();
            result.definitions = targets
                .iter()
                .map(|target| {
                    let (block, file, change) = definition(target, summaries, owners)?;
                    let arity = if file.new_path.ends_with(".ts") {
                        parameter_count(change, &target.bare_name)
                    } else {
                        None
                    };
                    Some(Definition {
                        block,
                        file,
                        change,
                        target,
                        arity,
                    })
                })
                .collect();
        }
        result
    }

    pub(super) fn enabled(&self) -> bool {
        self.blocks > 1
    }

    pub(super) fn needs_imports(&self) -> bool {
        self.edits.iter().any(|edit| {
            !edit.pair.diff.new_ranges.is_empty() && is_ts_source(&edit.pair.diff.new_path)
        }) && self.edits.iter().any(|edit| {
            edit.changed_reexport
                || matches!(
                    edit.pair.diff.status,
                    super::FileDiffStatus::Renamed | super::FileDiffStatus::Deleted
                )
        })
    }

    pub(super) fn needs_observer(&self) -> bool {
        self.definitions
            .iter()
            .flatten()
            .any(|d| !is_ts_source(d.path()))
    }

    // Other languages use the existing noise-filtered scan before ranking.
    pub(super) fn observe(&mut self, index: usize, hit: &CallerHit) {
        if hit.kind != SiteKind::Direct {
            return;
        }
        let Some(def) = &self.definitions[index] else {
            return;
        };
        if is_ts_source(def.path()) || is_ts_source(&hit.rel_path) {
            return;
        }
        let Some(edit) = self
            .edits
            .iter()
            .find(|e| e.pair.diff.new_path == hit.rel_path)
        else {
            return;
        };
        if let Some(to) = edit.owner(hit.line) {
            let link = if def.path() == hit.rel_path {
                Link::Direct
            } else {
                Link::Unknown
            };
            def.record(
                &mut self.hints,
                to,
                &hit.rel_path,
                (hit.line, None),
                link,
                None,
            );
        }
    }

    pub(super) fn render(self, notes: &mut Report, partial: bool) {
        if !self.enabled() {
            return;
        }
        let mut text = String::new();
        for (_, _, _, row) in self.hints.rows {
            text.push_str(&row);
        }
        if self.hints.omitted {
            notes.coverage.omit("joint_hint_limit");
            text.push_str("[partial] More cross-patch hints omitted.\n");
        }
        if partial {
            notes.coverage.scan_gap("joint_snapshot");
            text.push_str("[partial] Incomplete joint scan.\n");
        }
        let _ = writeln!(
            text,
            "Joint preview: {} patches, same base. Edited lines, no type checks.",
            self.blocks
        );
        notes.text.insert_str(0, &text);
    }
}

// Resolve against the proposed tree first. A removed file is evidence only
// when no live path (including a directory index) satisfies the import.
struct Modules<'a> {
    live: ImportResolver,
    gone: ImportResolver,
    removed: HashMap<&'a str, (usize, &'static str)>,
    sources: HashMap<&'a str, &'a str>,
    exports: HashMap<String, Reexports>,
    analyzer: &'a dyn AstAnalyzer,
}

impl Modules<'_> {
    fn bindings(
        &self,
        path: &str,
        source: &str,
        mut stale: impl FnMut(&agyrs_core::ImportedModule, &str),
    ) -> Bindings {
        let source = source.strip_prefix('\u{feff}').unwrap_or(source);
        let imports = self.analyzer.extract_imports(Path::new(path), source);
        Bindings::collect_resolved(
            path,
            &source.lines().collect::<Vec<_>>(),
            &imports,
            None,
            // A default import's local spelling never proves a named export.
            |_| "default",
            |import| {
                let resolved = self.live.resolve(path, import);
                if !self.removed.is_empty()
                    && matches!(resolved, ResolvedImport::External(_))
                    && let ResolvedImport::Local(paths) = self.gone.resolve(path, import)
                    && let [old] = paths.as_slice()
                {
                    stale(import, old);
                    return Some(ResolvedImport::Local(paths));
                }
                Some(resolved)
            },
        )
    }

    fn forwarded<'a>(&'a mut self, module: &str, name: &'a str) -> Option<(&'a str, &'a str)> {
        if !self.exports.contains_key(module) {
            let source = *self.sources.get(module)?;
            let mut exports = self.bindings(module, source, |_, _| {}).exports;
            if exports.contains_key("*") {
                // An explicit local export wins over export-star. The shared
                // binding map also represents namespace exports with "*".
                let mut star = false;
                for symbol in self
                    .analyzer
                    .extract_symbols_from_str(Path::new(module), source)
                {
                    if symbol.kind == "reexport" {
                        star |= symbol.name.starts_with("* from ");
                    } else if symbol.exported {
                        exports.entry(symbol.name).or_default();
                    }
                }
                if !star {
                    exports.remove("*");
                }
            }
            self.exports.insert(module.to_owned(), exports);
        }
        let exports = self.exports.get(module)?;
        let entries = match exports.get(name) {
            Some(entries) => entries,
            None if name != "default" => exports.get("*")?,
            None => return None,
        };
        let [(original, path)] = entries.as_slice() else {
            return None;
        };
        Some((path, if original == "*" { name } else { original }))
    }
}

// Compare the public surface of explicit forwarding modules. An unchanged
// alias or a possible replacement via another kind of export is not evidence
// of a broken consumer. Only the block removing the old token owns the hint.
fn lost_names<'a>(
    edit: &Edited<'a>,
    analyzer: &dyn AstAnalyzer,
) -> Option<HashMap<&'a str, usize>> {
    let path = Path::new(&edit.pair.diff.new_path);
    let after = analyzer.js_module_names(path, edit.pair.new_text.as_deref()?)?;
    if after.other_exports {
        return Some(HashMap::new());
    }
    let retained: HashSet<_> = after.forwarded.into_iter().map(|(name, _)| name).collect();
    let before = analyzer.js_module_names(path, edit.pair.old_text.as_deref()?)?;
    Some(
        before
            .forwarded
            .into_iter()
            .filter(|(name, _)| !retained.contains(name))
            .filter_map(|(name, line)| {
                Some((
                    name,
                    edit.owner_in(line, &edit.pair.diff.old_ranges, &edit.owners.old)?,
                ))
            })
            .collect(),
    )
}

// An expired preview cannot validate its input versions.
fn check_deadline(deadline: std::time::Instant) -> Result<(), String> {
    if std::time::Instant::now() >= deadline {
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

impl Analysis<'_> {
    fn inspect_reexports(
        &mut self,
        analyzer: &dyn AstAnalyzer,
        live: &ImportResolver,
        deadline: std::time::Instant,
        notes: &mut Report,
    ) -> Result<(), String> {
        let mut lost = HashMap::new();
        for edit in self.edits.iter().filter(|e| e.changed_reexport) {
            check_deadline(deadline)?;
            let path = edit.pair.diff.new_path.as_str();
            match lost_names(edit, analyzer) {
                Some(names) if !names.is_empty() => {
                    lost.insert(path, names);
                }
                Some(_) => {}
                None => missing_names(notes, path),
            }
        }
        if lost.is_empty() {
            return Ok(());
        }
        for edit in &self.edits {
            let path = edit.pair.diff.new_path.as_str();
            if !is_ts_source(path) || edit.pair.diff.new_ranges.is_empty() {
                continue;
            }
            check_deadline(deadline)?;
            let Some(source) = edit.pair.new_text.as_deref() else {
                continue;
            };
            let Some(names) = analyzer.js_module_names(Path::new(path), source) else {
                missing_names(notes, path);
                continue;
            };
            for (specifier, requested) in names.imports {
                check_deadline(deadline)?;
                let ResolvedImport::Local(paths) = live.resolve_js_ts(path, specifier, None) else {
                    continue;
                };
                let [module] = paths.as_slice() else { continue };
                let Some(missing) = lost.get(module.as_str()) else {
                    continue;
                };
                for (name, line) in requested {
                    if let Some(&from) = missing.get(name)
                        && let Some(to) = edit.owner(line)
                        && to != from
                    {
                        let row = format!(
                            "- P{from} -> P{to} removed re-export: {path}:{line} still requests {name} from {module}\n"
                        );
                        self.hints
                            .push(Priority::StaleImport, path, (line, None), row);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn inspect_js(
        &mut self,
        snapshot: &mut super::overlay::Snapshot,
        analyzer: &dyn AstAnalyzer,
        deadline: std::time::Instant,
        notes: &mut Report,
    ) -> Result<(), String> {
        let live = ImportResolver::files_only(std::mem::take(&mut snapshot.known));
        if self.edits.iter().any(|e| e.changed_reexport) {
            self.inspect_reexports(analyzer, &live, deadline, notes)?;
        }
        let removed: HashMap<_, _> = self
            .edits
            .iter()
            .filter_map(|edit| {
                let diff = &edit.pair.diff;
                let label = match diff.status {
                    super::FileDiffStatus::Deleted => "deleted",
                    super::FileDiffStatus::Renamed => "moved",
                    _ => return None,
                };
                Some((diff.old_path.as_str(), (edit.owners.blocks[0], label)))
            })
            .collect();
        let mut defs = HashMap::new();
        for def in self
            .definitions
            .iter()
            .flatten()
            .filter(|d| is_ts_source(d.path()) && d.target.qualified_owner.is_none())
        {
            let name = def.target.bare_name.as_str();
            defs.insert((def.path(), name), (def, Link::Direct));
            if def.file.status == super::FileDiffStatus::Renamed {
                defs.insert((def.file.old_path.as_str(), name), (def, Link::Moved));
            }
        }
        if removed.is_empty() && defs.is_empty() {
            return Ok(());
        }
        let mut modules = Modules {
            live,
            gone: ImportResolver::files_only(removed.keys().map(|p| p.to_string()).collect()),
            removed,
            sources: snapshot
                .files
                .iter()
                .map(|(p, s)| (p.as_str(), s.as_str()))
                .collect(),
            exports: HashMap::new(),
            analyzer,
        };
        for edit in &self.edits {
            let path = edit.pair.diff.new_path.as_str();
            if !is_ts_source(path) || edit.pair.diff.new_ranges.is_empty() {
                continue;
            }
            check_deadline(deadline)?;
            let Some(&source) = modules.sources.get(path) else {
                continue;
            };
            let bound = modules.bindings(path, source, |import, old| {
                let (from, label) = modules.removed[old];
                for line in import.line..=import.end_line_or_start() {
                    if let Some(to) = edit.owner(line) && to != from {
                        let row = format!(
                            "- P{to} check {label} import: {old} at {path}:{line} ({label} by P{from})\n"
                        );
                        self.hints.push(Priority::StaleImport, path, (line, None), row);
                        break;
                    }
                }
            });
            if defs.is_empty() {
                continue;
            }
            let Some(calls) = analyzer.js_call_sites(Path::new(path), source) else {
                notes.coverage.scan_gap("joint_call_sites");
                let _ = writeln!(notes.text, "[partial] Joint call sites unavailable: {path}");
                continue;
            };
            for (site, args) in calls {
                let Some(to) = edit.owner(site.line) else {
                    continue;
                };
                check_deadline(deadline)?;
                let location = (site.line, Some(site.byte_column0));
                let (module, name) = if let Some(receiver) = site.receiver.as_deref() {
                    let Some(module) = bound.unique_import(receiver, true) else {
                        continue;
                    };
                    (module, site.name.as_str())
                } else if matches!(
                    site.dispatch,
                    CallDispatch::Direct | CallDispatch::Constructor
                ) {
                    (
                        bound.unique_import(&site.name, false).unwrap_or(path),
                        bound.original(&site.name),
                    )
                } else {
                    continue;
                };
                if let Some((def, link)) = defs.get(&(module, name)) {
                    def.record(&mut self.hints, to, path, location, *link, args);
                } else if module != path
                    && let Some(origin) = modules.forwarded(module, name)
                    && let Some((def, link)) = defs.get(&origin)
                {
                    let link = if matches!(link, Link::Moved) {
                        Link::Moved
                    } else {
                        Link::Forwarded
                    };
                    def.record(&mut self.hints, to, path, location, link, args);
                }
            }
        }
        Ok(())
    }
}
