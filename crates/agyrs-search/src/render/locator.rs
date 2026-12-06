//! Compact file:line locator demotion rendering.

use crate::parse::types::{TextCost, measure_cost};

pub const MAX_LOCATOR_LINES_PER_FILE: usize = 8;

pub struct DemotableFile<'a> {
    pub file: &'a str,
    pub match_lines: Vec<usize>,
}

pub fn format_file_locator(file: &str, match_lines: &[usize], max_lines: usize) -> String {
    if match_lines.is_empty() {
        return file.to_string();
    }
    let head: Vec<String> = match_lines
        .iter()
        .take(max_lines)
        .map(usize::to_string)
        .collect();
    if match_lines.len() <= max_lines {
        format!("{file}:{}", head.join(","))
    } else {
        format!(
            "{file}:{},+{}",
            head.join(","),
            match_lines.len() - max_lines
        )
    }
}

fn more_files_footer(leftover: usize, with_hint: bool) -> String {
    let noun = if leftover == 1 { "file" } else { "files" };
    let hint = if with_hint {
        "; use output_mode: \"files_with_matches\""
    } else {
        ""
    };
    format!("\n... [+{leftover} more {noun}{hint}]")
}

pub fn fits_budget(text: &str, char_budget: usize, byte_budget: usize) -> bool {
    text.len() <= byte_budget && text.chars().count() <= char_budget
}

pub fn format_demoted_locators(
    unshown: &[DemotableFile<'_>],
    rem_chars: usize,
    rem_bytes: usize,
    max_lines_per_file: usize,
) -> String {
    if unshown.is_empty() || rem_chars == 0 || rem_bytes == 0 {
        return String::new();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut used = TextCost::default();

    for (idx, item) in unshown.iter().enumerate() {
        let loc_line = format!(
            "\n{}",
            format_file_locator(item.file, &item.match_lines, max_lines_per_file)
        );
        let loc_cost = measure_cost(&loc_line);
        let leftover = unshown.len() - (idx + 1);
        let reserve_cost = if leftover > 0 {
            measure_cost(&more_files_footer(leftover, true))
        } else {
            TextCost::default()
        };
        if (used + loc_cost + reserve_cost).fits(rem_chars, rem_bytes) {
            lines.push(loc_line);
            used += loc_cost;
        } else {
            break;
        }
    }

    let leftover = unshown.len() - lines.len();
    if leftover == 0 {
        return lines.concat();
    }

    for with_hint in [true, false] {
        let footer = more_files_footer(leftover, with_hint);
        if (used + measure_cost(&footer)).fits(rem_chars, rem_bytes) {
            return format!("{}{footer}", lines.concat());
        }
    }

    String::new()
}
