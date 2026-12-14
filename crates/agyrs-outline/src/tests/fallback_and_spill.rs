//! Tests for `read_slices` `skeleton_fallback`, fair multi-symbol budgeting, and spill output.

use super::{TempWorkspace, block_on};
use crate::{parse_read_slices_from_json, run_quick_outline, run_read_slices};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
#[path = "../../../../tests/spill_env.rs"]
mod spill_env;
use serde_json::{Value, json};
use std::path::PathBuf;

struct SpillFileGuard(Option<PathBuf>);

fn set_ro_for_cleanup(path: &std::path::Path, ro: bool) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(ro);
        let _ = std::fs::set_permissions(path, perms);
    }
}

impl Drop for SpillFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            set_ro_for_cleanup(&path, false);
            let _ = std::fs::remove_file(path);
        }
    }
}

fn extract_spill_path(text: &str) -> Option<PathBuf> {
    let prefix = "[full output spilled (";
    let start = text.find(prefix)?;
    let rest = &text[start + prefix.len()..];
    let after_meta = rest.split_once("): ")?.1;
    let raw_path = after_meta.split_once(" — read_slices by line range]")?.0;
    Some(PathBuf::from(raw_path.trim()))
}

#[test]
fn read_slices_parses_skeleton_fallback_strictly() {
    let default_req = parse_read_slices_from_json(&json!({
        "slices": [{ "path": "lib.rs" }]
    }))
    .expect("default request should parse");
    assert!(!default_req.skeleton_fallback);

    let enabled_req = parse_read_slices_from_json(&json!({
        "slices": [{ "path": "lib.rs" }],
        "skeleton_fallback": true
    }))
    .expect("explicit true should parse");
    assert!(enabled_req.skeleton_fallback);

    let bad = parse_read_slices_from_json(&json!({
        "slices": [{ "path": "lib.rs" }],
        "skeleton_fallback": "yes"
    }))
    .expect_err("non-boolean skeleton_fallback must fail");
    assert!(bad.is_error);
}

#[test]
fn read_slices_multi_symbol_same_file_fair_budget_prevents_starvation() {
    let ws = TempWorkspace::new("fair-adjacent-symbols");
    let mut src = String::from("pub fn oversized_alpha(alpha: i32) -> usize {\n");
    for i in 1..=60 {
        src.push_str(&format!("    let work_step_{i} = alpha as usize + {i};\n"));
    }
    src.push_str("    work_step_60\n}\n");
    src.push_str("pub fn compact_beta() -> usize { 77 }\n");
    ws.write("lib.rs", &src);

    let out = block_on(run_read_slices(
        json!({
            "slices": [{ "path": "lib.rs", "symbols": ["oversized_alpha", "compact_beta"] }],
            "max_chars": 360
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.chars().count() <= 360, "{}", out.text);
    assert!(
        out.text.contains("compact_beta() -> usize { 77 }"),
        "later short symbol was starved:\n{}",
        out.text
    );
    assert!(out.text.contains("oversized_alpha"), "{}", out.text);
}

#[test]
fn read_slices_skeleton_fallback_replaces_oversized_symbol_and_keeps_full_small_symbol() {
    let ws = TempWorkspace::new("skeleton-fallback");
    let mut src = String::from("pub fn oversized_alpha(alpha: i32, beta: &str) -> usize {\n");
    for i in 1..=60 {
        src.push_str(&format!("    let work_step_{i} = alpha as usize + {i};\n"));
    }
    src.push_str("    work_step_60 + beta.len()\n}\n");
    src.push_str("pub fn compact_beta() -> usize { 77 }\n");
    ws.write("lib.rs", &src);

    let resume_slice = json!({"path":"lib.rs", "expected_rev":agyrs_core::rev::content_rev(&src),
        "start_line":1, "end_line":63});
    let resume_hint = format!("[resume slice: {resume_slice}]");
    // 1. Single oversized symbol under tight budget degrades to compact AST signature + resume slice.
    let single = block_on(run_read_slices(
        json!({
            "slices": [{ "path": "lib.rs", "symbol": "oversized_alpha" }],
            "max_chars": 320,
            "skeleton_fallback": true
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!single.is_error, "{}", single.text);
    assert!(single.text.chars().count() <= 320, "{}", single.text);
    assert!(
        single.text.contains("oversized_alpha") && single.text.contains("beta: &str"),
        "expected AST signature in skeleton fallback:\n{}",
        single.text
    );
    assert!(
        single.text.contains(&resume_hint),
        "expected JSON resume hint in skeleton fallback:\n{}",
        single.text
    );
    assert!(
        !single.text.contains("work_step_40"),
        "oversized body should not be dumped verbatim:\n{}",
        single.text
    );

    // 2. Multi-symbol in same file: oversized symbol falls back to skeleton while short symbol stays full.
    let multi = block_on(run_read_slices(
        json!({
            "slices": [{ "path": "lib.rs", "symbols": ["oversized_alpha", "compact_beta"] }],
            "max_chars": 420,
            "skeleton_fallback": true
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!multi.is_error, "{}", multi.text);
    assert!(multi.text.chars().count() <= 420, "{}", multi.text);
    assert!(
        multi.text.contains("compact_beta() -> usize { 77 }"),
        "small symbol must remain complete:\n{}",
        multi.text
    );
    assert!(
        multi.text.contains(&resume_hint),
        "oversized symbol must carry JSON skeleton resume hint:\n{}",
        multi.text
    );
    assert!(!multi.text.contains("work_step_40"), "{}", multi.text);

    // 3. Ample budget keeps raw lines with no skeleton fallback.
    let ample = block_on(run_read_slices(
        json!({
            "slices": [{ "path": "lib.rs", "symbol": "oversized_alpha" }],
            "max_chars": 10_000,
            "skeleton_fallback": true
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!ample.is_error, "{}", ample.text);
    assert!(ample.text.contains("work_step_40"), "{}", ample.text);
    assert!(!ample.text.contains("[resume slice:"), "{}", ample.text);
}

#[test]
fn read_slices_skeleton_fallback_preserves_explicit_encoding_and_replayability() {
    let ws = TempWorkspace::new("skeleton-fallback-encoding");
    let mut src = String::from("pub fn oversized_alpha(alpha: i32, beta: &str) -> usize {\n");
    for i in 1..=60 {
        src.push_str(&format!(
            "    let work_step_{i} = alpha as usize + {i}; // 中文注释_{i}\n"
        ));
    }
    src.push_str("    work_step_60 + beta.len()\n}\n");
    src.push_str("pub fn compact_beta() -> usize { 77 }\n");

    for (rel, detected, enc_label) in [
        ("gb.rs", DetectedEncoding::Gb18030, "gb18030"),
        ("utf16le.rs", DetectedEncoding::Utf16Le, "utf-16le"),
    ] {
        ws.write_bytes(rel, &encode_text_buffer(&src, detected, false));

        let out = block_on(run_read_slices(
            json!({
                "slices": [{ "path": rel, "symbol": "oversized_alpha" }],
                "encoding": enc_label,
                "max_chars": 500,
                "skeleton_fallback": true
            }),
            &ws.dir,
            ToolRuntimeConfig::default(),
        ));
        assert!(!out.is_error, "{enc_label}: {}", out.text);
        assert!(out.text.chars().count() <= 500, "{enc_label}: {}", out.text);
        assert!(
            out.text.contains("oversized_alpha")
                && out.text.contains("beta: &str")
                && !out.text.contains("work_step_40"),
            "{enc_label}: expected skeleton signature without full body:\n{}",
            out.text
        );
        assert!(
            !out.text.contains("start_line=1") && !out.text.contains("[resume slice:"),
            "{enc_label}: must emit [resume request: ...] instead of legacy/utf-8 hint:\n{}",
            out.text
        );

        let (_, hint) = out
            .text
            .split_once("[resume request: ")
            .unwrap_or_else(|| panic!("{enc_label}: missing [resume request: in:\n{}", out.text));
        let request: Value = serde_json::from_str(
            hint.trim_end()
                .strip_suffix(']')
                .expect("closing bracket on resume request"),
        )
        .expect("valid resume request JSON");
        assert_eq!(request["encoding"], enc_label, "{request}");
        assert_eq!(request["slices"][0]["start_line"], 1, "{request}");
        assert_eq!(request["slices"][0]["end_line"], 63, "{request}");
        assert!(
            std::path::Path::new(request["slices"][0]["path"].as_str().expect("abs path"))
                .is_absolute(),
            "{request}"
        );

        let replayed = block_on(run_read_slices(
            request,
            &ws.dir,
            ToolRuntimeConfig::default(),
        ));
        assert!(!replayed.is_error, "{enc_label}: {}", replayed.text);
        assert!(
            replayed.text.contains("work_step_40") && replayed.text.contains("中文注释_40"),
            "{enc_label}: replayed resume request lost decoded text:\n{}",
            replayed.text
        );
    }

    // Ultra-tight budget: full [resume request: {...}] cannot fit, so skeleton_fallback must
    // degrade to compact_encoded_hint while still preserving the explicit encoding.
    let tight = block_on(run_read_slices(
        json!({
            "slices": [{ "path": "gb.rs", "symbol": "oversized_alpha" }],
            "encoding": "gb18030",
            "max_chars": 110,
            "skeleton_fallback": true
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!tight.is_error, "{}", tight.text);
    assert!(tight.text.chars().count() <= 110, "{}", tight.text);
    assert!(
        tight
            .text
            .contains("[slices[0]: L1-L63; top-level encoding=gb18030]")
            && !tight.text.contains("[resume request:"),
        "expected compact_encoded_hint fallback under ultra-tight budget:\n{}",
        tight.text
    );
}

#[test]
fn read_slices_spills_truncated_output_with_full_content() {
    let ws = TempWorkspace::new("slices-spill");
    let content: String = (1..=80)
        .map(|i| format!("// line_{i:03} padding \"C:\\path\\item\" for slice spill check\n"))
        .collect();
    ws.write("big.rs", &content);

    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 900,
        spill_enabled: true,
        spill_max_chars: 32_000,
        ..ToolRuntimeConfig::default()
    };
    let tiny = block_on(run_read_slices(
        json!({"slices":[{"path":"big.rs"}], "max_chars": 140}),
        &ws.dir,
        cfg,
    ));
    if !tiny.text.contains("line_001") {
        assert_eq!(
            tiny.structured_content.unwrap()["cursor"]["arguments"]["slices"][0]["start_line"],
            1
        );
    }
    let out = block_on(run_read_slices(
        json!({ "slices": [{ "path": "big.rs" }], "max_chars": 650 }),
        &ws.dir,
        cfg,
    ));
    let out = agyrs_core::budget::clamp_tool_output_to_wire_bytes(out, cfg.inline_max_bytes);
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.chars().count() <= 650 && out.text.contains("[resume slice:"),
        "{}",
        out.text
    );
    assert!(
        out.text.len() <= cfg.inline_max_bytes,
        "inline {} > {}",
        out.text.len(),
        cfg.inline_max_bytes
    );

    if spill_env::available() {
        assert!(out.text.contains("[full output spilled ("), "{}", out.text);
        let spilled_path = extract_spill_path(&out.text).expect("spill path");
        let _cleanup = SpillFileGuard(Some(spilled_path.clone()));
        let meta = std::fs::metadata(&spilled_path).expect("spill meta");
        assert!(meta.permissions().readonly(), "spill file must be readonly");
        let full = std::fs::read_to_string(&spilled_path).expect("read spill");
        assert!(
            full.contains("1:// line_001") && full.contains("80:// line_080"),
            "{full}"
        );
    }
}

#[test]
fn quick_outline_spills_when_truncated_or_signature_degraded() {
    let ws = TempWorkspace::new("outline-spill");
    let mut mod_rs = String::new();
    for i in 0..30 {
        mod_rs.push_str(&format!(
            "/// Documentation comment for item {i}\npub struct Item{i:02} {{ pub id: usize, pub label: String }}\npub fn process_item_{i:02}(input: &str, count: usize) -> Result<usize, String> {{ Ok(input.len() + count) }}\n"
        ));
    }
    ws.write("src/mod.rs", &mod_rs);
    for i in 0..35 {
        ws.write(
            &format!("pkg/file_{i:02}.rs"),
            &format!("pub fn exported_fn_{i:02}() {{}}\n"),
        );
    }

    let cfg = ToolRuntimeConfig {
        inline_max_bytes: 900,
        spill_enabled: true,
        spill_max_chars: 64_000,
        ..ToolRuntimeConfig::default()
    };

    let file_out = block_on(run_quick_outline(
        json!({ "paths": ["src/mod.rs"] }),
        &ws.dir,
        cfg,
    ));
    let file_out =
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(file_out, cfg.inline_max_bytes);
    assert!(!file_out.is_error, "{}", file_out.text);
    assert!(
        file_out.text.len() <= cfg.inline_max_bytes,
        "{}",
        file_out.text
    );

    let dir_out = block_on(run_quick_outline(json!({ "paths": ["pkg"] }), &ws.dir, cfg));
    assert!(!dir_out.is_error, "{}", dir_out.text);
    assert!(
        dir_out.text.len() <= cfg.inline_max_bytes,
        "{}",
        dir_out.text
    );

    if spill_env::available() {
        assert!(
            file_out.text.contains("[full output spilled ("),
            "{}",
            file_out.text
        );
        let file_spill = extract_spill_path(&file_out.text).expect("file spill path");
        let _guard_file = SpillFileGuard(Some(file_spill.clone()));
        assert!(
            std::fs::metadata(&file_spill)
                .expect("file spill meta")
                .permissions()
                .readonly()
        );
        let full_file = std::fs::read_to_string(&file_spill).expect("read file spill");
        assert!(full_file.contains("process_item_29"), "{full_file}");

        assert!(
            dir_out.text.contains("[full output spilled ("),
            "{}",
            dir_out.text
        );
        let dir_spill = extract_spill_path(&dir_out.text).expect("dir spill path");
        let _guard_dir = SpillFileGuard(Some(dir_spill.clone()));
        assert!(
            std::fs::metadata(&dir_spill)
                .expect("dir spill meta")
                .permissions()
                .readonly()
        );
        let full_dir = std::fs::read_to_string(&dir_spill).expect("read dir spill");
        assert!(full_dir.contains("file_34.rs"), "{full_dir}");
    }
}
