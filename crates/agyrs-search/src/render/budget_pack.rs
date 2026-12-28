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
use crate::parse::types::{
    ContentSectionData, DefinitionPreview, EnclosingTag, SearchLine, SortBy, TextCost,
    is_non_prod_path, measure_cost,
};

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
    /// Indices into `match_entries` ordered by selection priority (`[def]` lines first in
    /// ascending line order, followed by non-definition lines in ascending line order).
    pick_order: Vec<usize>,
    representative_line: &'a SearchLine,
    has_def: bool,
    is_non_prod: bool,
    shown_matches: usize,
}

impl BudgetedFileState<'_> {
    fn first_match_cost(&self) -> TextCost {
        let marker = measure_cost(&file_omission_marker(self.match_entries.len() - 1));
        self.header_cost + self.match_entries[self.pick_order[0]].cost + marker
    }

    fn overflow_tier(&self) -> u8 {
        match (self.has_def, self.is_non_prod) {
            (true, false) => 0,
            (true, true) => 1,
            (false, false) => 2,
            (false, true) => 3,
        }
    }

    fn locator_match_lines(&self, max_head: usize) -> Vec<usize> {
        if !self.has_def || self.match_entries.len() <= max_head {
            return self.match_entries.iter().map(|m| m.line_number).collect();
        }
        let mut head_indices: Vec<usize> = self.pick_order[..max_head].to_vec();
        head_indices.sort_unstable();
        let mut lines: Vec<usize> = head_indices
            .into_iter()
            .map(|i| self.match_entries[i].line_number)
            .collect();
        for &idx in &self.pick_order[max_head..] {
            lines.push(self.match_entries[idx].line_number);
        }
        lines
    }
}

struct BudgetPack<'a> {
    states: Vec<BudgetedFileState<'a>>,
    sort_by: SortBy,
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
    fn file_priority_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.states.len()).collect();
        if self.sort_by == SortBy::Path {
            order.sort_by_key(|&idx| self.states[idx].overflow_tier());
        }
        order
    }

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

        for idx in self.file_priority_order() {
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
                    st.representative_line,
                    self.char_budget.saturating_sub(fixed.chars),
                    self.byte_budget.saturating_sub(fixed.bytes),
                    self.max_line_chars,
                ) {
                    let shrunk_cost = TextCost::line(&shrunk);
                    let rep_idx = st.pick_order[0];
                    st.match_entries[rep_idx].formatted = shrunk;
                    st.match_entries[rep_idx].cost = shrunk_cost;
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
                let next_entry_idx = st.pick_order[st.shown_matches];
                let entry_cost = st.match_entries[next_entry_idx].cost;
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
        let mut def_indices = Vec::new();
        let mut non_def_indices = Vec::new();
        let mut first_match_line: Option<&SearchLine> = None;
        let mut first_def_line: Option<&SearchLine> = None;
        for l in &fm.lines {
            if !l.is_match {
                has_any_context = true;
                continue;
            }
            let entry_idx = match_entries.len();
            let is_def = l.annotation.as_ref().is_some_and(EnclosingTag::is_def)
                || matches!(
                    l.definition.as_deref(),
                    Some(DefinitionPreview::Short(_) | DefinitionPreview::Requested { .. })
                );
            if is_def {
                def_indices.push(entry_idx);
                if first_def_line.is_none() {
                    first_def_line = Some(l);
                }
            } else {
                non_def_indices.push(entry_idx);
            }
            if first_match_line.is_none() {
                first_match_line = Some(l);
            }
            let formatted = format_annotated_line(l, data.max_line_chars);
            let cost = TextCost::line(&formatted);
            match_entries.push(BudgetedLineEntry {
                line_number: l.line_number,
                formatted,
                cost,
            });
        }
        if let Some(representative_line) = first_def_line.or(first_match_line) {
            let has_def = !def_indices.is_empty();
            let mut pick_order = def_indices;
            pick_order.extend(non_def_indices);
            states.push(BudgetedFileState {
                file: display_file,
                raw_file: fm.file.as_str(),
                header_cost: TextCost::line(display_file),
                match_entries,
                pick_order,
                representative_line,
                has_def,
                is_non_prod: is_non_prod_path(fm.file.as_str()),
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
        sort_by: data.sort_by,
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
        let first_idx = pack.file_priority_order().first().copied().unwrap_or(0);
        let first = &pack.states[first_idx];
        let first_lines = first.locator_match_lines(1);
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
    for st in pack.states.iter().filter(|st| st.shown_matches > 0) {
        parts.push(format!("\n{}", st.file));
        let mut selected_indices: Vec<usize> = st.pick_order[..st.shown_matches].to_vec();
        selected_indices.sort_unstable();
        for line_idx in selected_indices {
            parts.push(format!("\n{}", st.match_entries[line_idx].formatted));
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
    let mut all_omitted_refs: Vec<&str> = pack
        .states
        .iter()
        .filter(|st| st.shown_matches == 0)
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
        let unshown: Vec<DemotableFile<'_>> = pack
            .states
            .iter()
            .filter(|st| st.shown_matches == 0)
            .map(|st| DemotableFile {
                file: st.file,
                match_lines: st.locator_match_lines(MAX_LOCATOR_LINES_PER_FILE),
            })
            .collect();
        format_demoted_locators(&unshown, rem_chars, rem_bytes, MAX_LOCATOR_LINES_PER_FILE)
    } else {
        String::new()
    };

    let result = format!("{body_so_far}{demoted_text}{trunc_line}{skip_note_suffix}");
    fits_budget(&result, char_budget, byte_budget).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::types::{DEFAULT_MAX_LINE_CHARS, FileMatches, TextSearchResult};
    use std::path::PathBuf;

    fn make_match_line(
        line_number: usize,
        text: &str,
        annotation: Option<EnclosingTag>,
    ) -> SearchLine {
        SearchLine {
            line_number,
            text: text.into(),
            is_match: true,
            match_start: Some(0),
            match_end: Some(text.len().min(6)),
            extra_match_spans: Vec::new(),
            annotation,
            definition: None,
        }
    }

    fn def_tag(name: &str, start: usize, end: usize) -> EnclosingTag {
        EnclosingTag::Def {
            kind: "fn".to_string(),
            name: name.to_string(),
            start_line: start,
            end_line: end,
            signature: None,
        }
    }

    fn ref_tag(caller: &str, start: usize, end: usize) -> EnclosingTag {
        EnclosingTag::RefIn {
            kind: "fn".to_string(),
            name: caller.to_string(),
            start_line: start,
            end_line: end,
        }
    }

    fn make_file(path: &str, lines: Vec<SearchLine>) -> FileMatches {
        let count = lines.iter().filter(|l| l.is_match).count();
        FileMatches {
            file: path.to_string(),
            source_rev: String::new(),
            abs_path: PathBuf::from(path),
            lines,
            count,
        }
    }

    fn build_mixed_section(sort_by: SortBy) -> ContentSectionData {
        let files = vec![
            make_file(
                "a_tests/alpha_test.rs",
                vec![make_match_line(
                    5,
                    "    target_fn(); // alpha test call padding 0123456789",
                    Some(ref_tag("t_alpha", 1, 8)),
                )],
            ),
            make_file(
                "a_tests/beta_test.rs",
                vec![make_match_line(
                    5,
                    "    target_fn(); // beta test call padding 0123456789",
                    Some(ref_tag("t_beta", 1, 8)),
                )],
            ),
            make_file(
                "b_mocks/client_mock.rs",
                vec![make_match_line(
                    5,
                    "    target_fn(); // mock call padding 0123456789",
                    Some(ref_tag("m_run", 1, 8)),
                )],
            ),
            make_file(
                "src/caller.rs",
                vec![make_match_line(
                    5,
                    "    target_fn(); // prod caller padding 0123456789",
                    Some(ref_tag("run", 1, 8)),
                )],
            ),
            make_file(
                "src/z_impl.rs",
                vec![make_match_line(
                    10,
                    "pub fn target_fn() { // prod definition padding 0123456789",
                    Some(def_tag("target_fn", 10, 20)),
                )],
            ),
        ];
        ContentSectionData {
            result: TextSearchResult {
                total_matches: files.len(),
                total_matched_files: Some(files.len()),
                files,
                ..TextSearchResult::default()
            },
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            sort_by,
        }
    }

    #[test]
    fn single_file_tight_budget_picks_def_line_first_and_renders_ascending() {
        let data = ContentSectionData {
            result: TextSearchResult {
                files: vec![make_file(
                    "src/engine.rs",
                    vec![
                        make_match_line(
                            10,
                            "    target(); // early caller ref padding 0123456789",
                            Some(ref_tag("init", 8, 12)),
                        ),
                        make_match_line(
                            25,
                            "    target(); // second caller ref padding 0123456789",
                            Some(ref_tag("warm", 20, 28)),
                        ),
                        make_match_line(
                            120,
                            "pub fn target() { // canonical definition body start",
                            Some(def_tag("target", 120, 140)),
                        ),
                        make_match_line(
                            200,
                            "    target(); // late caller ref padding 0123456789",
                            Some(ref_tag("done", 198, 205)),
                        ),
                    ],
                )],
                total_matches: 4,
                total_matched_files: Some(1),
                ..TextSearchResult::default()
            },
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            sort_by: SortBy::Path,
        };

        let one_line = format_budgeted_content_section("## Query 1 [text] target", &data, 230, 230)
            .expect("single def line should fit in 230 bytes");
        assert!(one_line.chars().count() <= 230 && one_line.len() <= 230);
        assert!(
            one_line.contains("  120: [def fn target L120-L140]"),
            "expected [def] line in tight single-match view:\n{one_line}"
        );
        assert!(
            !one_line.contains("early caller ref"),
            "ref line should not displace [def] line:\n{one_line}"
        );

        let two_lines =
            format_budgeted_content_section("## Query 1 [text] target", &data, 320, 320)
                .expect("two lines should fit in 320 bytes");
        assert!(two_lines.chars().count() <= 320 && two_lines.len() <= 320);
        let pos_l10 = two_lines
            .find("  10: [ref in fn init")
            .expect("L10 present");
        let pos_l120 = two_lines
            .find("  120: [def fn target L120-L140]")
            .expect("L120 present");
        assert!(
            pos_l10 < pos_l120,
            "expanded lines inside file must render in ascending line order:\n{two_lines}"
        );
        assert!(
            !two_lines.contains("second caller ref") && !two_lines.contains("late caller ref"),
            "only 2 lines should expand under 320B:\n{two_lines}"
        );
    }

    #[test]
    fn overflow_prioritizes_def_and_prod_files_preserving_original_order_and_omitted_dirs() {
        let data = build_mixed_section(SortBy::Path);
        let packed =
            format_budgeted_content_section("## Query 1 [text] target_fn", &data, 420, 420)
                .expect("packed section");
        assert!(packed.chars().count() <= 420 && packed.len() <= 420);
        let pos_caller = packed.find("\nsrc/caller.rs\n").expect("prod caller shown");
        let pos_def = packed.find("\nsrc/z_impl.rs\n").expect("prod def shown");
        assert!(
            pos_caller < pos_def,
            "selected files must preserve original path order:\n{packed}"
        );
        assert!(
            packed.contains("[def fn target_fn L10-L20]"),
            "expected [def] snippet:\n{packed}"
        );
        assert!(
            !packed.contains("alpha test call")
                && !packed.contains("beta test call")
                && !packed.contains("mock call"),
            "test/mock files must not crowd out prod/def files:\n{packed}"
        );
        assert!(
            packed.contains("omitted dirs: a_tests/ (2), b_mocks/ (1)"),
            "non-prefix selection must summarize true omitted files:\n{packed}"
        );

        // When all files fit in budget, exact original input order must be preserved untouched.
        let full =
            format_budgeted_content_section("## Query 1 [text] target_fn", &data, 2_000, 2_000)
                .expect("full section");
        let positions: Vec<usize> = [
            "a_tests/alpha_test.rs",
            "a_tests/beta_test.rs",
            "b_mocks/client_mock.rs",
            "src/caller.rs",
            "src/z_impl.rs",
        ]
        .iter()
        .map(|&name| full.find(name).expect("file present"))
        .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "all_fit must keep 100% original file order:\n{full}"
        );
    }

    #[test]
    fn overflow_with_sort_by_mtime_strictly_preserves_mtime_order() {
        let data = build_mixed_section(SortBy::Mtime);
        let packed =
            format_budgeted_content_section("## Query 1 [text] target_fn", &data, 420, 420)
                .expect("mtime packed section");
        assert!(packed.chars().count() <= 420 && packed.len() <= 420);
        assert!(
            packed.contains("alpha test call") && packed.contains("beta test call"),
            "sort_by=mtime must strictly keep newest files first:\n{packed}"
        );
        assert!(
            !packed.contains("prod definition padding"),
            "sort_by=mtime must not reorder older def file ahead of newer files:\n{packed}"
        );
        assert!(
            packed.contains("omitted dirs: src/ (2), b_mocks/ (1)"),
            "expected omitted dirs for older unselected files:\n{packed}"
        );
    }

    #[test]
    fn multibyte_utf8_respects_both_char_and_byte_budgets() {
        let files = vec![
            make_file(
                "tests/中文_test.rs",
                vec![make_match_line(
                    3,
                    "    target_utf8(); // 🚀中文测试用例填充说明文字零一二三四五",
                    Some(ref_tag("test_cn", 1, 5)),
                )],
            ),
            make_file(
                "src/cn_caller.rs",
                vec![make_match_line(
                    7,
                    "    target_utf8(); // 🚀中文调用点说明文字零一二三四五",
                    Some(ref_tag("call_cn", 5, 9)),
                )],
            ),
            make_file(
                "src/cn_def.rs",
                vec![make_match_line(
                    10,
                    "pub fn target_utf8() { // 🚀中文核心定义实现说明文字",
                    Some(def_tag("target_utf8", 10, 22)),
                )],
            ),
        ];
        let data = ContentSectionData {
            result: TextSearchResult {
                total_matches: files.len(),
                total_matched_files: Some(files.len()),
                files,
                ..TextSearchResult::default()
            },
            max_line_chars: DEFAULT_MAX_LINE_CHARS,
            sort_by: SortBy::Path,
        };

        for (char_budget, byte_budget) in [(300, 320), (400, 350), (350, 500), (500, 450)] {
            let out = format_budgeted_content_section(
                "## Query 1 [text] target_utf8",
                &data,
                char_budget,
                byte_budget,
            )
            .expect("utf8 budget pack");
            assert!(
                out.chars().count() <= char_budget && out.len() <= byte_budget,
                "exceeded ({char_budget}c, {byte_budget}B): got ({}c, {}B)\n{out}",
                out.chars().count(),
                out.len()
            );
            assert!(
                out.contains("src/cn_def.rs") && out.contains("[def fn target_utf8 L10-L22]"),
                "prod [def] file should survive tight UTF-8 budget ({char_budget}c, {byte_budget}B):\n{out}"
            );
        }
    }
}
