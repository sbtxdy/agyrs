//! Unit tests for `quick_outline` tool validation, typed requests, rich modes, and budget packing.

use super::{TempWorkspace, block_on};
use crate::{
    MAX_OUTLINES, OutlineRenderMode, QuickOutlineRequest, parse_quick_outline_from_json,
    run_quick_outline, run_quick_outline_request,
};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::encoding::{DetectedEncoding, RequestedEncoding, encode_text_buffer};
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use serde_json::json;
use std::sync::OnceLock;

#[test]
fn quick_outline_tool_handles_filter_exported_only_utf16_and_validation() {
    let ws = TempWorkspace::new("features");
    ws.write(
        "mod.ts",
        "export function publicAlpha() {}\nfunction secretBeta() {}\nexport class ApiService {\n  public fetchData() {}\n  private internalStep() {}\n}\n",
    );
    let utf16_src = "export function greet中文() {\n  return '🚀';\n}\n";
    let utf16_bytes = encode_text_buffer(utf16_src, DetectedEncoding::Utf16Le, true);
    ws.write_bytes("utf16.ts", &utf16_bytes);
    ws.write("unknown.xyz", "some content\n");

    let cfg = ToolRuntimeConfig::default();

    // exported_only + filter
    let res = block_on(run_quick_outline(
        json!({
            "paths": ["mod.ts"],
            "exported_only": true,
            "filter": "/alpha|fetch/i"
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!res.is_error, "unexpected error: {}", res.text);
    assert!(res.text.contains("publicAlpha"));
    assert!(res.text.contains("fetchData"));
    assert!(!res.text.contains("secretBeta"));
    assert!(!res.text.contains("internalStep"));

    // UTF-16LE BOM auto-detection + unsupported file type
    let res2 = block_on(run_quick_outline(
        json!({ "paths": ["utf16.ts", "unknown.xyz"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!res2.is_error);
    assert!(res2.text.contains("greet中文"));
    assert!(res2.text.contains("unsupported file type '.xyz'"));

    // Corrupted literal detection
    let corrupted = block_on(run_quick_outline(json!({ "paths": true }), &ws.dir, cfg));
    assert!(corrupted.is_error);
    assert!(corrupted.text.contains("serialization corruption"));

    // Next.js bracketed single path string
    ws.write(
        "[id]/page.tsx",
        "export function Page() { return <div/>; }\n",
    );
    let bracket = block_on(run_quick_outline(
        json!({ "paths": "[id]/page.tsx" }),
        &ws.dir,
        cfg,
    ));
    assert!(!bracket.is_error, "unexpected error: {}", bracket.text);
    assert!(bracket.text.contains("Page"));
}

#[test]
fn outline_batch_tip_counts_only_files_losing_symbols_to_the_budget() {
    let ws = TempWorkspace::new("omitted-symbol-tip");
    let paths: Vec<_> = (0..22).map(|i| format!("f{i}.rs")).collect();
    for path in &paths {
        ws.write(path, "pub fn short() {}\n");
    }
    let small = block_on(run_quick_outline(
        json!({"paths": paths}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert_eq!(
        small.text.matches("[fn] short").count(),
        22,
        "{}",
        small.text
    );
    assert!(!small.text.contains("[tip:"));
    let dense = (0..150)
        .map(|i| format!("pub fn many_symbols_{i}() {{}}\n"))
        .collect::<String>();
    for path in &paths[..3] {
        ws.write(path, &dense);
    }
    let mixed = block_on(run_quick_outline(
        json!({"paths": &paths[..10]}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(
        mixed.text.contains("symbols omitted in 3 files"),
        "{}",
        mixed.text
    );
    assert_eq!(
        mixed.text.matches("[fn] short").count(),
        7,
        "{}",
        mixed.text
    );
    let single = block_on(run_quick_outline(
        json!({"paths": [&paths[0]], "max_chars": 1200}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(
        single
            .text
            .contains("symbols omitted in 1 file; use filter"),
        "{}",
        single.text
    );
}

#[test]
fn wire_budget_keeps_the_last_complete_outline_with_an_accurate_omission_count() {
    let ws = TempWorkspace::new("wire-omissions");
    // Quoted headings exercise JSON escaping in addition to newlines and the envelope.
    ws.write(
        "src/many.md",
        &(0..180)
            .map(|n| format!("# \"Heading {n} with \\\\slashes\"\n"))
            .collect::<String>(),
    );
    ws.write("src/main.rs", "fn main() {}\n");
    let cap = 1024;
    let result = block_on(crate::run_quick_outline_with_budget(
        json!({"paths":["src/many.md", "src/main.rs"], "max_chars":cap}),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(cap),
        true,
    ));
    assert!(
        result
            .text
            .contains("symbols omitted in 1 file; use filter"),
        "{}",
        result.text
    );
    assert!(
        result.text.contains("## Outline: src/main.rs") && result.text.contains("[fn] main"),
        "{}",
        result.text
    );
    assert_eq!(
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(result.clone(), cap),
        result
    );
}
#[test]
fn quick_outline_enforces_40_file_budget_and_utf8_emoji_safety() {
    let ws = TempWorkspace::new("budget40");
    let mut paths = Vec::new();
    for file_idx in 0..40 {
        let mut content = String::new();
        for fn_idx in 0..25 {
            content.push_str(&format!(
                "export function fn_{file_idx}_{fn_idx}_测试() {{\n  return '🚀{fn_idx}';\n}}\n"
            ));
        }
        let name = format!("f_{file_idx:02}.ts");
        ws.write(&name, &content);
        paths.push(name);
    }

    let max_bytes = 9_800usize;
    let res = block_on(crate::run_quick_outline_with_budget(
        json!({ "paths": paths }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(max_bytes),
        true,
    ));
    assert!(!res.is_error);
    assert!(
        res.text.len() <= max_bytes,
        "output exceeded byte cap: {} > {max_bytes}",
        res.text.len()
    );
    assert!(
        res.text.contains("symbols omitted in 40 files"),
        "{}",
        res.text
    );
    assert!(res.text.contains("## Outline: f_00.ts"));
    assert!(res.text.contains("## Outline: f_39.ts"));
    assert_eq!(
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(res.clone(), max_bytes),
        res
    );

    // Tight byte budget with heavy CJK + 4-byte emoji headers/symbols
    ws.write(
        "emoji_测试🚀.md",
        &(0..100)
            .map(|i| format!("# 处理任务_{i}_🚀🎉\n正文内容\n"))
            .collect::<String>(),
    );
    let tight_cap = 1_200usize;
    let tight = block_on(run_quick_outline(
        json!({ "paths": ["emoji_测试🚀.md"], "max_chars": tight_cap }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(tight_cap),
    ));
    assert!(!tight.is_error);
    assert!(
        tight.text.len() <= tight_cap,
        "tight emoji output exceeded byte cap: {} > {tight_cap}",
        tight.text.len()
    );
    assert!(
        tight.text.contains("... (+"),
        "expected omission footer in:\n{}",
        tight.text
    );
    assert!(tight.text.contains("处理任务_0_🚀🎉"));
}

#[test]
fn quick_outline_signatures_include_docs_without_implementation() {
    let ws = TempWorkspace::new("rich_modes");
    ws.write(
        "service.rs",
        "\
/// Parses incoming request payloads.
/// Validates version headers.
#[inline]
pub fn parse_req<'a>(
    input: &'a str,
    strict: bool,
) -> Option<&'a str> {
    let secret_internal_var = input.trim();
    if strict && secret_internal_var.is_empty() {
        return None;
    }
    Some(secret_internal_var)
}

pub struct Engine {
    pub workers: usize,
}

impl Engine {
    /// Starts background workers.
    pub fn start(&self) -> usize {
        let hidden_start_body = self.workers + 1;
        hidden_start_body
    }
    pub fn stop(&self) {
        let hidden_stop_body = 0;
        let _ = hidden_stop_body;
    }
}
",
    );
    ws.write(
        "worker.py",
        "\
# Handles job execution.
def run_job(job_id: int) -> str:
    \"\"\"Execute a job and return status.\"\"\"
    secret_py_body = f'done:{job_id}'
    return secret_py_body
",
    );

    let cfg = ToolRuntimeConfig::default();

    // 1. Default mode regression check
    let standard = block_on(run_quick_outline(
        json!({ "paths": ["service.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!standard.is_error, "unexpected error: {}", standard.text);
    assert!(standard.text.contains("[fn] parse_req"));
    assert!(!standard.text.contains("/// Parses incoming"));
    assert!(!standard.text.contains("secret_internal_var"));

    // 2. signatures: true includes doc comments + multiline signature (incl. Rust lifetimes)
    //    and Python docstring, WITHOUT leaking implementation bodies
    let sigs = block_on(run_quick_outline(
        json!({ "paths": ["service.rs", "worker.py"], "signatures": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!sigs.is_error, "unexpected error: {}", sigs.text);
    assert!(sigs.text.contains("/// Parses incoming request payloads."));
    assert!(sigs.text.contains("/// Validates version headers."));
    assert!(sigs.text.contains("pub fn parse_req<'a>("));
    assert!(sigs.text.contains(") -> Option<&'a str>"));
    assert!(sigs.text.contains("/// Starts background workers."));
    assert!(sigs.text.contains("pub fn start(&self) -> usize"));
    assert!(sigs.text.contains("# Handles job execution."));
    assert!(sigs.text.contains("def run_job(job_id: int) -> str:"));
    assert!(sigs.text.contains("Execute a job and return status."));
    assert!(!sigs.text.contains("secret_internal_var"));
    assert!(!sigs.text.contains("hidden_start_body"));
    assert!(!sigs.text.contains("hidden_stop_body"));
    assert!(!sigs.text.contains("secret_py_body"));
}

#[test]
fn run_quick_outline_request_executes_typed_request_and_enforces_limits() {
    let ws = TempWorkspace::new("typed_req");
    ws.write(
        "api.rs",
        "/// Greets a user.\npub fn greet(name: &str) -> String {\n    format!(\"hi {name}\")\n}\nfn hidden() {}\n",
    );
    let cfg = ToolRuntimeConfig::default();

    let sig_out = block_on(run_quick_outline_request(
        QuickOutlineRequest {
            paths: vec!["api.rs".to_string()],
            filter: Some("greet".to_string()),
            symbols: None,
            kinds: None,
            exported_only: Some(true),
            mode: Some(OutlineRenderMode::Signatures),
            precedence_note: None,
            encoding: RequestedEncoding::Auto,
            max_chars: Some(4_000),
        },
        &ws.dir,
        cfg,
    ));
    assert!(!sig_out.is_error, "unexpected error: {}", sig_out.text);
    assert!(sig_out.text.contains("/// Greets a user."));
    assert!(sig_out.text.contains("pub fn greet(name: &str) -> String"));
    assert!(!sig_out.text.contains("hidden"));

    let empty_out = block_on(run_quick_outline_request(
        QuickOutlineRequest {
            paths: Vec::new(),
            filter: None,
            symbols: None,
            kinds: None,
            exported_only: None,
            mode: None,
            precedence_note: None,
            encoding: RequestedEncoding::Auto,
            max_chars: None,
        },
        &ws.dir,
        cfg,
    ));
    assert!(empty_out.is_error && empty_out.text.contains("'paths'"));

    let too_many = block_on(run_quick_outline_request(
        QuickOutlineRequest {
            paths: (0..=MAX_OUTLINES).map(|i| format!("f{i}.rs")).collect(),
            filter: None,
            symbols: None,
            kinds: None,
            exported_only: None,
            mode: Some(OutlineRenderMode::Standard),
            precedence_note: None,
            encoding: RequestedEncoding::Auto,
            max_chars: None,
        },
        &ws.dir,
        cfg,
    ));
    assert!(too_many.is_error && too_many.text.contains("max 40"));
}

#[test]
fn parse_quick_outline_from_json_validates_priority_and_unsafe_paths() {
    let parsed = parse_quick_outline_from_json(&json!({
        "paths": [" src/a.rs "],
        "signatures": true,
        "view": "names",
        "exported_only": "true",
        "filter": "  foo  ",
        "max_chars": 2048
    }))
    .expect("valid request");
    assert_eq!(parsed.paths, vec!["src/a.rs"]);
    assert_eq!(parsed.mode, Some(OutlineRenderMode::Signatures));
    assert!(parsed.precedence_note.is_some());
    assert_eq!(parsed.exported_only, Some(true));
    assert_eq!(parsed.filter.as_deref(), Some("foo"));
    assert_eq!(parsed.max_chars, Some(2048));

    let enc_err =
        parse_quick_outline_from_json(&json!({ "paths": ["a.rs"], "encoding": "latin1" }))
            .unwrap_err();
    assert!(enc_err.is_error && enc_err.text.contains("unsupported encoding"));

    let ws = TempWorkspace::new("unsafe_paths");
    let cfg = ToolRuntimeConfig::default();

    let ctrl_err = block_on(run_quick_outline(
        json!({ "paths": ["bad\npath.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(ctrl_err.is_error && ctrl_err.text.contains("control characters"));

    if cfg!(windows) {
        let drive_err = block_on(run_quick_outline(
            json!({ "paths": ["C:rel.rs"] }),
            &ws.dir,
            cfg,
        ));
        assert!(drive_err.is_error && drive_err.text.contains("drive-relative"));

        let dev_err = block_on(run_quick_outline_request(
            QuickOutlineRequest {
                paths: vec!["CON".to_string()],
                filter: None,
                symbols: None,
                kinds: None,
                exported_only: None,
                mode: Some(OutlineRenderMode::Standard),
                precedence_note: None,
                encoding: RequestedEncoding::Auto,
                max_chars: None,
            },
            &ws.dir,
            cfg,
        ));
        assert!(dev_err.is_error && dev_err.text.contains("reserved device"));
    }
}

#[test]
fn quick_outline_rejects_invalid_slash_regex_and_falls_back_for_paths_and_bare_literals() {
    let ws = TempWorkspace::new("filter_regex");
    ws.write(
        "ops.md",
        "# operator[]\n# GET /api/users\n# GET /api/v1.0/users\n# other\n",
    );
    let cfg = ToolRuntimeConfig::default();

    let bad_syntax = block_on(run_quick_outline(
        json!({ "paths": ["ops.md"], "filter": "/foo(/" }),
        &ws.dir,
        cfg,
    ));
    assert!(
        bad_syntax.is_error && bad_syntax.text.contains("invalid regex"),
        "expected error for invalid /foo(/ filter:\n{}",
        bad_syntax.text
    );

    let bad_syntax_flagged = block_on(run_quick_outline(
        json!({ "paths": ["ops.md"], "filter": "/[bad/i" }),
        &ws.dir,
        cfg,
    ));
    assert!(
        bad_syntax_flagged.is_error && bad_syntax_flagged.text.contains("invalid regex"),
        "expected error for invalid /[bad/i filter:\n{}",
        bad_syntax_flagged.text
    );

    let path_literal = block_on(run_quick_outline(
        json!({ "paths": ["ops.md"], "filter": "/api/users" }),
        &ws.dir,
        cfg,
    ));
    assert!(
        !path_literal.is_error,
        "path literal /api/users must fall back to substring:\n{}",
        path_literal.text
    );
    assert!(path_literal.text.contains("GET /api/users"));
    assert!(!path_literal.text.contains("other"));

    let dotted_path_literal = block_on(run_quick_outline(
        json!({ "paths": ["ops.md"], "filter": "/api/v1.0/users" }),
        &ws.dir,
        cfg,
    ));
    assert!(
        !dotted_path_literal.is_error && dotted_path_literal.text.contains("GET /api/v1.0/users"),
        "dotted path literal /api/v1.0/users must match as substring:\n{}",
        dotted_path_literal.text
    );

    let bare_literal = block_on(run_quick_outline(
        json!({ "paths": ["ops.md"], "filter": "operator[]" }),
        &ws.dir,
        cfg,
    ));
    assert!(
        !bare_literal.is_error,
        "bare operator[] must fall back to substring:\n{}",
        bare_literal.text
    );
    assert!(bare_literal.text.contains("operator[]"));
    assert!(!bare_literal.text.contains("other"));
}

#[test]
fn quick_outline_extracts_common_base_dir_for_deep_multi_file_paths() {
    let ws = TempWorkspace::new("common_base_dir");
    let files = [
        (
            "packages/workspace-core/src/handlers/alpha.rs",
            "pub fn alpha_handler(x: i32) -> i32 {\n    x + 1\n}\n",
        ),
        (
            "packages/workspace-core/src/handlers/beta.rs",
            "pub fn beta_handler(y: i32) -> i32 {\n    y * 2\n}\n",
        ),
        (
            "packages/workspace-core/src/services/gamma.rs",
            "pub fn gamma_service(z: i32) -> i32 {\n    z - 1\n}\n",
        ),
    ];
    for (rel, content) in files {
        ws.write(rel, content);
    }

    let cfg = ToolRuntimeConfig::default();
    let multi = block_on(run_quick_outline(
        json!({
            "paths": [
                "packages/workspace-core/src/handlers/alpha.rs",
                "packages/workspace-core/src/handlers/beta.rs",
                "packages/workspace-core/src/services/gamma.rs"
            ]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!multi.is_error, "unexpected error: {}", multi.text);
    assert!(
        multi
            .text
            .starts_with("[Base: \"packages/workspace-core/src\"]\n"),
        "expected [Base: ...] header, got:\n{}",
        multi.text
    );
    assert!(multi.text.contains("## Outline: handlers/alpha.rs ("));
    assert!(multi.text.contains("## Outline: handlers/beta.rs ("));
    assert!(multi.text.contains("## Outline: services/gamma.rs ("));
    assert!(
        !multi
            .text
            .contains("## Outline: packages/workspace-core/src/")
    );

    // Compare against the full-path equivalent built from single-file outlines.
    let mut full_path_sections = Vec::new();
    for (rel, _) in files {
        let single = block_on(run_quick_outline(json!({ "paths": [rel] }), &ws.dir, cfg));
        assert!(!single.is_error, "unexpected single error: {}", single.text);
        assert!(
            !single.text.contains("[Base:"),
            "single-file outline must not emit [Base: ...]:\n{}",
            single.text
        );
        assert!(single.text.contains(&format!("## Outline: {rel} (")));
        full_path_sections.push(single.text);
    }
    let full_path_equivalent = full_path_sections.join("\n\n");
    assert!(
        multi.text.len() < full_path_equivalent.len(),
        "expected compact [Base] output ({} B) to be strictly smaller than full-path output ({} B)",
        multi.text.len(),
        full_path_equivalent.len()
    );

    // Tight byte cap still respects inline_max_bytes after prepending the [Base: ...] header.
    let tight_cap = 160usize;
    let tight = block_on(run_quick_outline(
        json!({
            "paths": [
                "packages/workspace-core/src/handlers/alpha.rs",
                "packages/workspace-core/src/handlers/beta.rs",
                "packages/workspace-core/src/services/gamma.rs"
            ],
            "max_chars": tight_cap
        }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(tight_cap),
    ));
    assert!(!tight.is_error, "unexpected tight error: {}", tight.text);
    assert!(
        tight
            .text
            .starts_with("[Base: \"packages/workspace-core/src\"]\n"),
        "expected [Base: ...] header under tight cap:\n{}",
        tight.text
    );
    assert!(
        tight.text.len() <= tight_cap,
        "output exceeded tight byte cap: {} > {tight_cap}",
        tight.text.len()
    );
}

#[test]
fn quick_outline_reports_exact_line_counts_for_trailing_newlines_and_empty_files() {
    let ws = TempWorkspace::new("line_counts");
    ws.write("lf_trailing.rs", "pub fn a() {}\npub fn b() {}\n");
    ws.write("no_trailing.rs", "pub fn a() {}\npub fn b() {}");
    ws.write("crlf_trailing.rs", "pub fn a() {}\r\npub fn b() {}\r\n");
    ws.write("trailing_blank.rs", "pub fn a() {}\n\n");
    ws.write("empty.rs", "");

    let out = block_on(run_quick_outline(
        json!({
            "paths": [
                "lf_trailing.rs",
                "no_trailing.rs",
                "crlf_trailing.rs",
                "trailing_blank.rs",
                "empty.rs"
            ]
        }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("## Outline: lf_trailing.rs (2 lines)"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("## Outline: no_trailing.rs (2 lines)"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("## Outline: crlf_trailing.rs (2 lines)"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("## Outline: trailing_blank.rs (2 lines)"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("## Outline: empty.rs (0 lines)"),
        "{}",
        out.text
    );
}

#[test]
fn quick_outline_degrades_signatures_and_prioritizes_exported_symbols_under_tight_budget() {
    let ws = TempWorkspace::new("sig_degrade_and_exported");
    let mut mixed_src = String::new();
    for i in 0..14 {
        mixed_src.push_str(&format!(
            "/// Private internal helper {i} with verbose doc line 1.\n/// Verbose doc line 2 explaining step {i}.\nfn private_helper_{i}(\n    arg_a: usize,\n    arg_b: usize,\n) -> usize {{\n    arg_a + arg_b + {i}\n}}\n\n"
        ));
    }
    mixed_src.push_str(
        "/// Crucial public API in the middle of the file.\n/// Must not be dropped by blind positional sampling.\npub fn critical_public_entry(\n    input: &str,\n    strict: bool,\n) -> Result<usize, String> {\n    if strict && input.is_empty() { Err(\"empty\".to_string()) } else { Ok(input.len()) }\n}\n\n",
    );
    for i in 14..24 {
        mixed_src.push_str(&format!(
            "/// Trailing private helper {i}.\nfn private_helper_{i}(x: usize) -> usize {{ x + {i} }}\n"
        ));
    }
    ws.write("api.rs", &mixed_src);
    ws.write(
        "peer.rs",
        &mixed_src.replace("critical_public_entry", "secondary_public_entry"),
    );

    // 1. Moderate cap: verbose doc+multiline signatures exceed cap, so progressive degradation
    //    compacts signatures and preserves ALL symbols across both files without omitting public APIs.
    let mod_cap = 2_800usize;
    let degraded = block_on(run_quick_outline(
        json!({
            "paths": ["api.rs", "peer.rs"],
            "signatures": true,
            "max_chars": mod_cap
        }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(mod_cap),
    ));
    assert!(!degraded.is_error, "unexpected error: {}", degraded.text);
    assert!(degraded.text.len() <= mod_cap);
    assert!(
        degraded
            .text
            .contains("pub fn critical_public_entry(input: &str, strict: bool)"),
        "expected compact public signature preserved in:\n{}",
        degraded.text
    );
    assert!(
        degraded
            .text
            .contains("pub fn secondary_public_entry(input: &str, strict: bool)"),
        "expected peer public signature preserved in:\n{}",
        degraded.text
    );
    assert!(
        !degraded.text.contains("omitted"),
        "expected zero omitted symbols after signature compaction:\n{}",
        degraded.text
    );

    // 2. Very tight cap: even bare outline overflows, so exported APIs are prioritized over privates.
    let tiny_cap = 450usize;
    let prioritized = block_on(run_quick_outline(
        json!({
            "paths": ["api.rs"],
            "signatures": true,
            "max_chars": tiny_cap
        }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(tiny_cap),
    ));
    assert!(
        !prioritized.is_error,
        "unexpected error: {}",
        prioritized.text
    );
    assert!(prioritized.text.len() <= tiny_cap);
    assert!(
        prioritized.text.contains("critical_public_entry"),
        "expected exported symbol preserved over private helpers:\n{}",
        prioritized.text
    );
    assert!(
        prioritized.text.contains("omitted"),
        "expected omission footer under tiny cap:\n{}",
        prioritized.text
    );
}

#[test]
fn quick_outline_auto_decodes_gb18030_and_preserves_chinese_through_workspace_ast_cache() {
    let ws = TempWorkspace::new("gb18030_auto_cache");
    let src = "\
/** 计算订单总金额 */
export function 计算总价(单价: number, 数量: number): number {
  return 单价 * 数量;
}
";
    let gb_bytes = encode_text_buffer(src, DetectedEncoding::Gb18030, false);
    ws.write_bytes("order.ts", &gb_bytes);

    // 1. Direct (uncached) path with default encoding: "auto" decodes GB18030 without U+FFFD
    let uncached = block_on(run_quick_outline(
        json!({ "paths": ["order.ts"] }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!uncached.is_error, "unexpected error: {}", uncached.text);
    assert!(uncached.text.contains("计算总价"), "{}", uncached.text);
    assert!(
        !uncached.text.contains('\u{FFFD}'),
        "garbled output:\n{}",
        uncached.text
    );

    // 2. Cached path via WorkspaceEngine::ast_cache(): both cold miss and warm hit stay clean
    static TEST_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = TEST_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cached_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    let abs_path = ws.dir.join("order.ts");
    let fp = FileFingerprint::from_path(&abs_path).expect("stat gb18030 file");

    let first = block_on(run_quick_outline(
        json!({ "paths": ["order.ts"] }),
        &ws.dir,
        cached_cfg,
    ));
    assert!(!first.is_error, "{}", first.text);
    assert!(first.text.contains("计算总价"), "{}", first.text);
    assert!(!first.text.contains('\u{FFFD}'), "{}", first.text);

    let cached_entry = engine
        .ast_cache()
        .get_outline(&abs_path, fp)
        .expect("expected FileAstCache entry populated after cold miss");
    assert!(cached_entry.source_text.contains("计算总价"));
    assert!(!cached_entry.source_text.contains('\u{FFFD}'));

    // Second call (warm cache hit via alternate relative path + signatures mode)
    let second = block_on(run_quick_outline(
        json!({ "paths": ["./order.ts"], "signatures": true }),
        &ws.dir,
        cached_cfg,
    ));
    assert!(!second.is_error, "{}", second.text);
    assert!(second.text.contains("计算订单总金额"), "{}", second.text);
    assert!(
        second.text.contains("计算总价(单价: number, 数量: number)"),
        "{}",
        second.text
    );
    assert!(!second.text.contains('\u{FFFD}'), "{}", second.text);

    // Explicit gb18030 still works cleanly
    let explicit_gb = block_on(run_quick_outline(
        json!({ "paths": ["order.ts"], "encoding": "gb18030" }),
        &ws.dir,
        cached_cfg,
    ));
    assert!(!explicit_gb.is_error, "{}", explicit_gb.text);
    assert!(
        explicit_gb.text.contains("计算总价"),
        "{}",
        explicit_gb.text
    );
    assert!(
        !explicit_gb.text.contains('\u{FFFD}'),
        "{}",
        explicit_gb.text
    );

    engine.ast_cache().invalidate_path(&abs_path);
}

#[test]
fn quick_outline_symbols_array_selects_exact_matches_and_rejects_filter_mix() {
    let ws = TempWorkspace::new("symbols_exact");
    ws.write(
        "service.rs",
        concat!(
            "pub struct Session;\n",
            "impl Session {\n",
            "    pub fn dispatch(&self) -> usize { 42 }\n",
            "    pub fn dispatch_all(&self) -> usize { 99 }\n",
            "}\n",
            "pub fn helper() -> &'static str { \"ok\" }\n",
            "pub fn helper_extra() -> &'static str { \"skip\" }\n",
        ),
    );
    let cfg = ToolRuntimeConfig::default();

    let out = block_on(run_quick_outline(
        json!({
            "paths": ["service.rs"],
            "symbols": ["Session::dispatch", "helper"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("dispatch"), "{}", out.text);
    assert!(out.text.contains("[fn] helper"), "{}", out.text);
    assert!(
        !out.text.contains("dispatch_all"),
        "exact symbols[] must not pull substring sibling dispatch_all: {}",
        out.text
    );
    assert!(
        !out.text.contains("helper_extra"),
        "exact symbols[] must not pull substring sibling helper_extra: {}",
        out.text
    );

    let mix_err = block_on(run_quick_outline(
        json!({
            "paths": ["service.rs"],
            "filter": "dispatch",
            "symbols": ["helper"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(
        mix_err.is_error
            && mix_err
                .text
                .contains("do not combine 'symbols' with 'filter'"),
        "{}",
        mix_err.text
    );

    let typo_err = parse_quick_outline_from_json(&json!({
        "paths": ["service.rs"],
        "symbol": ["helper"]
    }))
    .unwrap_err();
    assert!(
        typo_err.text.contains("did you mean 'symbols'"),
        "{}",
        typo_err.text
    );
}

#[test]
fn symbols_exact_matches_copied_go_receiver_and_generic_names() {
    let ws = TempWorkspace::new("symbols_go_generic_exact");
    ws.write(
        "server.go",
        "\
package srv

type Server struct{}
type Other struct{}

func (s *Server) Handle() {}
func (s Server) Stop() {}
func (t *Other) Handle() {}

type Cache[K comparable, V any] struct{}

func (c *Cache[K, V]) Get(key K) (V, bool) {
    var zero V
    return zero, false
}
",
    );
    ws.write(
        "lib.rs",
        "\
pub struct Foo<T>(pub T);
impl<T> Foo<T> {
    pub fn bar(&self) {}
    pub fn baz(&self) {}
}
pub struct Other;
impl Other {
    pub fn bar(&self) {}
}
",
    );
    ws.write(
        "foo.hpp",
        "\
template <typename T>
void Foo<T>::bar() {}

template <typename T>
void Foo<T>::other() {}
",
    );
    let cfg = ToolRuntimeConfig::default();

    let go_recv = block_on(run_quick_outline(
        json!({
            "paths": ["server.go"],
            "symbols": ["(s *Server) Handle"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!go_recv.is_error, "{}", go_recv.text);
    assert!(
        go_recv.text.contains("(s *Server) Handle"),
        "expected copied Go receiver name to match:\n{}",
        go_recv.text
    );
    assert!(
        !go_recv.text.contains("Stop") && !go_recv.text.contains("(t *Other) Handle"),
        "unexpected sibling matched:\n{}",
        go_recv.text
    );

    let go_gen = block_on(run_quick_outline(
        json!({
            "paths": ["server.go"],
            "symbols": ["(c *Cache[K, V]) Get"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!go_gen.is_error, "{}", go_gen.text);
    assert!(
        go_gen.text.contains("(c *Cache[K, V]) Get"),
        "expected copied generic Go receiver to match:\n{}",
        go_gen.text
    );
    assert!(!go_gen.text.contains("Handle"), "{}", go_gen.text);

    let rust_gen = block_on(run_quick_outline(
        json!({
            "paths": ["lib.rs"],
            "symbols": ["Foo<T>::bar"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!rust_gen.is_error, "{}", rust_gen.text);
    assert!(
        rust_gen.text.contains("Foo<T>") && rust_gen.text.contains("bar"),
        "expected Rust Foo<T>::bar match:\n{}",
        rust_gen.text
    );
    assert!(
        !rust_gen.text.contains("baz") && !rust_gen.text.contains("Other"),
        "unexpected sibling matched:\n{}",
        rust_gen.text
    );

    let cpp_gen = block_on(run_quick_outline(
        json!({
            "paths": ["foo.hpp"],
            "symbols": ["Foo<T>::bar"]
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!cpp_gen.is_error, "{}", cpp_gen.text);
    assert!(
        cpp_gen.text.contains("Foo<T>::bar"),
        "expected C++ Foo<T>::bar match:\n{}",
        cpp_gen.text
    );
    assert!(!cpp_gen.text.contains("other"), "{}", cpp_gen.text);
}

#[test]
fn render_file_skeleton_supports_signatures_names_and_exported_fallback() {
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::{AstAnalyzer, SkeletonMode};
    use std::path::Path;

    let rust_src = "\
/// Public greeting function.
pub fn greet(name: &str) -> usize {
    name.len()
}

fn internal_helper() -> bool {
    true
}
";
    let syms = super::extract("lib.rs", rust_src);
    let sigs = TreeSitterAstAnalyzer
        .render_file_skeleton(
            Path::new("lib.rs"),
            rust_src,
            &syms,
            true,
            SkeletonMode::Signatures,
        )
        .expect("exported signatures");
    assert!(sigs.contains("greet(name: &str) -> usize"), "{sigs}");
    assert!(!sigs.contains("internal_helper"), "{sigs}");

    let names = TreeSitterAstAnalyzer
        .render_file_skeleton(
            Path::new("lib.rs"),
            rust_src,
            &syms,
            false,
            SkeletonMode::Names,
        )
        .expect("all names");
    assert!(names.contains("fn: greet, internal_helper"), "{names}");

    let private_only = "fn hidden_a() {}\nfn hidden_b() {}\n";
    let private_syms = super::extract("priv.rs", private_only);
    let fallback = TreeSitterAstAnalyzer
        .render_file_skeleton(
            Path::new("priv.rs"),
            private_only,
            &private_syms,
            true,
            SkeletonMode::Names,
        )
        .expect("falls back to non-exported symbols when no exported symbols exist");
    assert!(fallback.contains("hidden_a"), "{fallback}");

    assert!(
        TreeSitterAstAnalyzer
            .render_file_skeleton(
                Path::new("empty.rs"),
                "",
                &[],
                true,
                SkeletonMode::Signatures,
            )
            .is_none()
    );
}
