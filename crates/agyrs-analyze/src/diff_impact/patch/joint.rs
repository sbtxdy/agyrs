//! Attribute static candidates only to changed lines in the final overlay.
mod js;
use super::super::caller_targets::CollectedCallerTargets;
use super::super::callers::{CallerHit, CallerTarget};
use super::super::diff_parse::LineRange;
use super::super::symbols::{FileImpactSummary, SymbolChange, SymbolChangeKind};
use super::parse::Owners;
use super::{FileVersionPair, Report};
use crate::dep_graph::resolve::js_ts::is_ts_source;
use crate::identity::SiteKind;
use std::collections::BTreeSet;
use std::fmt::Write;

fn definition_owner(symbol: &SymbolChange, origin: &Owners) -> Option<usize> {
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
    Some(block)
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
    line: usize,
    removed: bool,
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
        let (rank, label, detail) = match (link, self.removed) {
            (Link::Moved, _) => (BreakingCall, "check moved import", ""),
            (Link::Direct, true) => (BreakingCall, "removed symbol", ""),
            (_, true) => (Uncertain, "check removed symbol binding", ""),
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

    // Gaps from deleted arguments belong to a call only when both sides are inside it.
    fn call_owners(&self, start: usize, end: usize) -> impl Iterator<Item = usize> + '_ {
        let new = &self.owners.new;
        let gaps = &self.owners.deleted_before;
        let first = new.partition_point(|(r, _)| r.end < start);
        let gap = gaps.partition_point(|(line, _)| *line <= start);
        let single = self.owners.blocks.first().copied().filter(|_| {
            let ranges = &self.pair.diff.new_ranges;
            self.owners.blocks.len() == 1
                && ranges
                    .get(ranges.partition_point(|r| r.end < start))
                    .is_some_and(|r| r.start <= end)
        });
        single
            .into_iter()
            .chain(
                new[first..]
                    .iter()
                    .take_while(move |(r, _)| r.start <= end)
                    .map(|(_, id)| *id),
            )
            .chain(
                gaps[gap..]
                    .iter()
                    .take_while(move |(line, _)| *line <= end)
                    .map(|(_, id)| *id),
            )
    }
}

pub(super) struct Analysis<'a> {
    blocks: usize,
    edits: Vec<Edited<'a>>,
    definitions: Vec<Vec<Definition<'a>>>,
    hints: Hints,
}

impl<'a> Analysis<'a> {
    pub(super) fn new(
        pairs: &'a [FileVersionPair],
        owners: &'a [Owners],
        summaries: &'a [FileImpactSummary],
        collected: &'a CollectedCallerTargets,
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
                    changed_reexport: matches!(
                        summary.status,
                        super::FileDiffStatus::Modified | super::FileDiffStatus::Renamed
                    ) && is_ts_source(&summary.new_path)
                        && summary.changes.iter().any(|c| {
                            // A long list can keep the same abbreviated outline name
                            // after an alias changes. Compare full AST names in that case too.
                            c.kind == "reexport" && !matches!(c.change, SymbolChangeKind::Added)
                        }),
                })
                .collect();
            result.definitions = collected
                .targets
                .iter()
                .zip(&collected.declarations)
                .map(|(target, declarations)| {
                    let mut defs = Vec::new();
                    for declaration in declarations {
                        let index = declaration.file;
                        let file = &summaries[index];
                        let symbol = &file.changes[declaration.change];
                        let Some(block) = definition_owner(symbol, &owners[index]) else {
                            continue;
                        };
                        defs.push(Definition {
                            block,
                            file,
                            line: symbol.start_line,
                            removed: matches!(symbol.change, SymbolChangeKind::Removed),
                            target,
                            arity: None,
                        });
                    }
                    defs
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
        let [def] = self.definitions[index].as_slice() else {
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
