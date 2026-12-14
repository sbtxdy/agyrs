use super::request::Selector;
use crate::render::filter::{
    FlatSymbol, KindFilter, SymbolFilter, filter_and_flatten_symbols, is_bare_top_level_symbol,
};
use agyrs_core::OutlineSymbol;
use std::fmt::Write;

#[derive(Clone)]
pub(super) struct SliceMember {
    order: usize,
    start_char: Option<usize>,
    is_symbol: bool,
    symbol_span: Option<(usize, usize)>,
    start: usize,
    end: usize,
    anchor: usize,
    label: String,
    hit: Option<usize>,
}

struct ResolvedRange {
    start: usize,
    end: usize,
    anchor: usize,
    hit: Option<usize>,
    label: String,
    symbol_span: Option<(usize, usize)>,
}

pub(super) struct MergedSelectors {
    pub windows: Vec<Window>,
    pub errors: Vec<(usize, String)>,
}

pub(super) struct ScanOutput {
    pub rev: String,
    pub lines: usize,
    pub windows: Vec<Window>,
    pub errors: Vec<(usize, String)>,
    pub rescan_members: Option<Vec<SliceMember>>,
}

#[derive(Clone)]
pub(super) struct Window {
    pub order: usize,
    pub start: usize,
    pub end: usize,
    pub anchor: usize,
    pub labels: Vec<String>,
    pub hits: Vec<usize>,
    pub rows: Vec<String>,
    pub unchanged: bool,
    pub clipped_first: bool,
    /// Guarded windows stay independent on replay, even at a line boundary.
    pub start_char: Option<usize>,
    pub skip_chars: usize,
    /// Exact Unicode scalar count of the first line (`start`), even when clipped mid-line.
    pub first_line_total_chars: usize,
    members: Vec<SliceMember>,
    remaining: usize,
    stopped: bool,
}

impl Window {
    pub(super) fn has_symbol(&self) -> bool {
        self.members.iter().any(|m| m.is_symbol)
    }
    pub(super) fn symbol_spans(&self) -> Vec<(usize, usize)> {
        self.members.iter().filter_map(|m| m.symbol_span).collect()
    }
    pub(super) fn was_stopped(&self) -> bool {
        self.stopped
    }
    pub(super) fn orders(&self) -> Vec<usize> {
        self.members.iter().map(|m| m.order).collect()
    }

    // Bound retained line bytes while keeping a first-line prefix for paging progress.
    fn collect(&mut self, number: usize, mut fragment: &str) {
        let index = number - self.start;
        if index == 0 {
            if self.skip_chars > 0 {
                let prefix = agyrs_core::budget::slice_safe_chars(fragment, self.skip_chars);
                self.skip_chars -= prefix.chars().count();
                fragment = &fragment[prefix.len()..];
            }
            self.first_line_total_chars += fragment.chars().count();
        }
        if self.stopped {
            return;
        }
        if index == self.rows.len() {
            if self.remaining == 0 {
                self.stopped = true;
                return;
            }
            self.remaining -= 1;
            self.rows.push(String::new());
        }
        if fragment.len() > self.remaining {
            if index == 0 {
                self.rows[index].push_str(agyrs_core::budget::slice_utf8_bytes(
                    fragment,
                    self.remaining,
                ));
                self.clipped_first = true;
            } else {
                self.rows.pop();
            }
            self.stopped = true;
        } else {
            self.rows[index].push_str(fragment);
            self.remaining -= fragment.len();
        }
    }
}

fn is_bare_top_level_flat(sym: &FlatSymbol) -> bool {
    sym.ancestors.is_empty() && is_bare_top_level_symbol(&[], &sym.name)
}

fn ambiguous_symbol(name: &str, flat: &[FlatSymbol], byte_cap: usize) -> String {
    let matches = flat.iter().filter(|s| s.is_match);
    let count = matches.clone().count();
    let has_top_level = matches.clone().any(is_bare_top_level_flat);
    let has_nested = matches.clone().any(|s| !is_bare_top_level_flat(s));
    let disambiguate_top_level = has_top_level && has_nested;
    let top_hint = name.strip_prefix("::").unwrap_or(name);
    let mut message = if disambiguate_top_level {
        format!(
            "ambiguous symbol '{name}' ({count} matches); narrow with a qualified name (e.g. Parent::name, or ::{top_hint} for top-level) or choose start_line/end_line:"
        )
    } else {
        format!(
            "ambiguous symbol '{name}' ({count} matches); narrow with a qualified name (e.g. Parent::name) or choose start_line/end_line:"
        )
    };
    for s in matches {
        if message.len() >= byte_cap {
            break;
        }
        let _ = write!(message, "\n  L{}-L{}  ", s.start_line, s.end_line);
        if !s.kind.is_empty() {
            let _ = write!(message, "{} ", s.kind);
        }
        if disambiguate_top_level && is_bare_top_level_flat(s) {
            message.push_str("::");
        } else {
            for ancestor in &s.ancestors {
                let _ = write!(message, "{ancestor}::");
            }
        }
        message.push_str(&s.name);
        if let Some(detail) = s.detail.as_deref().filter(|d| !d.is_empty()) {
            let _ = write!(message, "  {detail}");
        }
    }
    message
}

fn resolve_symbol_selector(
    name: &str,
    context: usize,
    kind: Option<&str>,
    symbols: &[OutlineSymbol],
    rust_source: Option<&str>,
    byte_cap: usize,
) -> Result<ResolvedRange, String> {
    let names = [name.to_owned()];
    let (_, filter) = SymbolFilter::compile_request(None, Some(names.as_slice()))?;
    let kind = kind.map(|s| [s.to_owned()]);
    let kinds = KindFilter::compile(kind.as_ref().map(|k| k.as_slice()))?;
    let flat = filter_and_flatten_symbols(symbols, false, filter.as_ref(), kinds.as_ref());
    let mut hits = flat.iter().filter(|s| s.is_match);
    let sym = hits
        .next()
        .ok_or_else(|| format!("symbol '{name}' was not found"))?;
    if hits.next().is_some() {
        let candidates = if let Some(source) = rust_source {
            let rich = crate::ts::extract::rust_symbols_with_conditions(source);
            filter_and_flatten_symbols(&rich, false, filter.as_ref(), kinds.as_ref())
        } else {
            flat
        };
        return Err(ambiguous_symbol(name, &candidates, byte_cap));
    }
    Ok(ResolvedRange {
        start: sym.start_line.saturating_sub(context).max(1),
        end: sym.end_line.saturating_add(context),
        anchor: sym.start_line,
        hit: None,
        label: name.to_owned(),
        symbol_span: Some((sym.start_line, sym.end_line)),
    })
}

pub(crate) fn resolve_edit_symbol(
    name: &str,
    symbols: &[OutlineSymbol],
    rust_source: Option<&str>,
    byte_cap: usize,
) -> Result<(usize, usize), String> {
    resolve_symbol_selector(name, 0, None, symbols, rust_source, byte_cap)
        .map(|range| (range.start, range.end))
}

pub(super) fn merge_members(members: Vec<SliceMember>, byte_cap: usize) -> Vec<Window> {
    let mut ranges: Vec<Window> = members
        .into_iter()
        .map(|member| Window {
            order: member.order,
            start: member.start,
            end: member.end,
            anchor: member.anchor,
            labels: vec![member.label.clone()],
            hits: member.hit.into_iter().collect(),
            rows: Vec::new(),
            unchanged: false,
            clipped_first: false,
            start_char: member.start_char,
            skip_chars: member.start_char.unwrap_or_default(),
            first_line_total_chars: 0,
            members: vec![member],
            remaining: byte_cap,
            stopped: false,
        })
        .collect();
    // Independent continuations must not split otherwise mergeable windows.
    ranges.sort_by_key(|r| (r.start_char.is_some(), r.start));
    let mut merged: Vec<Window> = Vec::new();
    for r in ranges {
        let should_merge = merged.last().is_some_and(|last| {
            // Re-merging resolved symbol ranges could insert unrequested gap lines.
            if last.start_char.is_some() || r.start_char.is_some() {
                return false;
            }
            if last.has_symbol() || r.has_symbol() {
                r.start <= last.end
            } else {
                r.start <= last.end.saturating_add(3)
            }
        });
        if should_merge && let Some(last) = merged.last_mut() {
            last.order = last.order.min(r.order);
            last.end = last.end.max(r.end);
            last.anchor = last.anchor.max(r.anchor);
            last.labels.extend(r.labels);
            last.hits.extend(r.hits);
            last.members.extend(r.members);
        } else {
            merged.push(r);
        }
    }
    merged.sort_by_key(|r| (r.start, r.order));
    merged
}

#[cfg(test)]
pub(super) fn merge_selectors(
    items: &[(usize, Selector)],
    symbols: &[OutlineSymbol],
    rust_source: Option<&str>,
    byte_cap: usize,
) -> MergedSelectors {
    merge_selectors_with_window_cap(
        items,
        &Default::default(),
        symbols,
        rust_source,
        byte_cap,
        byte_cap,
    )
}

pub(super) fn merge_selectors_with_window_cap(
    items: &[(usize, Selector)],
    offsets: &std::collections::BTreeMap<usize, usize>,
    symbols: &[OutlineSymbol],
    rust_source: Option<&str>,
    window_byte_cap: usize,
    ambiguity_byte_cap: usize,
) -> MergedSelectors {
    let mut members = Vec::new();
    let mut errors = Vec::new();
    for (index, selector) in items {
        let resolved = match selector {
            Selector::From(start) => Ok(ResolvedRange {
                start: *start,
                end: usize::MAX,
                anchor: *start,
                hit: None,
                label: format!("from L{start}"),
                symbol_span: None,
            }),
            Selector::Range(start, end) => Ok(ResolvedRange {
                start: *start,
                end: *end,
                anchor: *start,
                hit: None,
                label: format!("L{start}-L{end}"),
                symbol_span: None,
            }),
            Selector::Around { line, radius } => Ok(ResolvedRange {
                start: line.saturating_sub(*radius).max(1),
                end: line.saturating_add(*radius),
                anchor: *line,
                hit: Some(*line),
                label: format!("around L{line}"),
                symbol_span: None,
            }),
            Selector::Symbol {
                name,
                kind,
                context,
            } => resolve_symbol_selector(
                name,
                *context,
                kind.as_deref(),
                symbols,
                rust_source,
                ambiguity_byte_cap,
            ),
        };
        let range = match resolved {
            Ok(range) => range,
            Err(err) => {
                errors.push((*index, err));
                continue;
            }
        };
        members.push(SliceMember {
            order: *index,
            start_char: offsets.get(index).copied(),
            is_symbol: matches!(selector, Selector::Symbol { .. }),
            symbol_span: range.symbol_span,
            start: range.start,
            end: range.end,
            anchor: range.anchor,
            label: range.label,
            hit: range.hit,
        });
    }
    MergedSelectors {
        windows: merge_members(members, window_byte_cap),
        errors,
    }
}

/// Collect a bounded prefix per window while hashing all text, including unselected tails.
pub(super) struct Scan {
    pub windows: Vec<Window>,
    pub hash: agyrs_core::rev::ContentRevHasher,
    pub lines: usize,
    next_window: usize,
    open_line: bool,
}

impl Scan {
    pub fn new(windows: Vec<Window>) -> Self {
        Self {
            windows,
            hash: Default::default(),
            lines: 0,
            next_window: 0,
            open_line: false,
        }
    }
    pub fn push(&mut self, text: &str) {
        self.hash.update(text);
        for part in text.split_inclusive('\n') {
            let number = self.lines + 1;
            while self
                .windows
                .get(self.next_window)
                .is_some_and(|w| w.end < number)
            {
                self.next_window += 1;
            }
            for w in self.windows[self.next_window..]
                .iter_mut()
                .take_while(|w| w.start <= number)
            {
                if number <= w.end {
                    w.collect(number, part.strip_suffix('\n').unwrap_or(part));
                }
            }
            self.open_line = !part.ends_with('\n');
            if !self.open_line {
                self.lines += 1;
            }
        }
    }
    pub fn finish(mut self) -> ScanOutput {
        self.lines += usize::from(self.open_line);
        let max_anchor = self.lines.max(1);
        let mut valid = Vec::with_capacity(self.windows.len());
        let mut errors = Vec::new();
        let mut needs_rescan = false;
        for mut w in self.windows {
            if w.anchor <= max_anchor {
                w.end = w.end.min(self.lines);
                valid.push(w);
                continue;
            }
            let mut ok_members = Vec::new();
            for m in std::mem::take(&mut w.members) {
                if m.anchor > max_anchor {
                    errors.push((
                        m.order,
                        format!("line {} is outside a {}-line file", m.anchor, self.lines),
                    ));
                } else {
                    ok_members.push(m);
                }
            }
            if ok_members.is_empty() {
                continue;
            }
            ok_members.sort_by_key(|m| m.start);
            let mut has_unbridged_gap = false;
            if let Some(first) = ok_members.first() {
                let mut prev_end = first.end;
                let mut prev_has_symbol = first.is_symbol;
                for m in &ok_members[1..] {
                    let limit = if prev_has_symbol || m.is_symbol {
                        prev_end
                    } else {
                        prev_end.saturating_add(3)
                    };
                    if m.start > limit {
                        has_unbridged_gap = true;
                        break;
                    }
                    prev_end = prev_end.max(m.end);
                    prev_has_symbol |= m.is_symbol;
                }
            }
            if w.stopped || has_unbridged_gap {
                needs_rescan = true;
            }
            let new_start = ok_members.iter().map(|m| m.start).min().unwrap_or(w.start);
            let new_end = ok_members
                .iter()
                .map(|m| m.end)
                .max()
                .unwrap_or(w.end)
                .min(self.lines);
            let new_order = ok_members.iter().map(|m| m.order).min().unwrap_or(w.order);
            let new_anchor = ok_members
                .iter()
                .map(|m| m.anchor)
                .max()
                .unwrap_or(w.anchor);
            let drop_front = new_start.saturating_sub(w.start);
            if drop_front > 0 {
                let drain = drop_front.min(w.rows.len());
                w.rows.drain(..drain);
                w.clipped_first = false;
                w.first_line_total_chars = w.rows.first().map_or(0, |r| r.chars().count());
            }
            if self.lines == 0 {
                w.rows.clear();
            } else {
                let max_rows = new_end.saturating_sub(new_start).saturating_add(1);
                if w.rows.len() > max_rows {
                    w.rows.truncate(max_rows);
                }
            }
            w.order = new_order;
            w.start = new_start;
            w.end = new_end;
            w.anchor = new_anchor;
            w.labels = ok_members.iter().map(|m| m.label.clone()).collect();
            w.hits = ok_members.iter().filter_map(|m| m.hit).collect();
            w.members = ok_members;
            valid.push(w);
        }
        let rescan_members = needs_rescan.then(|| {
            valid
                .iter()
                .flat_map(|w| w.members.iter().cloned())
                .collect::<Vec<_>>()
        });
        ScanOutput {
            rev: self.hash.finish(),
            lines: self.lines,
            windows: valid,
            errors,
            rescan_members,
        }
    }
}
