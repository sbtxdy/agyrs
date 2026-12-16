use super::{TempWorkspace, block_on};
use crate::{parse_read_slices_from_json, run_read_slices};
use agyrs_core::{ToolOutput, ToolRuntimeConfig, continuation, rev::content_rev, spill};
use serde_json::{Value, json};

fn read(ws: &TempWorkspace, args: Value) -> ToolOutput {
    block_on(run_read_slices(args, &ws.dir, ToolRuntimeConfig::default()))
}

#[test]
fn preview_only_accepts_a_single_plain_path() {
    for invalid in [
        json!({"slices":[{"path":"a"}],"preview_lines":0}),
        json!({"slices":[{"path":"a"}],"preview_lines":-1}),
        json!({"slices":[{"path":"a"}],"preview_lines":"5"}),
        json!({"slices":[{"path":"a"},{"path":"b"}],"preview_lines":1}),
        json!({"slices":[{"path":"a","symbol":"one"}],"preview_lines":1}),
        json!({"slices":[{"path":"a","start_line":2}],"preview_lines":1}),
        json!({"slices":[{"path":"a","line":4}],"preview_lines":1}),
        json!({"slices":[{"path":"a","since_rev":"0123456789ab"}],"preview_lines":1}),
        json!({"slices":[{"path":"a"}],"since_rev":"0123456789ab","preview_lines":1}),
    ] {
        let err = parse_read_slices_from_json(&invalid).unwrap_err();
        assert!(err.text.contains("preview_lines"), "{err:?}");
    }
}

#[test]
fn preview_reports_omitted_declarations_without_marking_them_as_read() {
    let ws = TempWorkspace::new("preview-range");
    let path = "with space.rs";
    let source = format!(
        "{}pub fn parse_config() {{ keep_private(); }}\nstruct Service;\nimpl Service {{\n    fn start(&self) {{}}\n}}\n{}",
        "// ordinary line\n".repeat(150),
        "// later\n".repeat(2845)
    );
    ws.write(path, &source.replace('\n', "\r\n"));
    let args = json!({
        "slices":[{"path":path, "expected_rev":content_rev(&source)}],
        "session_id":"preview", "encoding":"utf-8", "preview_lines":150,
    });
    let result = block_on(run_read_slices(
        args,
        &ws.dir,
        ToolRuntimeConfig {
            spill_enabled: true,
            ..Default::default()
        },
    ));
    let text = &result.text;
    assert!(
        !result.is_error && text.contains("showing L1-150 of 3000, 2850 lines omitted"),
        "{text}"
    );
    assert!(text.contains("150:// ordinary line") && !text.contains("keep_private"));
    for expected in [
        "L151 parse_config",
        "L152 Service",
        "L154 start",
        "read_slices",
    ] {
        assert!(text.contains(expected), "{expected} absent from {text}");
    }
    assert!(!text.contains("full output spilled"));
    let data = result.structured_content.unwrap();
    assert_eq!(data["complete"], false);
    assert_eq!(data["remaining"], 2850);
    assert_eq!(data["cursor"]["tool"], "read_slices");
    let replay = data["cursor"]["arguments"].clone();
    assert!(replay.get("preview_lines").is_none());
    assert_eq!(replay["slices"][0]["start_line"], 151);
    assert_eq!(replay["slices"][0]["end_line"], 3000);
    assert_eq!(replay["slices"][0]["expected_rev"], content_rev(&source));
    assert_eq!(replay["encoding"], "utf-8");
    assert_eq!(replay["session_id"], "preview");

    let check = |line| {
        read(
            &ws,
            json!({
                "slices":[{"path":path,"start_line":line,"end_line":line}],
                "session_id":"preview","dedup":true
            }),
        )
    };
    assert!(check(150).text.contains("Unchanged"));
    assert!(check(151).text.contains("keep_private"));
    assert!(
        read(&ws, replay.clone())
            .text
            .contains("151:pub fn parse_config()")
    );
    ws.write(path, "changed\n");
    assert!(read(&ws, replay).text.contains("stale cursor"));
}

#[test]
fn preview_is_opt_in_and_keeps_complete_small_reads_unchanged() {
    let ws = TempWorkspace::new("preview-small");
    for source in ["", "alpha", "alpha\nbeta\n"] {
        ws.write("input.txt", source);
        let plain = read(&ws, json!({"slices":[{"path":"input.txt"}]}));
        let short = read(
            &ws,
            json!({"slices":[{"path":"input.txt"}],"preview_lines":2}),
        );
        assert_eq!(plain, short);
        assert_eq!(short.structured_content.unwrap()["complete"], true);
    }
    let result = read(
        &ws,
        json!({"slices":[{"path":"input.txt"}],"preview_lines":1}),
    );
    assert!(!result.text.contains("beta"));
    assert!(result.text.contains("1 line omitted") && result.text.contains("start_line=2"));
    let replay = result.structured_content.unwrap()["cursor"]["arguments"].clone();
    assert!(read(&ws, replay).text.contains("2:beta"));
}

#[test]
fn preview_samples_streamed_sources_without_claiming_full_index_coverage() {
    let ws = TempWorkspace::new("preview-stream");
    let source = format!(
        "fn head() {{}}\nfn nearby() {{}}\n{}fn beyond_sample() {{}}\n",
        "// data\n".repeat(70_000)
    );
    ws.write("large.rs", &source);
    let result = read(
        &ws,
        json!({"slices":[{"path":"large.rs"}],"preview_lines":1}),
    );
    let text = &result.text;
    assert!(
        text.contains("L1-1 of 70003, 70002 lines omitted"),
        "{text}"
    );
    assert!(
        text.contains("L2 nearby") && text.contains("sampled through L"),
        "{text}"
    );
    assert!(!text.contains("beyond_sample") && !text.contains("sampled through L70003"));
    assert_eq!(result.structured_content.unwrap()["remaining"], 70_002);
}

#[test]
fn preview_keeps_declaration_hints_when_the_requested_line_count_is_too_large() {
    let ws = TempWorkspace::new("preview-names");
    ws.write(
        "main.py",
        &format!(
            "{}class C:\n    def hidden(self): pass\n",
            "# normal row\n".repeat(300)
        ),
    );
    let result = read(
        &ws,
        json!({
            "slices":[{"path":"main.py"}], "preview_lines":150, "max_chars":320
        }),
    );
    assert!(result.text.chars().count() <= 320, "{}", result.text);
    assert!(result.text.contains("L301 C"), "{}", result.text);
    assert!(!result.text.contains("class C:"));
    assert!(
        result.structured_content.unwrap()["remaining"]
            .as_u64()
            .unwrap()
            > 152
    );
}

#[test]
fn preview_explicitly_marks_partial_first_lines_even_when_no_later_lines_exist() {
    let ws = TempWorkspace::new("preview-first-line");
    let line = "🧭行".repeat(6_000);
    for tail in ["", "\nlast"] {
        ws.write("tiny.txt", &format!("{line}{tail}"));
        for budget in [64, 320, 4096] {
            let result = read(
                &ws,
                json!({"slices":[{"path":"tiny.txt"}],"preview_lines":1,"max_chars":budget}),
            );
            let text = &result.text;
            assert!(
                !result.is_error && text.chars().count() <= budget,
                "{result:?}"
            );
            let label = if tail.is_empty() {
                "[partial L1/1]"
            } else {
                "[partial L1/2, 1 omitted]"
            };
            assert!(
                text.starts_with(label) && !text.contains("0 omitted"),
                "{text}"
            );
            let data = result.structured_content.unwrap();
            assert_eq!(data["complete"], false);
            let slice = &data["cursor"]["arguments"]["slices"][0];
            assert_eq!(slice["start_line"], 1);
            let offset = slice["start_char"].as_u64().unwrap() as usize;
            let prefix = line.chars().take(offset).collect::<String>();
            assert!(!prefix.is_empty() && text.contains(&format!("1:{prefix}\n")));
        }
    }
}

#[test]
fn tiny_preview_keeps_whole_rows_that_fit_and_rejects_unmarked_fragments() {
    let ws = TempWorkspace::new("preview-tight");
    let mut args = json!({"slices":[{"path":"tiny.txt"}],"preview_lines":2,"max_chars":16});
    for source in ["", "a", "a\nb"] {
        ws.write("tiny.txt", source);
        let result = read(&ws, args.clone());
        assert!(
            !result.is_error && result.text.chars().count() <= 16,
            "{result:?}"
        );
        assert_eq!(result.structured_content.unwrap()["complete"], true);
        assert!(
            result
                .text
                .starts_with(&format!("[{}L]", source.lines().count()))
        );
        for (i, row) in source.lines().enumerate() {
            assert!(result.text.contains(&format!("\n{}:{row}", i + 1)));
        }
    }
    ws.write("tiny.txt", &"x".repeat(128));
    let tiny_error = read(&ws, args.clone());
    assert!(
        tiny_error.is_error
            && tiny_error.text.len() <= 16
            && tiny_error.structured_content.is_none()
    );
    args["max_chars"] = json!(19);
    let result = read(&ws, args);
    assert!(result.is_error);
    assert_eq!(result.text, "Error: raise budget");
}

#[test]
fn preview_counts_rows_after_wire_refit_and_preserves_unicode_fragment_cursors() {
    let ws = TempWorkspace::new("preview-wire");
    let row = "行🧭\t\"\\";
    for source in [
        format!("{row}\n").repeat(200),
        format!("{}\nlast", row.repeat(500)),
    ] {
        ws.write("入力.txt", &source);
        let args = json!({"slices":[{"path":"入力.txt"}],"preview_lines":150});
        let result = block_on(run_read_slices(
            args,
            &ws.dir,
            ToolRuntimeConfig::with_inline_max_bytes(1024),
        ));
        assert!(!result.is_error, "{result:?}");
        let data = result.structured_content.unwrap();
        assert!(!spill::exceeds_wire_budget(
            &result.text,
            1024 - continuation::overhead(&data)
        ));
        let replay = data["cursor"]["arguments"].clone();
        let slice = &replay["slices"][0];
        let first = slice["start_line"].as_u64().unwrap();
        if let Some(offset) = slice.get("start_char") {
            assert_eq!(first, 1);
            assert!(result.text.contains("partial L1/2, 1 omitted"));
            let prefix: String = source
                .chars()
                .take(offset.as_u64().unwrap() as usize)
                .collect();
            assert!(!prefix.is_empty() && result.text.contains(&prefix));
            assert_eq!(data["remaining"], 2);
        } else {
            assert!(first > 1 && first < 151);
            assert!(result.text.contains(&format!("L1-{} of 200", first - 1)));
            assert!(
                result
                    .text
                    .contains(&format!("{} lines omitted", 201 - first))
            );
            assert!(result.text.contains(&format!("\n{}:{row}", first - 1)));
            assert!(!result.text.contains(&format!("\n{first}:{row}")));
            assert_eq!(data["remaining"], 201 - first);
        }
        let rest = read(&ws, replay);
        assert!(!rest.is_error && rest.text.contains(&format!("{first}:")));
    }
}
