//! File-coverage-first content section packer with round-robin match expansion and locator demotion.

use super::format::{
    ContentCapFooterParams, TruncatedNoticeParams, build_content_cap_footer,
    build_truncated_notice, file_omission_marker, fit_shrunk_match_line, format_annotated_line,
};
use super::locator::{
    DemotableFile, MAX_LOCATOR_LINES_PER_FILE, fits_budget, format_demoted_locators,
    format_file_locator,
};
use super::summary::{
    SCAN_BUDGET_REACHED_CLAUSE, format_incomplete_scan_banner, resolve_base_display,
    resolve_skip_note_suffix, summarize_omitted_dirs_for_base,
};
use crate::parse::types::{ContentSectionData, SearchLine, TextCost, measure_cost};

struct BudgetedLineEntry {
    line_number: usize,
    formatted: String,
    cost: TextCost,
}

struct BudgetedFileState<'a> {
    file: &'a str,
    raw_file: &'a str,
    header_cost: TextCost,
    match_entries: Vec<BudgetedLineEntry>,
    first_match_line: &'a SearchLine,
    shown_matches: usize,
}

impl BudgetedFileState<'_> {
    fn first_match_cost(&self) -> TextCost {
        let marker = measure_cost(&file_omission_marker(self.match_entries.len() - 1));
        self.header_cost + self.match_entries[0].cost + marker
    }
}

struct BudgetPack<'a> {
    states: Vec<BudgetedFileState<'a>>,
    actual_total_matches: usize,
    total_known_files: usize,
    total_files_lower_bound: bool,
    reserved_omitted_clause: &'a str,
    max_results_truncated: bool,
    budget_exceeded: bool,
    per_file_cap_files: &'a [String],
    char_budget: usize,
    byte_budget: usize,
    max_line_chars: usize,
    used: TextCost,
    shown_matches: usize,
    shown_files: usize,
}

impl<'a> BudgetPack<'a> {
    fn notice_cost(
        &self,
        shown_matches: usize,
        shown_files: usize,
        omitted_context_only: bool,
    ) -> TextCost {
        measure_cost(&build_truncated_notice(&TruncatedNoticeParams {
            shown_matches,
            total_matches: self.actual_total_matches,
            shown_files,
            total_files: self.total_known_files,
            total_files_lower_bound: self.total_files_lower_bound,
            max_results_truncated: self.max_results_truncated,
            omitted_context_only,
            budget_exceeded: self.budget_exceeded,
            omitted_dirs_clause: self.reserved_omitted_clause,
            per_file_cap_files: self.per_file_cap_files,
        }))
    }

    fn cover_files_phase(&mut self, header_cost: TextCost) -> bool {
        let total_files = self.states.len();
        let all_cost = self
            .states
            .iter()
            .fold(header_cost, |acc, st| acc + st.first_match_cost());
        let all_notice = self.notice_cost(
            total_files,
            total_files,
            total_files == self.actual_total_matches,
        );
        if (all_cost + all_notice).fits(self.char_budget, self.byte_budget) {
            for st in &mut self.states {
                st.shown_matches = 1;
                self.used += st.first_match_cost();
                self.shown_matches += 1;
                self.shown_files += 1;
            }
            return true;
        }

        let worst_notice = self.notice_cost(
            self.actual_total_matches,
            total_files.saturating_sub(1),
            false,
        );
        let min_omitted = if total_files > 1 {
            measure_cost(&format!(
                "\n... [+{total_files} more files; use output_mode: \"files_with_matches\"]"
            ))
        } else {
            TextCost::default()
        };
        let body_chars = self
            .char_budget
            .saturating_sub(header_cost.chars + worst_notice.chars);
        let body_bytes = self
            .byte_budget
            .saturating_sub(header_cost.bytes + worst_notice.bytes);
        let target_omitted = if total_files > 1 {
            TextCost {
                chars: min_omitted.chars.max((body_chars / 4).min(220)),
                bytes: min_omitted.bytes.max((body_bytes / 4).min(220)),
            }
        } else {
            TextCost::default()
        };

        for idx in 0..total_files {
            if self.try_add_first_match(idx, worst_notice, target_omitted) {
                continue;
            }
            if self.shown_files == 0 {
                if self.try_add_first_match(idx, worst_notice, min_omitted) {
                    break;
                }
                let st = &mut self.states[idx];
                let marker = measure_cost(&file_omission_marker(st.match_entries.len() - 1));
                let fixed = self.used
                    + st.header_cost
                    + marker
                    + worst_notice
                    + min_omitted
                    + TextCost { chars: 1, bytes: 1 };
                if let Some(shrunk) = fit_shrunk_match_line(
                    st.first_match_line,
                    self.char_budget.saturating_sub(fixed.chars),
                    self.byte_budget.saturating_sub(fixed.bytes),
                    self.max_line_chars,
                ) {
                    let shrunk_cost = TextCost::line(&shrunk);
                    st.match_entries[0].formatted = shrunk;
                    st.match_entries[0].cost = shrunk_cost;
                    st.shown_matches = 1;
                    self.used += st.header_cost + shrunk_cost + marker;
                    self.shown_matches += 1;
                    self.shown_files += 1;
                }
            }
            break;
        }
        self.shown_files > 0
    }

    fn try_add_first_match(
        &mut self,
        idx: usize,
        worst_notice: TextCost,
        reserve: TextCost,
    ) -> bool {
        let add = self.states[idx].first_match_cost();
        if (self.used + add + worst_notice + reserve).fits(self.char_budget, self.byte_budget) {
            self.states[idx].shown_matches = 1;
            self.used += add;
            self.shown_matches += 1;
            self.shown_files += 1;
            true
        } else {
            false
        }
    }

    fn expand_matches_phase(&mut self) {
        let mut exhausted = vec![false; self.states.len()];
        let mut progressed = true;
        while progressed {
            progressed = false;
            for (f, is_done) in exhausted.iter_mut().enumerate() {
                if *is_done {
                    continue;
                }
                let st = &self.states[f];
                if st.shown_matches >= st.match_entries.len() {
                    *is_done = true;
                    continue;
                }
                let entry_cost = st.match_entries[st.shown_matches].cost;
                let prev_marker = measure_cost(&file_omission_marker(
                    st.match_entries.len() - st.shown_matches,
                ));
                let next_marker = measure_cost(&file_omission_marker(
                    st.match_entries.len() - (st.shown_matches + 1),
                ));
                let next_used = TextCost {
                    chars: (self.used.chars + entry_cost.chars + next_marker.chars)
                        .saturating_sub(prev_marker.chars),
                    bytes: (self.used.bytes + entry_cost.bytes + next_marker.bytes)
                        .saturating_sub(prev_marker.bytes),
                };
                let next_shown = self.shown_matches + 1;
                let next_notice = self.notice_cost(
                    next_shown,
                    self.shown_files,
                    next_shown == self.actual_total_matches,
                );
                if (next_used + next_notice).fits(self.char_budget, self.byte_budget) {
                    self.states[f].shown_matches += 1;
                    self.used = next_used;
                    self.shown_matches = next_shown;
                    progressed = true;
                } else {
                    *is_done = true;
                }
            }
        }
    }
}

pub fn format_budgeted_content_section(
    header: &str,
    data: &ContentSectionData,
    char_budget: usize,
    byte_budget: usize,
) -> Option<String> {
    let res = &data.result;
    let raw_paths: Vec<&str> = res.files.iter().map(|fm| fm.file.as_str()).collect();
    let resolved = resolve_base_display(&raw_paths, res.external_base.as_deref());

    let mut effective_header = header.to_string();
    if let Some(banner) = format_incomplete_scan_banner(
        res.budget_exceeded,
        res.discovery_truncated,
        &res.skip_notes,
    ) {
        effective_header.push('\n');
        effective_header.push_str(&banner);
    }
    if let Some(prefix) = resolved.base_label {
        effective_header.push_str("\n[Base: \"");
        effective_header.push_str(&prefix);
        effective_header.push_str("\"]");
    }

    let header_cost = measure_cost(&effective_header);
    if char_budget <= header_cost.chars + 4 || byte_budget <= header_cost.bytes + 4 {
        return None;
    }

    let mut states = Vec::new();
    let mut has_any_context = false;
    for (fm, display_file) in res.files.iter().zip(resolved.display_paths) {
        let mut match_entries = Vec::new();
        let mut first_match_line: Option<&SearchLine> = None;
        for l in &fm.lines {
            if !l.is_match {
                has_any_context = true;
                continue;
            }
            let formatted = format_annotated_line(l, data.max_line_chars);
            let cost = TextCost::line(&formatted);
            if first_match_line.is_none() {
                first_match_line = Some(l);
            }
            match_entries.push(BudgetedLineEntry {
                line_number: l.line_number,
                formatted,
                cost,
            });
        }
        if let Some(first_line) = first_match_line {
            states.push(BudgetedFileState {
                file: display_file,
                raw_file: fm.file.as_str(),
                header_cost: TextCost::line(display_file),
                match_entries,
                first_match_line: first_line,
                shown_matches: 0,
            });
        }
    }
    if states.is_empty() {
        return None;
    }

    let skip_note_suffix =
        resolve_skip_note_suffix(&res.skip_notes, header_cost, char_budget, byte_budget);
    let skip_cost = measure_cost(&skip_note_suffix);
    let inner_char_budget = char_budget.saturating_sub(skip_cost.chars);
    let inner_byte_budget = byte_budget.saturating_sub(skip_cost.bytes);
    let effective_total: usize = states.iter().map(|s| s.match_entries.len()).sum();
    let actual_total_matches = res.total_matches.max(effective_total);
    let total_known_files = res
        .total_matched_files
        .unwrap_or(states.len() + res.omitted_files.len())
        .max(states.len() + res.omitted_files.len());
    let scan_omitted_refs: Vec<&str> = res.omitted_files.iter().map(String::as_str).collect();
    let raw_scan_clause = summarize_omitted_dirs_for_base(
        &scan_omitted_refs,
        res.external_base.as_deref(),
        resolved.stripped_sub.as_deref(),
        4,
    )
    .format_clause();
    let scan_clause_cost = measure_cost(&raw_scan_clause);
    let reserved_omitted_clause = if scan_clause_cost.chars <= inner_char_budget / 4
        && scan_clause_cost.bytes <= inner_byte_budget / 4
    {
        raw_scan_clause
    } else {
        String::new()
    };

    let mut pack = BudgetPack {
        states,
        actual_total_matches,
        total_known_files,
        total_files_lower_bound: res.total_matched_files_lower_bound,
        reserved_omitted_clause: &reserved_omitted_clause,
        max_results_truncated: res.truncated,
        budget_exceeded: res.budget_exceeded,
        per_file_cap_files: &res.per_file_cap_files,
        char_budget: inner_char_budget,
        byte_budget: inner_byte_budget,
        max_line_chars: data.max_line_chars,
        used: header_cost,
        shown_matches: 0,
        shown_files: 0,
    };

    if !pack.cover_files_phase(header_cost) {
        let first = &pack.states[0];
        let first_lines: Vec<usize> = first.match_entries.iter().map(|m| m.line_number).collect();
        let first_loc = format_file_locator(first.file, &first_lines, 1);
        let rest = total_known_files.saturating_sub(1);
        let plus = if res.total_matched_files_lower_bound {
            "+"
        } else {
            ""
        };
        let more = if rest > 0 || res.total_matched_files_lower_bound {
            let noun = if rest == 1 && plus.is_empty() {
                "file"
            } else {
                "files"
            };
            format!(" (+{rest}{plus} more {noun})")
        } else {
            String::new()
        };
        let total_label = if res.truncated {
            format!("{actual_total_matches}+")
        } else {
            actual_total_matches.to_string()
        };
        return Some(format!(
            "{effective_header}\n{first_loc}{more} [truncated: {total_label} matches]{skip_note_suffix}"
        ));
    }

    let total_files = pack.states.len();
    if pack.shown_files == total_files {
        pack.expand_matches_phase();
    }

    let mut parts: Vec<String> = vec![effective_header];
    for st in pack.states.iter().take(pack.shown_files) {
        parts.push(format!("\n{}", st.file));
        for line in &st.match_entries[..st.shown_matches] {
            parts.push(format!("\n{}", line.formatted));
        }
        let omitted_in_file = st.match_entries.len().saturating_sub(st.shown_matches);
        if omitted_in_file > 0 {
            parts.push(file_omission_marker(omitted_in_file));
        }
    }

    let omitted_context_only = pack.shown_files == total_files
        && pack.shown_matches == pack.actual_total_matches
        && has_any_context;
    let body_so_far = parts.concat();
    let body_cost = measure_cost(&body_so_far);
    let mut all_omitted_refs: Vec<&str> = pack.states[pack.shown_files..]
        .iter()
        .map(|st| st.raw_file)
        .collect();
    all_omitted_refs.extend(res.omitted_files.iter().map(String::as_str));

    let build_trunc_with_clause = |clause: &str| -> String {
        if pack.shown_files < total_files
            || pack.shown_matches < pack.actual_total_matches
            || omitted_context_only
        {
            build_truncated_notice(&TruncatedNoticeParams {
                shown_matches: pack.shown_matches,
                total_matches: pack.actual_total_matches,
                shown_files: pack.shown_files,
                total_files: total_known_files,
                total_files_lower_bound: res.total_matched_files_lower_bound,
                max_results_truncated: res.truncated,
                omitted_context_only,
                budget_exceeded: res.budget_exceeded,
                omitted_dirs_clause: clause,
                per_file_cap_files: &res.per_file_cap_files,
            })
        } else if res.truncated {
            let budget_part = if res.budget_exceeded {
                SCAN_BUDGET_REACHED_CLAUSE
            } else {
                ""
            };
            build_content_cap_footer(&ContentCapFooterParams {
                total_matches: res.total_matches,
                shown_files: pack.shown_files,
                total_matched_files: Some(total_known_files),
                total_matched_files_lower_bound: res.total_matched_files_lower_bound,
                omitted_count: all_omitted_refs.len(),
                omitted_dirs_clause: clause,
                per_file_cap_files: &res.per_file_cap_files,
                budget_suffix: budget_part,
            })
        } else if res.budget_exceeded {
            "\n... [scan budget reached — narrow 'path' or 'glob']".to_string()
        } else {
            String::new()
        }
    };

    let trunc_line = if all_omitted_refs.is_empty() {
        build_trunc_with_clause("")
    } else {
        let mut chosen = None;
        for max_dirs in [4usize, 2] {
            let clause = summarize_omitted_dirs_for_base(
                &all_omitted_refs,
                res.external_base.as_deref(),
                resolved.stripped_sub.as_deref(),
                max_dirs,
            )
            .format_clause();
            if clause.is_empty() {
                continue;
            }
            let cand = build_trunc_with_clause(&clause);
            if (body_cost + measure_cost(&cand)).fits(inner_char_budget, inner_byte_budget) {
                chosen = Some(cand);
                break;
            }
        }
        chosen.unwrap_or_else(|| build_trunc_with_clause(""))
    };

    let demoted_text = if pack.shown_files < total_files {
        let trunc_cost = measure_cost(&trunc_line);
        let rem_chars = inner_char_budget.saturating_sub(body_cost.chars + trunc_cost.chars);
        let rem_bytes = inner_byte_budget.saturating_sub(body_cost.bytes + trunc_cost.bytes);
        let unshown: Vec<DemotableFile<'_>> = pack.states[pack.shown_files..]
            .iter()
            .map(|st| DemotableFile {
                file: st.file,
                match_lines: st.match_entries.iter().map(|m| m.line_number).collect(),
            })
            .collect();
        format_demoted_locators(&unshown, rem_chars, rem_bytes, MAX_LOCATOR_LINES_PER_FILE)
    } else {
        String::new()
    };

    let result = format!("{body_so_far}{demoted_text}{trunc_line}{skip_note_suffix}");
    fits_budget(&result, char_budget, byte_budget).then_some(result)
}
