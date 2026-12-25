use super::{ReadSlicesRequest, TreeSitterAstAnalyzer, coverage, decode};
use agyrs_core::budget::{
    MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES, slice_prefix_for_json_budget, slice_safe_chars,
};
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, resolve_checked_path, to_display_rel_path,
};
use agyrs_core::{AstAnalyzer, OutlineSymbol, ToolOutput, continuation, rev::content_rev};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const FILE_CAP: usize = 512 * 1024;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ITEMS: usize = 128;
const TTL: Duration = Duration::from_secs(30 * 60);

struct Snapshot {
    session: String,
    path: PathBuf,
    rev: String,
    source: Option<Arc<str>>,
    delivery: Option<coverage::Delivery>,
    created: Instant,
}

impl Snapshot {
    fn matches(&self, session: &str, path: &Path, rev: &str) -> bool {
        self.rev == rev && self.path == path && self.session == session
    }
}

static RECENT: Mutex<VecDeque<Snapshot>> = Mutex::new(VecDeque::new());

pub(super) fn delivered(session: &str, path: &Path, rev: &str) -> Vec<(usize, usize)> {
    RECENT
        .lock()
        .iter()
        .find(|entry| entry.matches(session, path, rev) && entry.created.elapsed() <= TTL)
        .and_then(|entry| entry.delivery.as_ref())
        .map(|delivery| delivery.ranges.clone())
        .unwrap_or_default()
}

pub(super) fn remember(
    session: &str,
    path: &Path,
    rev: &str,
    mut source: Option<Arc<str>>,
    mut delivery: Option<coverage::Delivery>,
) {
    if session.is_empty() || (source.is_none() && delivery.is_none()) {
        return;
    }
    let mut history = RECENT.lock();
    history.retain(|entry| {
        if entry.created.elapsed() > TTL {
            return false;
        }
        if entry.matches(session, path, rev) {
            if source.is_none() {
                source.clone_from(&entry.source);
            }
            if let Some(previous) = &entry.delivery {
                if let Some(current) = &mut delivery {
                    current.merge(previous);
                } else {
                    delivery = Some(previous.clone());
                }
            }
            return false;
        }
        true
    });
    if let Some(current) = &mut delivery {
        current.normalize();
    }
    let mut size = history
        .iter()
        .filter_map(|entry| entry.source.as_deref())
        .map(str::len)
        .sum::<usize>()
        + source.as_deref().map_or(0, str::len);
    while size > CACHE_BYTES || history.len() >= CACHE_ITEMS {
        let Some(expired) = history.pop_front() else {
            return;
        };
        size -= expired.source.as_deref().map_or(0, str::len);
    }
    history.push_back(Snapshot {
        session: session.to_owned(),
        path: path.to_owned(),
        rev: rev.to_owned(),
        source,
        delivery,
        created: Instant::now(),
    });
}

pub(super) fn recent(session: &str, root: &Path) -> Vec<coverage::Reading> {
    let canon_root = canonicalize_best_effort(root);
    let history = RECENT.lock();
    let mut readings = Vec::new();
    for entry in history
        .iter()
        .filter(|entry| entry.session == session && entry.created.elapsed() <= TTL)
    {
        if let Some(delivery) = &entry.delivery
            && let Some(path) = agyrs_core::paths::rel_posix_under(&canon_root, &entry.path)
        {
            readings.push(coverage::Reading {
                path,
                rev: entry.rev.clone(),
                source: entry.source.clone(),
                delivery: delivery.clone(),
            });
        }
    }
    readings.sort_by_key(|reading| reading.delivery.observed);
    readings
}

fn baseline(session: &str, path: &Path, rev: &str) -> Result<Arc<str>, String> {
    let mut history = RECENT.lock();
    let Some(index) = history
        .iter()
        .position(|item| item.matches(session, path, rev))
    else {
        return Err(format!(
            "since_rev {rev}: baseline unavailable (missing or evicted). Read the file in this resident session first."
        ));
    };
    if history[index].created.elapsed() > TTL {
        return Err(format!(
            "since_rev {rev}: baseline expired. Read the file again."
        ));
    }
    let source = history[index].source.clone().ok_or_else(|| {
        format!("since_rev {rev}: baseline unavailable for files larger than 512 KiB")
    })?;
    if let Some(entry) = history.remove(index) {
        history.push_back(entry);
    }
    Ok(source)
}

type Functions<'source> = BTreeMap<String, (usize, Vec<&'source str>)>;

fn functions<'source>(path: &Path, text: &'source str) -> Result<Functions<'source>, String> {
    let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(path, text);
    let lines: Vec<_> = text.lines().collect();
    let mut functions = BTreeMap::new();
    let mut stack: Vec<(&OutlineSymbol, String)> =
        symbols.iter().map(|sym| (sym, String::new())).collect();
    let mut bytes = 0usize;
    while let Some((symbol, prefix)) = stack.pop() {
        let name = format!("{prefix}{}", symbol.name);
        bytes = bytes.saturating_add(name.len());
        if bytes > FILE_CAP * 4 || functions.len() > 4096 {
            return Err(
                "since_rev: function diff exceeds analysis budget; request a regular slice".into(),
            );
        }
        if matches!(
            symbol.kind.as_str(),
            "fn" | "func" | "function" | "method" | "def" | "test" | "constructor" | "lambda"
        ) {
            let Some(body) = lines.get(symbol.start_line.saturating_sub(1)..symbol.end_line) else {
                continue;
            };
            bytes = bytes.saturating_add(body.iter().map(|line| line.len() + 1).sum::<usize>());
            if functions
                .insert(name.clone(), (symbol.start_line, body.to_vec()))
                .is_some()
            {
                return Err(format!(
                    "since_rev: ambiguous function {name}; request a regular slice"
                ));
            }
        } else {
            for child in &symbol.children {
                if name.len().saturating_mul(stack.len() + 1) > FILE_CAP * 4 {
                    return Err("since_rev: symbol nesting exceeds analysis budget".into());
                }
                stack.push((child, format!("{name}::")));
            }
        }
    }
    Ok(functions)
}

fn outside_lines<'a>(source: &'a str, functions: &Functions<'_>) -> Vec<(usize, &'a str)> {
    let mut lines: Vec<_> = source.lines().enumerate().collect();
    for (start, body) in functions.values() {
        let start = start.saturating_sub(1);
        lines[start..start + body.len()].fill((usize::MAX, ""));
    }
    lines.retain(|(i, _)| *i != usize::MAX);
    lines
}

fn diff(path: &Path, before: &str, after: &str) -> Result<(String, bool), String> {
    let old = functions(path, before)?;
    let new = functions(path, after)?;
    let names: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    let mut output = String::new();
    let removed = outside_lines(before, &old);
    let added = outside_lines(after, &new);
    let prefix = removed
        .iter()
        .zip(&added)
        .take_while(|(left, right)| left.1 == right.1)
        .count();
    if prefix != removed.len() || prefix != added.len() {
        let suffix = removed[prefix..]
            .iter()
            .rev()
            .zip(added[prefix..].iter().rev())
            .take_while(|(left, right)| left.1 == right.1)
            .count();
        // A gap may span unchanged functions. Keep the original line numbers.
        output.push_str("[partial] changes outside functions (static outline):\n");
        for (sign, lines) in [('-', removed), ('+', added)] {
            for (i, line) in &lines[prefix..lines.len() - suffix] {
                let _ = writeln!(output, "L{} {sign}{line}", i + 1);
            }
        }
    }
    let complete = output.is_empty();
    for name in names {
        let (before, removed) = old
            .get(name)
            .map_or((0, &[][..]), |(line, body)| (*line, body.as_slice()));
        let (after, added) = new
            .get(name)
            .map_or((0, &[][..]), |(line, body)| (*line, body.as_slice()));
        if removed == added {
            continue;
        }
        let prefix = removed
            .iter()
            .zip(added)
            .take_while(|(left, right)| left == right)
            .count();
        let suffix = removed[prefix..]
            .iter()
            .rev()
            .zip(added[prefix..].iter().rev())
            .take_while(|(left, right)| left == right)
            .count();
        let removed = &removed[prefix..removed.len() - suffix];
        let added = &added[prefix..added.len() - suffix];
        let _ = writeln!(
            output,
            "@@ -{},{} +{},{} @@ {name}",
            before + prefix,
            removed.len(),
            after + prefix,
            added.len()
        );
        for line in removed {
            let _ = writeln!(output, "-{line}");
        }
        for line in added {
            let _ = writeln!(output, "+{line}");
        }
    }
    if output.is_empty() {
        Ok(("[partial] file changed; no changed function isolated by static outline. Read a regular slice.".into(), false))
    } else {
        Ok((output, complete))
    }
}

pub(super) struct PageBudget {
    pub max_chars: usize,
    pub soft_bytes: usize,
    pub hard_bytes: usize,
}

fn page(
    request: &ReadSlicesRequest,
    scope: super::render::Scope<'_>,
    rev: &str,
    text: &str,
    complete: bool,
    limits: PageBudget,
) -> Result<ToolOutput, String> {
    let slice = &request.slices[0];
    let offset = slice.start_char;
    let start = slice_safe_chars(text, offset).len();
    if start == text.len() {
        return Err("since_rev: start_char outside diff".into());
    }
    let tail = &text[start..];
    let total = tail.chars().count();
    let mut metadata = continuation::end(complete);
    let mut body = slice_safe_chars(tail, limits.max_chars);
    let mut bytes = limits.soft_bytes;
    // Only a complete diff (or its entire remaining tail) gets the larger page.
    if bytes < limits.hard_bytes
        && complete
        && body.len() == tail.len()
        && !agyrs_core::spill::exceeds_wire_budget(
            tail,
            limits
                .hard_bytes
                .saturating_sub(continuation::overhead(&metadata)),
        )
    {
        bytes = limits.hard_bytes;
    }
    loop {
        let budget = bytes.saturating_sub(
            MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + continuation::overhead(&metadata),
        );
        let prefix = slice_prefix_for_json_budget(body, budget);
        if prefix.is_empty() {
            // As for regular slices, allow an oversized cursor to make progress.
            if bytes < limits.hard_bytes {
                bytes = limits.hard_bytes;
                continue;
            }
            return Err("since_rev cursor too large. Raise the inline byte limit.".into());
        }
        if prefix == tail || (prefix == body && metadata["cursor"].is_object()) {
            break;
        }
        body = prefix;
        let count = body.chars().count();
        let args = scope.arguments(json!([{"path":slice.path,"since_rev":request.since_rev,"expected_rev":rev,"start_char":offset+count}]));
        metadata = continuation::page("read_slices", args, (total - count) as u64);
    }
    Ok(ToolOutput {
        text: body.to_owned(),
        is_error: false,
        structured_content: Some(metadata),
    })
}

pub(super) fn compare(
    request: &ReadSlicesRequest,
    root: &Path,
    session: &str,
    since: &str,
    scope: super::render::Scope<'_>,
    budget: PageBudget,
) -> Result<(ToolOutput, PathBuf, String), String> {
    let slice = &request.slices[0];
    let resolved = resolve_checked_path(&slice.path, root)?;
    if has_windows_ntfs_ads(&resolved.to_string_lossy()) {
        return Err("Refusing to read Windows NTFS alternate data stream path".into());
    }
    let path = canonicalize_best_effort(&resolved);
    let old = baseline(session, &path, since)?;
    let file = File::open(&path).map_err(|error| error.to_string())?;
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() || meta.len() > FILE_CAP as u64 {
        return Err("since_rev requires a regular file up to 512 KiB".into());
    }
    let encoding = request
        .encoding
        .as_ref()
        .map_or(RequestedEncoding::Auto, |pair| pair.0);
    let current = decode::read_normalized(file, encoding, String::new, |buffer, chunk| {
        if buffer.len() + chunk.len() > FILE_CAP || chunk.contains('\0') {
            return Err("since_rev requires text up to 512 KiB".into());
        }
        buffer.push_str(chunk);
        Ok(())
    })?;
    let rev = content_rev(&current);
    if slice
        .expected_rev
        .as_ref()
        .is_some_and(|expected| expected != &rev)
    {
        return Err(format!("stale cursor: current rev {rev}. Read again."));
    }
    let display = to_display_rel_path(root, &path);
    let (text, complete) = if old.as_ref() == current {
        (format!("Unchanged {display} rev={rev}"), true)
    } else {
        let (delta, complete) = diff(&path, &old, &current)?;
        (
            format!("Changed {display} rev={rev} [static function diff since {since}]\n{delta}"),
            complete,
        )
    };
    let output = page(request, scope, &rev, &text, complete, budget)?;
    remember(session, &path, &rev, Some(Arc::from(current)), None);
    Ok((output, path, rev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slices::run_read_slices_with_budget;
    use crate::tests::{TempWorkspace, block_on};
    use agyrs_core::{ToolRuntimeConfig, limits::READ_SOFT_BYTES};

    #[test]
    fn since_rev_expands_only_a_complete_tail_and_replays_escaped_text() {
        let ws = TempWorkspace::new("since-adaptive");
        let hard_bytes = 32 * 1024;
        let read = |args| {
            let (output, _) = block_on(run_read_slices_with_budget(
                args,
                &ws.dir,
                ToolRuntimeConfig::with_inline_max_bytes(hard_bytes),
                "since-adaptive".into(),
                Some(READ_SOFT_BYTES),
            ));
            assert!(!output.is_error, "{}", output.text);
            let metadata = output.structured_content.unwrap();
            let size = agyrs_core::budget::json_string_encoded_len(&output.text)
                + MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES
                + continuation::overhead(&metadata);
            (output.text, metadata, size)
        };
        let old = "fn sample() {}\n";
        ws.write("lib.rs", old);
        read(json!({"slices":[{"path":"lib.rs"}]}));
        let updated = format!(
            "fn sample() {{ println!(\"{}\"); }}\n",
            "汉\t".repeat(10_000)
        );
        ws.write("lib.rs", &updated);
        let query = json!({"slices":[{"path":"lib.rs"}],"since_rev":content_rev(old)});
        let (first, meta, size) = read(query.clone());
        assert!(size <= READ_SOFT_BYTES);
        assert_eq!(meta["cursor"]["tool"], "read_slices");
        let next = &meta["cursor"]["arguments"];
        assert_eq!(next["slices"][0]["start_char"], first.chars().count());
        assert_eq!(next["slices"][0]["expected_rev"], content_rev(&updated));
        let (last, meta, size) = read(next.clone());
        assert_eq!(meta["complete"], true);
        assert!(size > READ_SOFT_BYTES && size <= hard_bytes);
        assert!(format!("{first}{last}").ends_with(&format!("+{updated}")));

        let mut limited = next.clone();
        limited["max_chars"] = json!(last.chars().count() - 1);
        let (part, meta, size) = read(limited);
        assert!(size <= READ_SOFT_BYTES);
        assert_eq!(meta["complete"], false);
        let (rest, meta, _) = read(meta["cursor"]["arguments"].clone());
        assert_eq!(meta["complete"], true);
        assert_eq!(format!("{part}{rest}"), last);

        // Changes outside functions are partial even if the static diff fits the hard cap.
        ws.write(
            "lib.rs",
            &format!("const PAD: &str = \"{}\";\n{old}", "a".repeat(26_000)),
        );
        let (_, meta, size) = read(query);
        assert!(size <= READ_SOFT_BYTES);
        assert_eq!(meta["cursor"]["tool"], "read_slices");
        let (_, meta, _) = read(meta["cursor"]["arguments"].clone());
        assert_eq!(meta, continuation::end(false));
    }

    #[test]
    fn since_rev_expired_history_cannot_report_unchanged() {
        let root = Path::new("expired-history-workspace");
        let path = root.join("lib.rs");
        let source = "fn previous() {}";
        let rev = content_rev(source);
        let session = "expired-session";
        remember(session, &path, &rev, Some(Arc::from(source)), None);
        let mut history = RECENT.lock();
        let entry = history
            .iter_mut()
            .find(|item| item.matches(session, &path, &rev))
            .unwrap();
        entry.created = Instant::now() - TTL - Duration::from_secs(1);
        drop(history);
        assert!(baseline(session, &path, &rev).is_err());
    }
}
