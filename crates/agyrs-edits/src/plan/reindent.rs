//! Indentation detection and replacement re-indentation for `ignore_indentation: true`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIndentStyle {
    pub(crate) uses_tabs: bool,
    pub(crate) step: usize,
}

pub(crate) fn get_leading_whitespace(line: &str) -> &str {
    let end = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..end]
}

pub(crate) fn measure_indent_cols(ws: &str, tab_width: usize) -> usize {
    let mut cols = 0usize;
    for b in ws.bytes() {
        if b == b'\t' {
            cols += tab_width - (cols % tab_width);
        } else {
            cols += 1;
        }
    }
    cols
}

fn detect_space_indent_step(lines: &[&str], base_cols: usize, fallback_step: usize) -> usize {
    let mut votes = [0usize; 9];
    let mut prev_cols = base_cols;
    let mut sampled = 0usize;
    for &line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('*') {
            continue;
        }
        let ws = get_leading_whitespace(line);
        if ws.contains('\t') {
            continue;
        }
        let cols = ws.len();
        if cols != base_cols {
            sampled += 1;
            if sampled > 120 {
                break;
            }
        }
        if cols == prev_cols {
            continue;
        }
        if let Some(d_base) = cols.checked_sub(base_cols)
            && (2..=8).contains(&d_base)
        {
            votes[d_base] += 1;
        }
        let d_prev = cols.abs_diff(prev_cols);
        if (2..=8).contains(&d_prev) {
            votes[d_prev] += 1;
        }
        prev_cols = cols;
    }
    (2..=8)
        .filter(|&step| votes[step] > 0)
        .max_by_key(|&step| {
            (
                votes[step],
                matches!(step, 2 | 4 | 8),
                step == fallback_step,
                std::cmp::Reverse(step),
            )
        })
        .unwrap_or_else(|| fallback_step.max(1))
}

pub(crate) fn detect_file_indent_step(
    normalized_content: &str,
    file_base_indent: &str,
) -> FileIndentStyle {
    if file_base_indent.contains('\t') {
        return FileIndentStyle {
            uses_tabs: true,
            step: 4,
        };
    }
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    let mut sample_lines: Vec<&str> = Vec::new();
    for line in normalized_content.split('\n') {
        if tab_lines + space_lines >= 120 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let ws = get_leading_whitespace(line);
        if ws.is_empty() {
            // Preserve zero-indent boundaries once indented lines start so separate top-level
            // blocks reset `prev_cols` instead of collapsing `0 -> step` transitions.
            if sample_lines
                .last()
                .is_some_and(|prev| !get_leading_whitespace(prev).is_empty())
            {
                sample_lines.push(line);
            }
            continue;
        }
        if ws.contains('\t') {
            tab_lines += 1;
        } else {
            space_lines += 1;
        }
        sample_lines.push(line);
    }
    if file_base_indent.is_empty() && tab_lines > space_lines && tab_lines >= 2 {
        return FileIndentStyle {
            uses_tabs: true,
            step: 4,
        };
    }
    let base_step = if (2..=8).contains(&file_base_indent.len()) {
        file_base_indent.len()
    } else {
        2
    };
    let detected = detect_space_indent_step(&sample_lines, 0, base_step);
    FileIndentStyle {
        uses_tabs: false,
        step: detected,
    }
}

pub(crate) fn reindent_replacement(
    norm_replacement: &str,
    target_base_indent: &str,
    file_base_indent: &str,
    file_style: FileIndentStyle,
) -> String {
    let file_uses_tabs = file_style.uses_tabs;
    let file_step = file_style.step.max(1);
    let (body, had_trailing_nl) = match norm_replacement.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm_replacement, false),
    };
    let raw_lines: Vec<&str> = body.split('\n').collect();

    let has_mixed_tabs_or_style_diff = (file_base_indent.contains('\t')
        && file_base_indent.contains(' '))
        || (target_base_indent.contains('\t') && target_base_indent.contains(' '))
        || (!file_base_indent.is_empty() && file_base_indent.contains('\t') != file_uses_tabs)
        || (!target_base_indent.is_empty() && target_base_indent.contains('\t') != file_uses_tabs)
        || raw_lines.iter().any(|&line| {
            if line.trim().is_empty() {
                return false;
            }
            let ws = get_leading_whitespace(line);
            (ws.contains('\t') && ws.contains(' '))
                || (!ws.is_empty() && ws.contains('\t') != file_uses_tabs)
        });

    let target_base_cols = measure_indent_cols(target_base_indent, 4);
    let file_base_cols = measure_indent_cols(file_base_indent, 4);
    let raw_uses_tabs = raw_lines
        .iter()
        .any(|&line| !line.trim().is_empty() && get_leading_whitespace(line).contains('\t'));
    let raw_uses_space_only = raw_lines.iter().any(|&line| {
        if line.trim().is_empty() {
            return false;
        }
        let ws = get_leading_whitespace(line);
        !ws.is_empty() && !ws.contains('\t')
    });
    let target_step =
        if target_base_indent.contains('\t') || (raw_uses_tabs && !raw_uses_space_only) {
            4
        } else {
            let fallback = if (2..=8).contains(&target_base_cols) {
                target_base_cols
            } else {
                file_step
            };
            detect_space_indent_step(&raw_lines, target_base_cols, fallback)
        };
    let needs_col_scaling =
        has_mixed_tabs_or_style_diff || (!file_uses_tabs && target_step != file_step);

    if target_base_indent == file_base_indent && !needs_col_scaling {
        return norm_replacement.to_string();
    }

    let same_style_unit = if file_uses_tabs { "\t" } else { " " };
    let mut lines: Vec<String> = Vec::with_capacity(raw_lines.len());
    for &line in &raw_lines {
        if line.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let lead = get_leading_whitespace(line);
        let rest = &line[lead.len()..];

        if !needs_col_scaling {
            let signed_len = file_base_indent.len() as isize
                + (lead.len() as isize - target_base_indent.len() as isize);
            let out_len = signed_len.max(0) as usize;
            lines.push(format!("{}{rest}", same_style_unit.repeat(out_len)));
            continue;
        }

        let line_cols = measure_indent_cols(lead, 4);
        let rel_cols = line_cols as isize - target_base_cols as isize;
        if rel_cols == 0 {
            lines.push(format!("{file_base_indent}{rest}"));
            continue;
        }
        if rel_cols > 0 {
            let pos = rel_cols as usize;
            let levels = pos / target_step;
            let rem = pos % target_step;
            if file_uses_tabs {
                lines.push(format!(
                    "{file_base_indent}{}{}{rest}",
                    "\t".repeat(levels),
                    " ".repeat(rem)
                ));
            } else {
                lines.push(format!(
                    "{file_base_indent}{}{rest}",
                    " ".repeat(levels * file_step + rem)
                ));
            }
            continue;
        }

        let neg = rel_cols.unsigned_abs();
        let neg_levels = neg / target_step;
        let neg_rem = neg % target_step;
        if file_uses_tabs {
            let delta_cols = neg_levels * 4 + neg_rem;
            let target_cols = file_base_cols.saturating_sub(delta_cols);
            lines.push(format!(
                "{}{}{rest}",
                "\t".repeat(target_cols / 4),
                " ".repeat(target_cols % 4)
            ));
        } else {
            let delta_cols = neg_levels * file_step + neg_rem;
            let target_cols = file_base_cols.saturating_sub(delta_cols);
            lines.push(format!("{}{rest}", " ".repeat(target_cols)));
        }
    }

    let mut out = lines.join("\n");
    if had_trailing_nl {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{detect_file_indent_step, detect_space_indent_step};

    #[test]
    fn space_indent_step_uses_mode_and_tie_breakers() {
        // 4-space file with a single 2-space continuation line (4 -> 6) stays step = 4.
        let rust_src = concat!(
            "fn demo() {\n",
            "    let a = 1;\n",
            "    let b = call(\n",
            "      arg_one,\n",
            "    );\n",
            "    if ok {\n",
            "        work();\n",
            "    }\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(rust_src, "    ").step, 4);

        // Multiple top-level 4-space functions with a 2-space continuation still detect step = 4.
        let flat_fns = concat!(
            "fn f1() {\n",
            "    step1();\n",
            "}\n",
            "fn f2() {\n",
            "    step2();\n",
            "}\n",
            "fn f3() {\n",
            "    call(\n",
            "      arg,\n",
            "    );\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(flat_fns, "").step, 4);

        // 2-space file with many lines at depth 2 (4 spaces) still detects step = 2.
        let two_space = concat!(
            "export function run(ok: boolean) {\n",
            "  if (ok) {\n",
            "    a1();\n",
            "    a2();\n",
            "    a3();\n",
            "    a4();\n",
            "    a5();\n",
            "    a6();\n",
            "  }\n",
            "}\n",
        );
        assert_eq!(detect_file_indent_step(two_space, "  ").step, 2);

        // Exact 3 vs 3 tie between common steps (2 and 4) prefers fallback_step, else smaller.
        let tie_lines = ["  a", "b", "    c", "d"];
        assert_eq!(detect_space_indent_step(&tie_lines, 0, 4), 4);
        assert_eq!(detect_space_indent_step(&tie_lines, 0, 8), 2);

        // Common step (2/4/8) beats uncommon step (3) on exact tie; dominant 3-space still wins.
        let tie_uncommon = ["   a", "b", "  c", "d"];
        assert_eq!(detect_space_indent_step(&tie_uncommon, 0, 3), 2);
        let three_space = "def f():\n   if ok:\n      work()\n   return 1\n";
        assert_eq!(detect_file_indent_step(three_space, "   ").step, 3);
    }
}
