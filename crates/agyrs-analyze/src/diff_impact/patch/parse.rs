//! Codex patch sections and line coordinates on the unmodified input and final output.
use super::super::diff_parse::{FileDiffStatus, LineRange, ParsedFileDiff};
use std::time::Instant;

const MAX_PATCH_BYTES: usize = 1024 * 1024;
const MAX_PATCH_LINES: usize = 50_000;
const EOF: &str = "*** End of File";

pub(super) struct Section<'a> {
    pub block: usize,
    pub status: FileDiffStatus,
    pub path: &'a str,
    pub destination: Option<&'a str>,
    body: Vec<&'a str>,
}

pub(super) fn parse(patch: &str) -> Result<Vec<Section<'_>>, String> {
    if patch.len() > MAX_PATCH_BYTES || patch.lines().count() > MAX_PATCH_LINES {
        return Err(format!(
            "patch exceeds {MAX_PATCH_BYTES} bytes or {MAX_PATCH_LINES} lines"
        ));
    }
    if patch.contains('\0') {
        return Err("binary patch (NUL)".into());
    }
    let mut lines = patch.trim().lines();
    if lines.next() != Some("*** Begin Patch") || lines.next_back() != Some("*** End Patch") {
        return Err("expected *** Begin Patch ... *** End Patch".into());
    }
    let mut lines = lines.peekable();
    let mut sections = Vec::new();
    let mut block = 1;
    let mut first = 0;
    while let Some(header) = lines.next() {
        if header == "*** End Patch" {
            if sections.len() == first {
                return Err(format!("empty patch P{block}"));
            }
            while lines.next_if(|line| line.trim().is_empty()).is_some() {}
            block += 1;
            if lines.next() != Some("*** Begin Patch") {
                return Err(format!("expected *** Begin Patch for P{block}"));
            }
            first = sections.len();
            continue;
        }
        if sections.len() >= super::super::MAX_DIFF_IMPACT_PATHS {
            return Err(format!(
                "file limit exceeded ({})",
                super::super::MAX_DIFF_IMPACT_PATHS
            ));
        }
        let (status, path, destination) = if let Some(path) = header.strip_prefix("*** Add File: ")
        {
            (FileDiffStatus::Added, path, None)
        } else if let Some(path) = header.strip_prefix("*** Delete File: ") {
            (FileDiffStatus::Deleted, path, None)
        } else if let Some(path) = header.strip_prefix("*** Update File: ") {
            match lines.next_if(|line| line.starts_with("*** Move to: ")) {
                Some(line) => (
                    FileDiffStatus::Renamed,
                    path,
                    line.strip_prefix("*** Move to: "),
                ),
                None => (FileDiffStatus::Modified, path, None),
            }
        } else {
            return Err(format!(
                "invalid file header at section {}",
                sections.len() + 1
            ));
        };
        let mut body = Vec::new();
        while let Some(line) = lines.next_if(|line| !line.starts_with("*** ") || *line == EOF) {
            body.push(line);
        }
        sections.push(Section {
            block,
            status,
            path,
            destination,
            body,
        });
    }
    if sections.len() == first {
        return Err("empty patch".into());
    }
    Ok(sections)
}

fn record(ranges: &mut Vec<LineRange>, line: usize) {
    if let Some(last) = ranges.last_mut()
        && last.end + 1 == line
    {
        last.end = line;
    } else {
        ranges.push(LineRange {
            start: line,
            end: line,
        });
    }
}

fn plain_punctuation(ch: char) -> char {
    match ch {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        _ => ch,
    }
}

// Match the entire sequence at each strictness before relaxing whitespace or punctuation.
fn locate(
    lines: &[&str],
    expected: &[&str],
    from: usize,
    eof: bool,
    deadline: Instant,
) -> Result<usize, String> {
    if from > lines.len() || expected.len() > lines.len() - from {
        return Err(format!("context mismatch after line {from}"));
    }
    let last = lines.len().saturating_sub(expected.len());
    let start = if eof { last.max(from) } else { from };
    let comparisons: [fn(&str, &str) -> bool; 4] = [
        |a, b| a == b,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
        |a, b| {
            a.trim()
                .chars()
                .map(plain_punctuation)
                .eq(b.trim().chars().map(plain_punctuation))
        },
    ];
    for matches in comparisons {
        for (offset, candidate) in lines[start..].windows(expected.len()).enumerate() {
            if offset % 256 == 0 && Instant::now() >= deadline {
                return Err("hunk search timed out".into());
            }
            if candidate.iter().zip(expected).all(|(a, b)| matches(a, b)) {
                return Ok(start + offset);
            }
        }
    }
    Err(format!("context mismatch after line {from}"))
}

struct Replacement<'a> {
    pos: usize,
    block: usize,
    change: &'a [&'a str],
    removed: usize,
}

fn locate_changes<'a>(
    lines: &[&str],
    section: &'a Section<'a>,
    deadline: Instant,
    replacements: &mut Vec<Replacement<'a>>,
    mut context: Option<&mut std::collections::HashMap<usize, usize>>,
) -> Result<(), String> {
    let body = &section.body[..];
    if body.is_empty() {
        return Err("empty Update File".into());
    }
    let mut cursor = 0;
    let mut rest = body;
    let mut hunk = 0;
    while !rest.is_empty() {
        hunk += 1;
        let mut from = cursor;
        while let Some((&header, tail)) = rest.split_first() {
            if header == "@@" {
                rest = tail;
                break;
            }
            let Some(anchor) = header.strip_prefix("@@ ") else {
                break;
            };
            from = locate(lines, &[anchor], from, false, deadline)
                .map_err(|e| format!("hunk {hunk} anchor: {e}"))?
                + 1;
            if let Some(read) = context.as_mut() {
                read.insert(from - 1, section.block);
            }
            rest = tail;
        }
        let end = rest
            .iter()
            .position(|s| s.starts_with("@@"))
            .unwrap_or(rest.len());
        let (mut block, next) = rest.split_at(end);
        rest = next;
        let eof = block.last() == Some(&EOF);
        if eof {
            block = &block[..block.len() - 1];
            if !rest.is_empty() {
                return Err(format!("hunk {hunk}: unexpected input after {EOF}"));
            }
        }
        let mut expected = Vec::new();
        let mut changed = false;
        for &line in block {
            match line.as_bytes().first() {
                Some(b'+') => changed = true,
                Some(b'-' | b' ') => {
                    changed |= line.starts_with('-');
                    expected.push(&line[1..]);
                }
                None => expected.push(""),
                _ => return Err(format!("hunk {hunk}: expected ' ', '+' or '-' prefix")),
            }
        }
        if !changed || end == 0 {
            return Err(format!("hunk {hunk}: missing changes"));
        }
        // Only an explicit anchor advances from beyond the previous cursor.
        // A bare append must not move the next search to EOF.
        let mut pos = if expected.is_empty() {
            let anchored = from > cursor;
            cursor = from;
            if anchored { from } else { lines.len() }
        } else {
            let pos = locate(lines, &expected, from, eof, deadline)
                .map_err(|e| format!("hunk {hunk}: {e}"))?;
            cursor = pos + expected.len();
            pos
        };
        if let Some(read) = context.as_mut() {
            let mut line = pos;
            for value in block {
                if value.starts_with('+') {
                    continue;
                }
                if !value.starts_with('-') {
                    read.insert(line, section.block);
                }
                line += 1;
            }
        }
        // Keep actual context from the file even for a whitespace-tolerant match.
        for change in block.split(|line| line.is_empty() || line.starts_with(' ')) {
            if !change.is_empty() {
                let removed = change.iter().filter(|line| line.starts_with('-')).count();
                replacements.push(Replacement {
                    pos,
                    block: section.block,
                    change,
                    removed,
                });
                pos += removed;
            }
            pos += 1;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Owners {
    pub blocks: Vec<usize>,
    pub old: Vec<(LineRange, usize)>,
    pub new: Vec<(LineRange, usize)>,
    /// A pure deletion occupies the gap before this one-based line in the proposed text.
    pub deleted_before: Vec<(usize, usize)>,
}

fn update(
    source: &str,
    sections: &[Section<'_>],
    diff: &mut ParsedFileDiff,
    owners: &mut Owners,
    deadline: Instant,
) -> Result<String, String> {
    let lines: Vec<_> = source.lines().collect();
    let mut replacements = Vec::new();
    let mut context = (sections.len() > 1).then(std::collections::HashMap::new);
    for section in sections {
        locate_changes(
            &lines,
            section,
            deadline,
            &mut replacements,
            context.as_mut(),
        )
        .map_err(|e| {
            if sections.len() > 1 {
                format!("P{}: {e}", section.block)
            } else {
                e
            }
        })?;
    }
    // Shared context is fine, but deleting another block's anchor is not.
    if let Some(read) = context {
        for edit in &replacements {
            for line in edit.pos..edit.pos + edit.removed {
                if let Some(&other) = read.get(&line)
                    && other != edit.block
                {
                    return Err(format!(
                        "conflict P{}/P{} at base context line {}",
                        edit.block.min(other),
                        edit.block.max(other),
                        line + 1
                    ));
                }
            }
        }
    }
    // Equal positions retain patch order, including multiple EOF insertions.
    replacements.sort_by_key(|edit| edit.pos);
    let mut output = Vec::new();
    let mut cursor = 0;
    let mut previous: Option<(usize, usize)> = None;
    for Replacement {
        pos,
        block,
        change,
        removed,
    } in replacements
    {
        if let Some((last, owner)) = previous
            && (pos < cursor || (pos == last && owner != block))
        {
            return Err(format!(
                "conflict P{}/P{} at base line {}",
                owner.min(block),
                owner.max(block),
                pos + 1
            ));
        }
        previous = Some((pos, block));
        let added = change.len() - removed;
        let start = output.len() + (pos - cursor) + 1;
        if added == 0 {
            owners.deleted_before.push((start, block));
        }
        if sections.len() > 1 {
            if removed > 0 {
                owners.old.push((
                    LineRange {
                        start: pos + 1,
                        end: pos + removed,
                    },
                    block,
                ));
            }
            if added > 0 {
                owners.new.push((
                    LineRange {
                        start,
                        end: start + added - 1,
                    },
                    block,
                ));
            }
        }
        output.extend_from_slice(&lines[cursor..pos]);
        cursor = pos;
        for &line in change {
            if let Some(added) = line.strip_prefix('+') {
                record(&mut diff.new_ranges, output.len() + 1);
                diff.added_lines += 1;
                output.push(added);
            } else {
                record(&mut diff.old_ranges, cursor + 1);
                diff.removed_lines += 1;
                cursor += 1;
            }
        }
    }
    output.extend_from_slice(&lines[cursor..]);
    let ending = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = output.join(ending);
    if !output.is_empty() && (source.is_empty() || source.ends_with('\n')) {
        text.push_str(ending);
    }
    Ok(text)
}

pub(super) fn apply(
    sections: &[Section<'_>],
    owners: &mut Owners,
    source: &str,
    diff: &mut ParsedFileDiff,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let section = &sections[0];
    match section.status {
        FileDiffStatus::Added => {
            let mut text = String::new();
            for line in &section.body {
                let added = line
                    .strip_prefix('+')
                    .ok_or("Add File lines must start with '+'")?;
                text.push_str(added);
                text.push('\n');
            }
            diff.added_lines = section.body.len();
            if diff.added_lines > 0 {
                diff.new_ranges.push(LineRange {
                    start: 1,
                    end: diff.added_lines,
                });
            }
            Ok(Some(text))
        }
        FileDiffStatus::Deleted => {
            if !section.body.is_empty() {
                return Err("unexpected Delete File body".into());
            }
            diff.removed_lines = source.lines().count();
            if diff.removed_lines > 0 {
                diff.old_ranges.push(LineRange {
                    start: 1,
                    end: diff.removed_lines,
                });
            }
            Ok(None)
        }
        FileDiffStatus::Renamed if section.body.is_empty() => Ok(Some(source.to_owned())),
        _ => update(source, sections, diff, owners, deadline).map(Some),
    }
}
