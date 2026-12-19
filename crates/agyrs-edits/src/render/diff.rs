//! Compact unified diff generation powered by `similar::TextDiff`.

use crate::types::{PlanOp, PlannedWrite};
use agyrs_core::budget::{compute_water_fill_budgets, json_string_encoded_len};
use agyrs_core::encoding::normalize_crlf_cow;
use rayon::prelude::*;
use similar::TextDiff;
use std::borrow::Cow;

const MCP_DIFF_RECEIPT_SLACK_BYTES: usize = 448;

fn build_compact_unified_diff(
    old_text: &str,
    new_text: &str,
    old_label: &str,
    new_label: &str,
) -> String {
    let old_norm = normalize_crlf_cow(old_text);
    let new_norm = normalize_crlf_cow(new_text);
    if old_norm == new_norm {
        return String::new();
    }
    let diff = TextDiff::from_lines(old_norm.as_ref(), new_norm.as_ref());
    let mut rendered = diff
        .unified_diff()
        .context_radius(2)
        .missing_newline_hint(false)
        .header(old_label, new_label)
        .to_string();
    while rendered.ends_with('\n') {
        rendered.pop();
    }
    rendered
}

struct FileDiff<'a> {
    header: String,
    body: Cow<'a, str>,
    sign: Option<char>,
}

impl<'a> FileDiff<'a> {
    fn whole(path: &str, text: &'a str, created: bool) -> Option<Self> {
        let body = normalize_crlf_cow(text);
        let count = body.lines().count();
        if count == 0 {
            return None;
        }
        let range = if count == 1 {
            "1".to_owned()
        } else {
            format!("1,{count}")
        };
        let (header, sign) = if created {
            (
                format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +{range} @@"),
                '+',
            )
        } else {
            (
                format!("--- a/{path}\n+++ /dev/null\n@@ -{range} +0,0 @@"),
                '-',
            )
        };
        Some(Self {
            header,
            body,
            sign: Some(sign),
        })
    }

    fn from_plan(plan: &'a PlannedWrite) -> Option<Self> {
        if plan.is_no_op {
            return None;
        }
        let path = &plan.rel_path;
        match &plan.op {
            PlanOp::Delete => match plan.diff_old_text.as_deref() {
                Some(text) => Self::whole(path, text, false),
                None => Some(Self {
                    header: format!("--- a/{path}\n+++ /dev/null\n(binary or symlink deleted)"),
                    body: Cow::Borrowed(""),
                    sign: None,
                }),
            },
            PlanOp::Write { created: true } => {
                Self::whole(path, plan.diff_new_text.as_deref()?, true)
            }
            PlanOp::CaseOnlyRename { .. } | PlanOp::MoveRename(_) => {
                let dest = plan.effective_rel_path();
                let header = format!("rename from {path}\nrename to {dest}");
                let mut body = String::new();
                if let (Some(old), Some(new)) =
                    (plan.diff_old_text.as_deref(), plan.diff_new_text.as_deref())
                    && old != new
                {
                    body = build_compact_unified_diff(
                        old,
                        new,
                        &format!("a/{path}"),
                        &format!("b/{dest}"),
                    );
                }
                Some(Self {
                    header,
                    body: body.into(),
                    sign: None,
                })
            }
            PlanOp::Write { created: false } => {
                let (old, new) = (
                    plan.diff_old_text.as_deref()?,
                    plan.diff_new_text.as_deref()?,
                );
                let body = build_compact_unified_diff(
                    old,
                    new,
                    &format!("a/{path}"),
                    &format!("b/{path}"),
                );
                (!body.is_empty()).then_some(Self {
                    header: String::new(),
                    body: body.into(),
                    sign: None,
                })
            }
        }
    }

    fn size(&self, cost: impl Fn(&str) -> usize + Copy) -> usize {
        if let Some(sign) = self.sign {
            let sign_cost = cost(&sign.to_string());
            return cost(&self.header)
                + self
                    .body
                    .lines()
                    .map(|line| cost("\n") + sign_cost + cost(line))
                    .sum::<usize>();
        }
        if self.body.is_empty() {
            cost(&self.header)
        } else if self.header.is_empty() {
            cost(&self.body)
        } else {
            cost(&self.header) + cost("\n") + cost(&self.body)
        }
    }

    fn changed_lines(&self) -> usize {
        if self.sign.is_some() {
            return self.body.lines().count();
        }
        let mut block = self.header.clone();
        if !block.is_empty() && !self.body.is_empty() {
            block.push('\n');
        }
        block.push_str(&self.body);
        changed_line_count(&block)
    }

    fn render(&self, limit: usize, wire: bool) -> (String, usize) {
        if self.size(|text| line_cost(text, wire)) <= limit {
            let mut rendered = self.header.clone();
            if let Some(sign) = self.sign {
                for line in self.body.lines() {
                    rendered.push('\n');
                    rendered.push(sign);
                    rendered.push_str(line);
                }
                return (rendered, self.body.lines().count());
            }
            if !self.header.is_empty() && !self.body.is_empty() {
                rendered.push('\n');
            }
            rendered.push_str(&self.body);
            let shown = changed_line_count(&rendered);
            return (rendered, shown);
        }
        if let Some(sign) = self.sign {
            return self.preview_whole(limit, wire, sign);
        }
        let mut block = self.header.clone();
        if !block.is_empty() && !self.body.is_empty() {
            block.push('\n');
        }
        block.push_str(&self.body);
        preview_block(&block, limit, wire)
    }

    fn preview_whole(&self, limit: usize, wire: bool, sign: char) -> (String, usize) {
        let marker = "... [rows omitted]";
        let mut rendered = self.header.clone();
        let header_cost = line_cost(&rendered, wire);
        let Some(mut budget) = limit.checked_sub(header_cost + line_cost(marker, wire) + 1) else {
            return (String::new(), 0);
        };
        let mut head_rows = Vec::new();
        let mut tail_rows = Vec::new();
        let mut head = self.body.lines();
        let mut tail = self.body.lines().rev();
        let mut remaining = self.body.lines().count();
        let sign_cost = line_cost(&sign.to_string(), wire);
        while remaining > 0 {
            for from_left in [true, false] {
                if remaining == 0 {
                    break;
                }
                let line = if from_left { head.next() } else { tail.next() }
                    .expect("remaining line count matches the body");
                remaining -= 1;
                let cost = line_cost("\n", wire) + sign_cost + line_cost(line, wire);
                if cost <= budget {
                    budget -= cost;
                    if from_left {
                        head_rows.push(line);
                    } else {
                        tail_rows.push(line);
                    }
                }
            }
        }
        let shown = head_rows.len() + tail_rows.len();
        for line in head_rows {
            rendered.push('\n');
            rendered.push(sign);
            rendered.push_str(line);
        }
        if shown < self.body.lines().count() {
            rendered.push('\n');
            rendered.push_str(marker);
        }
        for line in tail_rows.into_iter().rev() {
            rendered.push('\n');
            rendered.push(sign);
            rendered.push_str(line);
        }
        (rendered, shown)
    }
}

fn build_plan_diff_block(p: &PlannedWrite) -> Option<FileDiff<'_>> {
    if p.is_no_op {
        return None;
    }
    FileDiff::from_plan(p)
}

fn line_cost(line: &str, wire: bool) -> usize {
    if wire {
        json_string_encoded_len(line) - 2
    } else {
        line.len()
    }
}

fn changed_line_count(block: &str) -> usize {
    let rows: Vec<_> = block.lines().collect();
    let start = rows
        .iter()
        .position(|line| line.starts_with("@@ "))
        .map_or(0, |index| index + 1);
    rows[start..]
        .iter()
        .filter(|line| line.starts_with('+') || line.starts_with('-'))
        .count()
}

fn preview_block(block: &str, budget: usize, wire: bool) -> (String, usize) {
    let rows: Vec<_> = block.lines().collect();
    if budget == 0 || rows.is_empty() {
        return (String::new(), 0);
    }
    let hunk = rows.iter().position(|line| line.starts_with("@@ "));
    let header_rows = hunk.map_or(3.min(rows.len()), |index| index + 1);
    let (header, body) = rows.split_at(header_rows);
    let header_cost: usize = header.iter().map(|line| line_cost(line, wire) + 1).sum();
    if header_cost >= budget {
        return (String::new(), 0);
    }
    let marker = "... [rows omitted]";
    let room = budget - header_cost;
    let hunk_starts: Vec<_> = body
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("@@ "))
        .map(|(index, _)| index)
        .collect();
    if !hunk_starts.is_empty() {
        let starts: Vec<_> = std::iter::once(0)
            .chain(hunk_starts.iter().copied())
            .collect();
        let mut groups = Vec::with_capacity(starts.len());
        for (index, &start) in starts.iter().enumerate() {
            let end = starts.get(index + 1).copied().unwrap_or(body.len());
            groups.push((start, end));
        }
        let mut selected_groups = vec![false; groups.len()];
        let mut remaining = room.saturating_sub(line_cost(marker, wire) + 1);
        let mut left = 0;
        let mut right = groups.len();
        while left < right {
            for from_left in [true, false] {
                if left == right {
                    break;
                }
                let index = if from_left { left } else { right - 1 };
                let (start, end) = groups[index];
                let group_size: usize = body[start..end]
                    .iter()
                    .map(|line| line_cost(line, wire) + 1)
                    .sum();
                if group_size <= remaining {
                    remaining -= group_size;
                    selected_groups[index] = true;
                }
                if from_left {
                    left += 1;
                } else {
                    right -= 1;
                }
            }
        }
        let mut out = header.join("\n");
        let mut shown = 0;
        let mut skipped = false;
        for (index, &(start, end)) in groups.iter().enumerate() {
            if selected_groups[index] {
                if skipped {
                    out.push('\n');
                    out.push_str(marker);
                    skipped = false;
                }
                for line in &body[start..end] {
                    out.push('\n');
                    out.push_str(line);
                    if line.starts_with('+') || line.starts_with('-') {
                        shown += 1;
                    }
                }
            } else {
                skipped = true;
            }
        }
        if skipped {
            out.push('\n');
            out.push_str(marker);
        }
        return (out, shown);
    }
    let mut selected = vec![false; body.len()];
    let mut used = line_cost(marker, wire) + 1;
    if used > room {
        return (String::new(), 0);
    }
    let mut left = 0;
    let mut right = body.len();
    while left < right {
        for from_left in [true, false] {
            if left == right {
                break;
            }
            let index = if from_left { left } else { right - 1 };
            let cost = line_cost(body[index], wire) + 1;
            if used + cost <= room {
                used += cost;
                selected[index] = true;
            } else if from_left {
                left += 1;
            } else {
                right -= 1;
            }
            if from_left && selected[index] {
                left += 1;
            } else if !from_left && selected[index] {
                right -= 1;
            }
        }
    }
    let shown = body
        .iter()
        .zip(&selected)
        .filter(|(line, keep)| **keep && (line.starts_with('+') || line.starts_with('-')))
        .count();
    if shown == body.len() {
        return (block.to_owned(), shown);
    }
    let mut out = header.join("\n");
    out.push('\n');
    let mut skipped = false;
    for (index, line) in body.iter().enumerate() {
        if selected[index] {
            if skipped {
                out.push('\n');
                out.push_str(marker);
                skipped = false;
            }
            out.push('\n');
            out.push_str(line);
        } else {
            skipped = true;
        }
    }
    if skipped {
        out.push('\n');
        out.push_str(marker);
    }
    (out, shown)
}

pub(crate) fn build_plans_diff_section(
    plans: &[PlannedWrite],
    max_diff_bytes: usize,
    wire: bool,
    base_text: &str,
) -> String {
    let prefix = "\n\nDiff:\n";
    let cost = |text: &str| line_cost(text, wire);
    let escape_overhead = if wire {
        json_string_encoded_len(base_text).saturating_sub(base_text.len())
    } else {
        0
    };
    let wire_slack = if wire {
        MCP_DIFF_RECEIPT_SLACK_BYTES
    } else {
        0
    };
    let body_budget = max_diff_bytes
        .saturating_sub(escape_overhead + wire_slack)
        .saturating_sub(cost(prefix));
    if body_budget < 64 {
        return String::new();
    }
    let active_count = plans.iter().filter(|p| !p.is_no_op).count();
    if active_count == 0 {
        return String::new();
    }

    let blocks: Vec<FileDiff<'_>> = if active_count >= 4 {
        plans.par_iter().filter_map(build_plan_diff_block).collect()
    } else {
        plans.iter().filter_map(build_plan_diff_block).collect()
    };

    if blocks.is_empty() {
        return String::new();
    }
    let total: usize = blocks.iter().map(FileDiff::changed_lines).sum();
    let full_size: usize = blocks.iter().map(|block| block.size(cost)).sum::<usize>()
        + cost("\n\n") * blocks.len().saturating_sub(1);
    let preview = full_size > body_budget;
    let notice = format!("[Diff preview: showing {total} of {total} changed lines; 0 omitted]\n");
    let mut budget = body_budget.saturating_sub(if preview { cost(&notice) } else { 0 });
    let separator = cost("\n\n");
    budget = budget.saturating_sub(separator * blocks.len().saturating_sub(1));
    let sizes: Vec<_> = blocks.iter().map(|block| block.size(cost)).collect();
    let budgets = compute_water_fill_budgets(&sizes, budget);
    let mut rendered = Vec::new();
    let mut shown = 0;
    for (block, limit) in blocks.iter().zip(budgets) {
        let (part, lines) = block.render(limit, wire);
        shown += lines;
        if !part.is_empty() {
            rendered.push(part);
        }
    }
    let mut result = prefix.to_owned();
    if preview {
        let omitted = total.saturating_sub(shown);
        let notice = format!(
            "[Diff preview: showing {shown} of {total} changed lines; {omitted} omitted]\n"
        );
        result.push_str(&notice);
    }
    result.push_str(&rendered.join("\n\n"));
    result
}
