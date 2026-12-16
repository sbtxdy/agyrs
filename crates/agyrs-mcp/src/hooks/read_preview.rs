//! Optional PostToolUse handler for unbounded Antigravity read_file calls.
//! Use the host's delivered text only, never a second (possibly less restricted) disk read.

use agyrs_core::{lang::is_code_file_for_callers, limits::ANTIGRAVITY_INLINE_MAX_BYTES};
use agyrs_outline::ReadPreview;
use serde_json::{Value, json};
use std::path::Path;

const MAX_PREVIEW_SOURCE_BYTES: usize = 512 * 1024;
const NOTICE_RESERVE: usize = 1024;

pub(super) fn post_tool(raw: &str, limit: usize) -> String {
    let input = raw.trim_start_matches('\u{feff}').trim();
    serde_json::from_str::<Value>(input)
        .ok()
        .and_then(|event| rewrite(&event, limit))
        .map_or_else(
            || "{}".into(),
            |preview| json!({"overwriteResult": preview}).to_string(),
        )
}

fn rewrite(event: &Value, limit: usize) -> Option<String> {
    if event["hookEventName"] != "PostToolUse"
        || event["toolCall"]["name"] != "read_file"
        || super::payload::hook_failed(&event["error"])
    {
        return None;
    }
    let args = event["toolCall"]["args"].as_object()?;
    // Explicit ranges, offsets and unknown future selectors must pass through.
    let path = Path::new(args.get("Path")?.as_str()?);
    if args.len() != 1 || !is_code_file_for_callers(path) {
        return None;
    }
    let result = event["result"].as_str()?;
    if result.len() > MAX_PREVIEW_SOURCE_BYTES || result.contains(['\0', '\u{fffd}']) {
        return None;
    }
    let (header, body) = result.split_once('\n')?;
    let (end, total) = header
        .trim_end_matches('\r')
        .strip_prefix("Showing lines 1-")?
        .split_once(" of ")?;
    let end = end.parse::<usize>().ok()?;
    let total = total.parse::<usize>().ok()?;
    if end > total || end <= limit {
        return None;
    }

    // Keep CRLF, tabs and trailing spaces in the preview verbatim. Parse a
    // separate unnumbered copy for declaration hints, with no host metadata.
    let mut source = String::with_capacity(body.len());
    let mut shown = 0;
    let mut prefix_bytes = 0;
    let mut rows = body.split_inclusive('\n');
    for number in 1..=end {
        let row = rows.next()?;
        let content = row.strip_prefix(&format!("{number}: "))?;
        source.push_str(content);
        if number == shown + 1
            && number <= limit
            && prefix_bytes + row.len() + NOTICE_RESERVE <= ANTIGRAVITY_INLINE_MAX_BYTES
        {
            shown = number;
            prefix_bytes += row.len();
        }
    }
    if shown == 0 {
        return None;
    }
    // agy emits this unnumbered note only at EOF. Preserve it, and decline
    // any other trailer rather than losing a warning from an earlier hook.
    let no_final_newline = match rows.next() {
        None => false,
        Some("(no newline at end of file)") if end == total && rows.next().is_none() => true,
        Some(_) => return None,
    };
    let next = shown + 1;
    let omitted = total - shown;
    let unit = if omitted == 1 { "line" } else { "lines" };
    let mut output = format!(
        "Showing lines 1-{shown} of {total}\n[agyrs preview] {omitted} {unit} omitted. \
         Continue with read_slices by symbol or start_line={next}, or read_file(StartLine={next}).\n"
    );
    let hints = ReadPreview::new(limit, path, source, end).declarations(shown);
    if let [notice] = hints.as_slice()
        && notice.starts_with('[')
        && notice.ends_with(']')
    {
        output.push_str(notice);
        output.push('\n');
    } else if !hints.is_empty() {
        output.push_str(&format!(
            "Omitted declarations sampled from L{next}-{end}\n{}\n",
            hints.join("\n")
        ));
    }
    if no_final_newline {
        output.push_str("(no newline at end of file)\n");
    }
    output.push_str(&body[..prefix_bytes]);
    (output.len() <= ANTIGRAVITY_INLINE_MAX_BYTES).then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> Value {
        json!({
            "hookEventName": "PostToolUse",
            "toolCall":{"name":"read_file","args":{"Path":"C:/sample file.rs"}},
            "result":"Showing lines 1-5 of 3000\n1: // test   \r\n2: \r\n3: pub fn parse() { hidden(); }\r\n4: struct X;\r\n5: // tail\r",
            "error":""
        })
    }

    #[test]
    fn preview_read_file_reports_the_actual_host_range_and_preserves_rows() {
        let raw = post_tool(&event().to_string(), 2);
        let reply: Value = serde_json::from_str(&raw).unwrap();
        let text = reply["overwriteResult"].as_str().unwrap();
        assert!(text.starts_with("Showing lines 1-2 of 3000\n"));
        assert!(text.contains("2998 lines omitted"));
        assert!(text.contains("read_slices") && text.contains("StartLine=3"));
        assert!(text.contains("sampled from L3-5\nL3 parse\nL4 X"));
        assert!(text.ends_with("1: // test   \r\n2: \r\n"));
        assert!(!text.contains("hidden") && !text.contains("tail"));
    }

    #[test]
    fn preview_read_file_ignores_failure_paging_and_unrecognized_payloads() {
        assert_eq!(post_tool("{", 1), "{}");
        assert_eq!(post_tool(&event().to_string(), 5), "{}");
        for (pointer, value) in [
            ("/error", json!("read failed")),
            ("/hookEventName", json!("PreToolUse")),
            ("/toolCall/name", json!("edit_file")),
            ("/toolCall/args/Path", json!("data.json")),
            ("/result", Value::Null),
            ("/result", json!("Showing lines 2-3 of 3\n2: hello\n3: end")),
            ("/result", json!("Showing lines 1-3 of 3\n1: hello\n2: end")),
            ("/result", json!("Showing lines 1-2 of 3\n1: ok\n3: wrong")),
            (
                "/result",
                json!("Showing lines 1-2 of 3\n1: a\n2: b\nwarning"),
            ),
            ("/result", json!("Showing lines 1-2 of 3\n1: a\n2: \u{0}")),
            ("/result", json!("redacted by a prior hook")),
        ] {
            let mut input = event();
            *input.pointer_mut(pointer).unwrap() = value;
            assert_eq!(post_tool(&input.to_string(), 1), "{}", "{input}");
        }
        for key in ["StartLine", "EndLine", "ByteOffset", "newArgument"] {
            let mut input = event();
            input["toolCall"]["args"][key] = json!(1);
            assert_eq!(post_tool(&input.to_string(), 1), "{}");
        }
    }

    #[test]
    fn preview_read_file_preserves_the_host_eof_marker() {
        let mut input = event();
        input["result"] = json!(
            "Showing lines 1-2 of 2\n1: // first\n2: fn later() {}\n(no newline at end of file)"
        );
        let preview = rewrite(&input, 1).unwrap();
        assert!(preview.contains("1-1 of 2") && preview.contains("L2 later"));
        assert!(preview.contains("1 line omitted"));
        assert!(preview.contains("(no newline at end of file)"));
        input["result"] =
            json!("Showing lines 1-2 of 3\n1: // first\n2: // more\n(no newline at end of file)");
        assert!(rewrite(&input, 1).is_none());
    }

    #[test]
    fn preview_read_file_reduces_oversized_rows_at_whole_line_boundaries() {
        let mut input = event();
        input["result"] = json!(format!(
            "Showing lines 1-3 of 3\n1: // 😀\n2: // {}\n3: fn last() {{}}",
            "x".repeat(10_001)
        ));
        let preview = rewrite(&input, 2).expect("shorter preview");
        assert!(preview.len() <= ANTIGRAVITY_INLINE_MAX_BYTES);
        assert!(preview.contains("1-1 of 3") && preview.contains("2 lines omitted"));
        assert!(preview.contains("1: // 😀") && preview.contains("L3 last"));
    }
}
