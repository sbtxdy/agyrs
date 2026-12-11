//! Parse a single-file unified or count-free (`@@` / `@@ <anchor>`) patch into whole-line edits.
use crate::types::{EditHunk, PatchAnchor, PatchChange};

const NO_NEWLINE: &str = r"\ No newline at end of file";
const MULTI_FILE: &str =
    "patch contains multiple file sections; split them into separate edits[] entries";
const BAD_HEADER: &str = "patch expected @@ -old[,len] +new[,len] @@ or @@ [anchor] header";

enum PatchHeader {
    Counted {
        start: usize,
        old_len: usize,
        new_len: usize,
    },
    CountFree {
        anchor: Option<String>,
        required: bool,
    },
}

fn parse_range(field: &str, sign: char) -> Option<(usize, usize)> {
    let range = field.strip_prefix(sign)?;
    let (start, len) = range.split_once(',').unwrap_or((range, "1"));
    if !start.bytes().all(|b| b.is_ascii_digit()) || !len.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (start, len) = (start.parse().ok()?, len.parse().ok()?);
    (len == 0 || start > 0).then_some((start, len))
}

fn hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    let ranges = line.strip_prefix("@@ ")?.split_once(" @@")?.0;
    let (old, new) = ranges.split_once(' ')?;
    let (start, old_len) = parse_range(old, '-')?;
    let (_, new_len) = parse_range(new, '+')?;
    Some((start, old_len, new_len))
}

fn looks_like_malformed_counted_header(rest: &str) -> bool {
    let trimmed = rest.trim_start();
    let before_close = trimmed.split_once(" @@").map_or(trimmed, |(left, _)| left);
    (trimmed.contains(" @@") && (before_close.starts_with('-') || before_close.starts_with('+')))
        || (before_close.starts_with('-')
            && before_close
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_digit)
            && before_close.contains(" +"))
}

fn parse_header(line: &str) -> Result<PatchHeader, &'static str> {
    if line == "@@" || line == "@@ @@" {
        return Ok(PatchHeader::CountFree {
            anchor: None,
            required: false,
        });
    }
    if let Some(rest) = line.strip_prefix("@@ @@ ") {
        let trimmed = rest.trim();
        return Ok(PatchHeader::CountFree {
            anchor: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            required: false,
        });
    }
    if let Some((start, old_len, new_len)) = hunk_header(line) {
        return Ok(PatchHeader::Counted {
            start,
            old_len,
            new_len,
        });
    }
    if let Some(rest) = line.strip_prefix("@@ ") {
        if looks_like_malformed_counted_header(rest) {
            return Err(BAD_HEADER);
        }
        let trimmed = rest.trim();
        return Ok(PatchHeader::CountFree {
            anchor: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            required: !trimmed.is_empty(),
        });
    }
    Err(BAD_HEADER)
}

fn is_git_extended_header(line: &str) -> bool {
    [
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "index ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn looks_like_diff_file_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path_part = trimmed.split('\t').next().unwrap_or("").trim();
    if path_part.is_empty() {
        return false;
    }
    if path_part == "/dev/null" {
        return true;
    }
    if path_part.starts_with('"') && path_part.ends_with('"') && path_part.len() >= 2 {
        return true;
    }
    if path_part.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    if trimmed.contains('\t') || path_part.contains('/') || path_part.contains('\\') {
        return true;
    }
    path_part.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn starts_multi_file_section<'a, I>(mut lookahead: I) -> bool
where
    I: Iterator<Item = &'a str>,
{
    let Some(old_line) = lookahead.next() else {
        return false;
    };
    let Some(old_rest) = old_line.strip_prefix("--- ") else {
        return false;
    };
    let Some(new_line) = lookahead.next() else {
        return false;
    };
    let Some(new_rest) = new_line.strip_prefix("+++ ") else {
        return false;
    };
    if !looks_like_diff_file_path(old_rest) || !looks_like_diff_file_path(new_rest) {
        return false;
    }
    for line in lookahead {
        if line.is_empty() {
            continue;
        }
        return parse_header(line).is_ok();
    }
    false
}

pub(crate) fn parse_patch(patch: &str) -> Result<Vec<EditHunk>, String> {
    let mut lines = patch.lines().peekable();
    while lines.next_if(|s| s.is_empty()).is_some() {}
    let _ = lines.next_if(|s| s.starts_with("diff --git "));
    while lines.next_if(|s| is_git_extended_header(s)).is_some() {}
    while lines.next_if(|s| s.is_empty()).is_some() {}
    if let Some(old) = lines.next_if(|s| s.starts_with("--- ")) {
        let new = lines
            .next_if(|s| s.starts_with("+++ "))
            .ok_or("patch missing +++ file header")?;
        if [old, new]
            .iter()
            .any(|header| header[4..].trim().split('\t').next() == Some("/dev/null"))
        {
            return Err("use 'create' or 'delete' for whole-file operations".into());
        }
    }
    let mut hunks = Vec::new();
    let (mut old_eof, mut new_eof) = (false, false);
    while let Some(header) = lines.next() {
        if header.is_empty() {
            continue;
        }
        if header.starts_with("--- ") || header.starts_with("diff --git ") {
            return Err(MULTI_FILE.into());
        }
        let mut context_anchors = Vec::new();
        let mut anchors_required = false;
        let bounds = match parse_header(header)? {
            PatchHeader::Counted {
                start,
                old_len,
                new_len,
            } => Some((start, old_len, new_len)),
            PatchHeader::CountFree { anchor, required } => {
                anchors_required = required;
                if let Some(a) = anchor {
                    context_anchors.push(a);
                }
                while let Some(&next) = lines.peek() {
                    if let Ok(PatchHeader::CountFree {
                        anchor: next_anchor,
                        required: next_req,
                    }) = parse_header(next)
                    {
                        lines.next();
                        anchors_required |= next_req;
                        if let Some(a) = next_anchor {
                            context_anchors.push(a);
                        }
                    } else {
                        break;
                    }
                }
                None
            }
        };
        if matches!(bounds, Some((_, 0, _))) {
            return Err("patch needs context or a deleted line to anchor each hunk".into());
        }
        let (mut old, mut new) = (String::new(), String::new());
        let (mut old_count, mut new_count) = (0, 0);
        let mut changes = Vec::new();
        let mut change_start: Option<(usize, usize, usize)> = None;
        loop {
            if let Some((_, old_len, new_len)) = bounds {
                if old_count == old_len && new_count == new_len {
                    break;
                }
            } else {
                // A count-free body terminates only at a hunk or file section boundary.
                let Some(&next) = lines.peek() else { break };
                if next.starts_with("@@") || next.starts_with("diff --git ") {
                    break;
                }
                if starts_multi_file_section(lines.clone()) {
                    return Err(MULTI_FILE.into());
                }
                if next.is_empty() {
                    let mut lookahead = lines.clone();
                    while lookahead.next_if(|s| s.is_empty()).is_some() {}
                    let Some(after) = lookahead.peek().copied() else {
                        break;
                    };
                    if after.starts_with("@@")
                        || after.starts_with("diff --git ")
                        || starts_multi_file_section(lookahead)
                    {
                        break;
                    }
                }
            }
            let line = lines
                .next()
                .ok_or("patch ended before declared hunk line counts")?;
            let (use_old, use_new, content) = match line.as_bytes().first() {
                Some(b' ') => (true, true, &line[1..]),
                Some(b'-') => (true, false, &line[1..]),
                Some(b'+') => (false, true, &line[1..]),
                None => (true, true, ""),
                _ => return Err("patch hunk body or declared line counts are invalid".into()),
            };
            if use_old && use_new {
                if let Some((old_start, new_start, old_line_start)) = change_start.take() {
                    changes.push(PatchChange {
                        old_bytes: old_start..old.len(),
                        new_bytes: new_start..new.len(),
                        old_lines: old_line_start..old_count,
                    });
                }
            } else {
                change_start.get_or_insert((old.len(), new.len(), old_count));
            }
            let at_eof = lines.next_if(|s| *s == NO_NEWLINE).is_some();
            for (include, buf, count, limit, eof) in [
                (
                    use_old,
                    &mut old,
                    &mut old_count,
                    bounds.map(|(_, len, _)| len),
                    &mut old_eof,
                ),
                (
                    use_new,
                    &mut new,
                    &mut new_count,
                    bounds.map(|(_, _, len)| len),
                    &mut new_eof,
                ),
            ] {
                if include {
                    if *eof || Some(*count) == limit {
                        return Err("patch hunk exceeds its declared count or EOF marker".into());
                    }
                    *count += 1;
                    buf.push_str(content);
                    *eof = at_eof;
                    if !at_eof {
                        buf.push('\n');
                    }
                }
            }
        }
        if old.is_empty() {
            return Err("patch has no source text to anchor the hunk".into());
        }
        if let Some((old_start, new_start, old_line_start)) = change_start {
            changes.push(PatchChange {
                old_bytes: old_start..old.len(),
                new_bytes: new_start..new.len(),
                old_lines: old_line_start..old_count,
            });
        }
        hunks.push(EditHunk {
            patch_anchor: Some(PatchAnchor {
                old_start: bounds.map(|(start, _, _)| start),
                context_anchors,
                anchors_required,
                changes,
            }),
            target: old,
            replacement: new,
            ..Default::default()
        });
    }
    if hunks.is_empty() {
        return Err("patch requires at least one unified diff hunk".into());
    }
    Ok(hunks)
}
