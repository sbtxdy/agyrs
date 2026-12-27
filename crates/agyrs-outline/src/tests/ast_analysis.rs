//! Unit tests for AST syntax checking, noise span extraction, and static import extraction.

use crate::TreeSitterAstAnalyzer;
use agyrs_core::{AstAnalyzer, AstBundleRequest, ImportedModule, NoiseKind, NoiseSpan};
use std::path::Path;

fn assert_span_exact(
    spans: &[NoiseSpan],
    lines: &[&str],
    line: usize,
    kind: NoiseKind,
    expected: &str,
) {
    assert!(
        spans.iter().any(|s| s.line == line
            && s.kind == kind
            && &lines[line - 1][s.start_byte..s.end_byte] == expected),
        "missing {kind:?} span {expected:?} on line {line}: {spans:?}"
    );
}

fn assert_span_covers(spans: &[NoiseSpan], kind: NoiseKind, offset: usize) {
    assert!(
        spans
            .iter()
            .any(|s| s.kind == kind && s.start_byte <= offset && offset < s.end_byte),
        "missing {kind:?} span covering byte {offset}: {spans:?}"
    );
}

fn assert_import(
    imps: &[ImportedModule],
    spec: &str,
    kind: &str,
    reexport: Option<bool>,
    line: Option<usize>,
) {
    assert!(
        imps.iter().any(|m| {
            m.specifier == spec
                && m.kind == kind
                && reexport.is_none_or(|r| m.is_reexport == r)
                && line.is_none_or(|l| m.line == l)
        }),
        "missing import ({spec:?}, {kind:?}, reexport={reexport:?}, line={line:?}) in {imps:?}"
    );
}

#[test]
fn check_syntax_reports_clean_broken_and_unsupported_paths() {
    let analyzer = TreeSitterAstAnalyzer;

    for (name, src) in [
        (
            "lib.rs",
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        ),
        (
            "index.ts",
            "export const sum = (a: number, b: number): number => a + b;\n",
        ),
        ("data.json", "{\"ok\": true, \"n\": 42}\n"),
    ] {
        let rep = analyzer.check_syntax(Path::new(name), src);
        assert!(
            rep.supported && rep.issues.is_empty(),
            "expected clean for {name}: {rep:?}"
        );
    }

    let broken_rs = analyzer.check_syntax(
        Path::new("broken.rs"),
        "pub fn broken(x: i32) -> i32 {\n    let y = ;\n    x\n}\n",
    );
    assert!(broken_rs.supported && !broken_rs.issues.is_empty());
    assert_eq!(broken_rs.issues[0].line, 2);
    assert!(broken_rs.issues[0].column >= 1);
    assert!(broken_rs.issues[0].snippet.contains("let y ="));

    let broken_ts = analyzer.check_syntax(
        Path::new("broken.ts"),
        "export function greet(name: string {\n  return name;\n}\n",
    );
    assert!(broken_ts.supported && !broken_ts.issues.is_empty());
    assert_eq!(broken_ts.issues[0].line, 1);
    assert!(broken_ts.issues[0].column >= 1);

    let broken_json =
        analyzer.check_syntax(Path::new("broken.json"), "{\n  \"a\": 1,\n  \"b\":\n}\n");
    assert!(broken_json.supported && !broken_json.issues.is_empty());
    assert!(broken_json.issues[0].line == 3 || broken_json.issues[0].line == 4);

    // JSONC / tsconfig / jsconfig must be treated as unsupported (no false positives on comments)
    let jsonc_src = "{\n  // legal jsonc comment\n  \"compilerOptions\": { \"strict\": true }\n}\n";
    for jsonc_name in [
        "settings.jsonc",
        "tsconfig.json",
        "tsconfig.app.json",
        "jsconfig.json",
        "jsconfig.base.json",
    ] {
        let rep = analyzer.check_syntax(Path::new(jsonc_name), jsonc_src);
        assert!(
            !rep.supported && rep.issues.is_empty(),
            "expected unsupported for {jsonc_name}: {rep:?}"
        );
    }

    // Approximate dialect extensions must return unsupported to avoid false syntax warnings
    for (name, sample) in [
        (
            "theme.scss",
            "$primary: #333;\n@mixin btn { color: $primary; }\n",
        ),
        ("vars.less", "@base: #f938ab;\n.box { color: @base; }\n"),
        (
            "header.h",
            "namespace demo { class Widget { public: int id; }; }\n",
        ),
        (".zshrc", "setopt HIST_IGNORE_DUPS\n(( count++ ))\n"),
        ("env.zsh", "typeset -A map=(a 1 b 2)\n"),
    ] {
        let rep = analyzer.check_syntax(Path::new(name), sample);
        assert!(
            !rep.supported && rep.issues.is_empty(),
            "expected unsupported for {name}: {rep:?}"
        );
    }

    // Non-Tree-sitter path and > 2 MiB file return unsupported
    assert!(
        !analyzer
            .check_syntax(Path::new("README.md"), "# Heading\n")
            .supported
    );
    let oversized = "fn a() {}\n".repeat(250_000);
    assert!(oversized.len() > 2 * 1024 * 1024);
    assert!(
        !analyzer
            .check_syntax(Path::new("huge.rs"), &oversized)
            .supported
    );
}

#[test]
fn check_syntax_accepts_powershell_in_operators_adjacent_to_numbers() {
    let analyzer = TreeSitterAstAnalyzer;
    let path = Path::new("numbers.ps1");
    for source in [
        "$v -cin -1,2",
        "$v -cin-1,2",
        "$v -cin1,2",
        "$v -cnotin-1,2",
        "$v -IIN-0.5,2",
        "$v -inotin17,2",
        "$v -iin+1,2",
        "$v -cnotin-.5,2",
    ] {
        let report = analyzer.check_syntax(path, source);
        assert!(
            report.supported && report.issues.is_empty(),
            "{source}: {report:?}"
        );
    }
    for source in ["$v -cin--1,2", "$v -cin1,", "$v -cnotin-1a,2"] {
        let report = analyzer.check_syntax(path, source);
        assert!(
            report.supported && !report.issues.is_empty(),
            "{source}: {report:?}"
        );
    }
}

#[test]
fn check_syntax_accepts_powershell_case_in_and_notin_operators_without_hiding_errors() {
    let analyzer = TreeSitterAstAnalyzer;

    let valid_ps1 = "\
function Test-Ops {
    param([string[]]$Allowed)
    if ($server.command -cne './bin/agyrs.exe' -or ($server.args -join ' ') -cnotin $Allowed) {
        return $false
    }
    $a = 'x' -cin $Allowed
    $b = 'x' -iin $Allowed
    $c = 'x' -inotin $Allowed
    $d = ('x')-CNotIn@('y')
    $e = $a-CIN@($true)
    $f = @('x', 'y') | Where-Object { $_ -INotIn $Allowed }
    My-Cmd -cnotin:1 -cinematic foo
    return ($a -and $b -and $c -and $d -and $e -and $f.Count -ge 0)
}
";
    let clean = analyzer.check_syntax(Path::new("check.ps1"), valid_ps1);
    assert!(
        clean.supported && clean.issues.is_empty(),
        "expected valid PowerShell -cin/-iin/-cnotin/-inotin script to pass: {clean:?}"
    );

    // Real syntax errors involving or following `-cnotin` must still be reported with original text.
    let missing_rhs = "if ('a' -cnotin ) { return $false }\n";
    let missing_rhs_rep = analyzer.check_syntax(Path::new("broken.ps1"), missing_rhs);
    assert!(
        missing_rhs_rep.supported && !missing_rhs_rep.issues.is_empty(),
        "expected missing RHS after -cnotin to fail: {missing_rhs_rep:?}"
    );
    assert_eq!(missing_rhs_rep.issues[0].line, 1);
    assert!(
        missing_rhs_rep.issues[0].snippet.contains("-cnotin"),
        "snippet must preserve original operator spelling: {:?}",
        missing_rhs_rep.issues
    );

    let missing_lhs = "if (-cnotin @('b')) { return $false }\n";
    let missing_lhs_rep = analyzer.check_syntax(Path::new("broken_lhs.ps1"), missing_lhs);
    assert!(
        missing_lhs_rep.supported && !missing_lhs_rep.issues.is_empty(),
        "expected missing LHS before -cnotin to fail: {missing_lhs_rep:?}"
    );

    let later_error = "\
if ('a' -cnotin @('b')) {
    $ok = $true
    $bad =
}
";
    let later_rep = analyzer.check_syntax(Path::new("later.ps1"), later_error);
    assert!(
        later_rep.supported && !later_rep.issues.is_empty(),
        "expected syntax error after valid -cnotin line to fail: {later_rep:?}"
    );
    assert!(
        later_rep.issues.iter().all(|i| i.line >= 3),
        "must not report false positive on line 1 -cnotin: {:?}",
        later_rep.issues
    );
}

#[test]
fn call_graph_extracts_powershell_with_case_in_and_notin_without_marking_partial() {
    let analyzer = TreeSitterAstAnalyzer;
    let source = "\
function Read-Candidate {
    param([string[]]$Allowed)
    Assert-Before $Allowed
    if (($args -join ' ') -cnotin $Allowed -or 'a' -cin $Allowed) {
        return $false
    }
    Read-After $Allowed
}
";
    let (graph, _) = analyzer
        .extract_calls_and_imports(Path::new("sync.ps1"), source)
        .expect("PowerShell call graph");
    assert!(!graph.partial, "unexpected partial graph: {graph:?}");
    let func = graph
        .functions
        .iter()
        .find(|f| f.name == "Read-Candidate")
        .expect("Read-Candidate function");
    let callees: Vec<&str> = func.calls.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(callees, ["Assert-Before", "Read-After"]);
}

#[test]
fn check_syntax_pinpoints_unclosed_delimiters_past_leading_items() {
    let analyzer = TreeSitterAstAnalyzer;

    // Leading valid `use` on line 1 + unclosed `{` on line 3 must pinpoint line 3, not line 1.
    let rs_unclosed = "\
use crate::config::{AppConfig, default_config};

pub fn run_job(cfg: &AppConfig) -> u64 {
    cfg.timeout_ms * u64::from(cfg.retry_limit)


pub fn run_default() -> u64 {
    let cfg = default_config();
    run_job(&cfg)
}
";
    let rs_rep = analyzer.check_syntax(Path::new("service.rs"), rs_unclosed);
    assert!(rs_rep.supported && !rs_rep.issues.is_empty());
    assert!(
        rs_rep.issues[0].line == 3 || rs_rep.issues[0].line == 4,
        "expected unclosed brace error inside run_job (L3-L4) instead of leading use (L1), got: {:?}",
        rs_rep.issues
    );
    assert!(
        !rs_rep.issues[0].snippet.contains("use crate::config"),
        "must not report leading valid import line, got: {:?}",
        rs_rep.issues
    );

    // Single-function EOF unclosed `{` after leading `use` must also avoid `1:1`.
    let rs_eof_unclosed = "\
use std::path::Path;

pub fn open_only(p: &Path) -> bool {
    p.exists()
";
    let rs_eof_rep = analyzer.check_syntax(Path::new("eof_unclosed.rs"), rs_eof_unclosed);
    assert!(rs_eof_rep.supported && !rs_eof_rep.issues.is_empty());
    assert!(
        rs_eof_rep.issues[0].line >= 3,
        "expected EOF unclosed brace error on/after line 3, not line 1, got: {:?}",
        rs_eof_rep.issues
    );

    // TypeScript: leading valid import + unclosed function brace on line 3.
    let ts_unclosed = "\
import { helper } from './helper';

export function compute(x: number): number {
  const y = helper(x);

export function ok(): number {
  return 1;
}
";
    let ts_rep = analyzer.check_syntax(Path::new("calc.ts"), ts_unclosed);
    assert!(ts_rep.supported && !ts_rep.issues.is_empty());
    assert!(
        ts_rep.issues[0].line >= 3,
        "expected TS error on/after line 3, not leading import, got: {:?}",
        ts_rep.issues
    );
}

#[test]
fn powershell_here_string_interpolations_at_line_start() {
    use NoiseKind::{Comment, StringLiteral as Literal};

    let script = r#"$text = @"
前缀
$Plan
"$Plan"
$($Plan.Format('inner') <# note #>) text
`$Plan
"`$Plan"
``$Plan
item ${Plan}
"@
$raw = @'
$Plan
'@
# end
"#;
    let path = Path::new("sample.ps1");
    for source in [
        script.to_owned(),
        format!("\u{feff}{}", script.replace('\n', "\r\n")),
    ] {
        let lines: Vec<_> = source.lines().collect();
        let spans = TreeSitterAstAnalyzer.extract_noise_spans(path, &source);
        let actual = spans
            .iter()
            .map(|s| (s.line, s.kind, &lines[s.line - 1][s.start_byte..s.end_byte]))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [
                (1, Literal, "@\""),
                (2, Literal, "前缀"),
                (4, Literal, "\""),
                (4, Literal, "\""),
                (5, Literal, "'inner'"),
                (5, Comment, "<# note #>"),
                (5, Literal, " text"),
                (6, Literal, "`$Plan"),
                (7, Literal, "\"`$Plan\""),
                (8, Literal, "``"),
                (9, Literal, "item "),
                (10, Literal, "\"@"),
                (11, Literal, "@'"),
                (12, Literal, "$Plan"),
                (13, Literal, "'@"),
                (14, Comment, "# end"),
            ]
        );
        let bundle = TreeSitterAstAnalyzer.analyze_bundle(
            path,
            &source,
            AstBundleRequest {
                symbols: true,
                noise_spans: true,
                imports: true,
            },
        );
        assert_eq!(bundle.noise_spans, spans);
    }
}

#[test]
fn extract_noise_spans_handles_comments_strings_templates_and_crlf() {
    let analyzer = TreeSitterAstAnalyzer;

    // Rust: single-line comment, inline string + trailing comment, multi-line block comment, CRLF
    let rs_src = "// header comment\r\nfn demo() {\r\n    let msg = \"hello world\"; // trailing\r\n    /* block\r\n       comment */\r\n}\r\n";
    let rs_spans = analyzer.extract_noise_spans(Path::new("demo.rs"), rs_src);
    let rs_lines: Vec<&str> = rs_src
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();

    assert!(
        rs_spans
            .windows(2)
            .all(|w| (w[0].line, w[0].start_byte) <= (w[1].line, w[1].start_byte))
    );
    for sp in &rs_spans {
        let line_text = rs_lines[sp.line - 1];
        assert!(
            sp.end_byte <= line_text.len(),
            "span {sp:?} exceeds line: {line_text:?}"
        );
        let slice = &line_text[sp.start_byte..sp.end_byte];
        assert!(!slice.contains('\r') && !slice.contains('\n'));
    }

    assert_span_exact(
        &rs_spans,
        &rs_lines,
        1,
        NoiseKind::Comment,
        "// header comment",
    );
    assert_span_exact(
        &rs_spans,
        &rs_lines,
        3,
        NoiseKind::StringLiteral,
        "\"hello world\"",
    );
    assert_span_exact(&rs_spans, &rs_lines, 3, NoiseKind::Comment, "// trailing");
    assert_span_exact(&rs_spans, &rs_lines, 4, NoiseKind::Comment, "/* block");
    assert_span_exact(
        &rs_spans,
        &rs_lines,
        5,
        NoiseKind::Comment,
        "       comment */",
    );

    // JS template string with interpolation must NOT mark `${compute(arg)}` as noise
    let js_line = "const out = `prefix ${compute(\"inner\")} suffix`; // tail";
    let js_spans = analyzer.extract_noise_spans(Path::new("tpl.ts"), js_line);

    let compute_start = js_line.find("compute").expect("compute offset");
    let compute_end = compute_start + "compute".len();
    assert!(
        !js_spans
            .iter()
            .any(|s| s.line == 1 && s.start_byte < compute_end && compute_start < s.end_byte),
        "interpolation code `compute` was wrongly marked as noise: {js_spans:?}"
    );
    assert_span_covers(
        &js_spans,
        NoiseKind::StringLiteral,
        js_line.find("prefix").expect("prefix"),
    );
    assert_span_covers(
        &js_spans,
        NoiseKind::StringLiteral,
        js_line.find("suffix").expect("suffix"),
    );
    assert_span_covers(
        &js_spans,
        NoiseKind::StringLiteral,
        js_line.find("inner").expect("inner"),
    );
    assert_span_exact(&js_spans, &[js_line], 1, NoiseKind::Comment, "// tail");

    // Python f-string with interpolation must NOT mark `user.name` as noise
    let py_line = "msg = f\"hello {user.name} world\"";
    let py_spans = analyzer.extract_noise_spans(Path::new("tpl.py"), py_line);
    let expr_start = py_line.find("user.name").expect("expr offset");
    let expr_end = expr_start + "user.name".len();
    assert!(
        !py_spans
            .iter()
            .any(|s| s.line == 1 && s.start_byte < expr_end && expr_start < s.end_byte),
        "f-string interpolation `user.name` was wrongly marked as noise: {py_spans:?}"
    );
    assert_span_covers(
        &py_spans,
        NoiseKind::StringLiteral,
        py_line.find("hello").expect("hello"),
    );
}

#[test]
fn extract_imports_covers_ts_rust_python_go_c_java_csharp_php_ruby_and_vue() {
    let analyzer = TreeSitterAstAnalyzer;

    // TS/JS: import, reexport, dynamic import(), require()
    let ts_src = "\
import { a } from './alpha';
export { b } from './beta';
export * from './gamma';
const cjs = require('./cjs');
async function load() {
  return import('./lazy');
}
";
    let ts_imps = analyzer.extract_imports(Path::new("app.ts"), ts_src);
    assert_import(&ts_imps, "./alpha", "import", Some(false), Some(1));
    assert_import(&ts_imps, "./beta", "reexport", Some(true), Some(2));
    assert_import(&ts_imps, "./gamma", "reexport", Some(true), Some(3));
    assert_import(&ts_imps, "./cjs", "require", Some(false), Some(4));
    assert_import(&ts_imps, "./lazy", "import", Some(false), Some(6));

    // Vue SFC <script> shifted line numbers
    let vue_src = "<template><div/></template>\n<script lang=\"ts\">\nimport Foo from './Foo.vue';\n</script>\n";
    let vue_imps = analyzer.extract_imports(Path::new("App.vue"), vue_src);
    assert_eq!(vue_imps.len(), 1);
    assert_eq!(vue_imps[0].specifier, "./Foo.vue");
    assert_eq!(vue_imps[0].line, 3);

    // Rust: nested braces, alias stripping, pub use reexport, external mod vs inline mod super:: normalization
    let rs_src = "\
use crate::foo::{bar, baz::qux as q};
pub use crate::api::{self, Client as ApiClient};
use super::parent_mod;
mod sub;
pub mod pub_sub;
mod inline_tests {
    use super::*;
    use super::helper;
    use super::super::grandparent;
}
";
    let rs_imps = analyzer.extract_imports(Path::new("lib.rs"), rs_src);
    assert_import(&rs_imps, "crate::foo::bar", "use", Some(false), None);
    assert_import(&rs_imps, "crate::foo::baz::qux", "use", Some(false), None);
    assert_import(&rs_imps, "crate::api", "use", Some(true), None);
    assert_import(&rs_imps, "crate::api::Client", "use", Some(true), None);
    assert_import(&rs_imps, "super::parent_mod", "use", None, None);
    assert_import(&rs_imps, "sub", "mod", Some(false), Some(4));
    assert_import(&rs_imps, "pub_sub", "mod", None, Some(5));
    assert!(
        !rs_imps
            .iter()
            .any(|m| m.specifier == "inline_tests" && m.kind == "mod"),
        "inline `mod inline_tests {{ ... }}` must be excluded: {rs_imps:?}"
    );
    assert!(
        !rs_imps.iter().any(|m| m.specifier == "super::*"),
        "inline `use super::*;` stays in-file and must not emit a parent import: {rs_imps:?}"
    );
    assert_import(&rs_imps, "self::helper", "use", None, None);
    assert_import(&rs_imps, "super::grandparent", "use", None, None);

    // Python: absolute, relative, from-submod, and wildcard imports
    let py_src = "\
import os.path
import json as j, sys
from .foo import bar
from ..pkg.mod import x, y as z
from . import helper, util as u
from .foo import *
from pkg import submod, util as pu
from pkg import *
";
    let py_imps = analyzer.extract_imports(Path::new("mod.py"), py_src);
    let py_specs: Vec<&str> = py_imps.iter().map(|m| m.specifier.as_str()).collect();
    for expected in [
        "os.path",
        "json",
        "sys",
        ".foo.bar",
        "..pkg.mod.x",
        "..pkg.mod.y",
        ".helper",
        ".util",
        ".foo",
        "pkg.submod",
        "pkg.util",
        "pkg",
    ] {
        assert!(
            py_specs.contains(&expected),
            "missing python import {expected}: {py_specs:?}"
        );
    }

    // Go: single and block imports
    let go_src = "package main\nimport \"fmt\"\nimport (\n    \"os\"\n    h \"net/http\"\n)\n";
    let go_imps = analyzer.extract_imports(Path::new("main.go"), go_src);
    assert_eq!(go_imps.len(), 3);
    assert_eq!(go_imps[0].specifier, "fmt");
    assert_eq!(go_imps[1].specifier, "os");
    assert_eq!(go_imps[2].specifier, "net/http");
    assert_eq!(go_imps[2].line, 5);

    // C / C++ includes
    let c_imps = analyzer.extract_imports(
        Path::new("main.c"),
        "#include \"local.h\"\n#include <stdio.h>\n",
    );
    assert_eq!(c_imps.len(), 2);
    assert_eq!(
        (c_imps[0].specifier.as_str(), c_imps[0].kind.as_str()),
        ("local.h", "include")
    );
    assert_eq!(
        (c_imps[1].specifier.as_str(), c_imps[1].kind.as_str()),
        ("<stdio.h>", "include")
    );

    // Java, C#, PHP, Ruby
    let java_imps = analyzer.extract_imports(
        Path::new("App.java"),
        "import java.util.List;\nimport java.io.*;\n",
    );
    assert_eq!(java_imps.len(), 2);
    assert_eq!(java_imps[0].specifier, "java.util.List");
    assert_eq!(java_imps[1].specifier, "java.io.*");

    {
        let cs_imps = analyzer.extract_imports(
            Path::new("Program.cs"),
            "using System.Text;\nusing IO = System.IO;\n",
        );
        assert_eq!(cs_imps.len(), 2);
        assert_eq!(cs_imps[0].specifier, "System.Text");
        assert_eq!(cs_imps[1].specifier, "System.IO");

        let php_imps = analyzer.extract_imports(
            Path::new("index.php"),
            "<?php\nuse App\\Models\\{User, Post as BlogPost};\nrequire_once 'bootstrap.php';\n",
        );
        assert_import(&php_imps, "App\\Models\\User", "use", None, None);
        assert_import(&php_imps, "App\\Models\\Post", "use", None, None);
        assert_import(&php_imps, "bootstrap.php", "require", None, None);

        let rb_imps = analyzer.extract_imports(
            Path::new("app.rb"),
            "require 'json'\nrequire_relative './helper'\n",
        );
        assert_eq!(rb_imps.len(), 2);
        assert_eq!(
            (rb_imps[0].specifier.as_str(), rb_imps[0].kind.as_str()),
            ("json", "require")
        );
        assert_eq!(
            (rb_imps[1].specifier.as_str(), rb_imps[1].kind.as_str()),
            ("./helper", "require_relative")
        );
    }
}

#[test]
fn b2_extract_imports_captures_rust_qualified_paths_and_filters_false_positives() {
    let analyzer = TreeSitterAstAnalyzer;
    let rs_src = "\
use agyrs_core::paths::already_used;

pub fn demo<T: agyrs_core::AstAnalyzer>(arg: Foo<agyrs_core::Bar>) -> crate::types::Res {
    let _ = agyrs_core::paths::already_used();
    let _ = agyrs_core::paths::rel_posix_under();
    let _ = agyrs_core::paths::rel_posix_under();
    let _ = crate::paths::resolve_path();
    let _ = super::sibling::helper();
    let _ = ::agyrs_core::limits::DEFAULT_CAP;
    let _ = serde_json::json!({ \"ok\": true });
    let _ = <T as agyrs_core::traits::Runner>::run();
    let _ = agyrs_core::boxed::Wrapper::<crate::model::Item>::new();

    // False positives that must NOT be emitted as kind=\"path\"
    let _ = Self::default();
    let _ = String::from(\"hi\");
    let _ = Option::Some(1);
    let _ = Vec::new();
    let _ = Path::new(\".\");
    let _ = std::fs::read(\"a\");
    let _ = core::mem::size_of::<u8>();
    let _ = alloc::vec::Vec::<u8>::new();
    let _ = u64::from(1u32);
    let _ = usize::MAX;
    let _ = x::single_letter();
    todo!()
}

mod inline_tests {
    fn check() {
        let _ = super::helper::run();
        let _ = super::super::root_mod::ping();
        let _ = self::local_only();
    }
}
";
    let imps = analyzer.extract_imports(Path::new("src/demo.rs"), rs_src);

    assert_import(
        &imps,
        "agyrs_core::paths::already_used",
        "use",
        Some(false),
        Some(1),
    );
    assert!(
        !imps
            .iter()
            .any(|m| m.specifier == "agyrs_core::paths::already_used" && m.kind == "path"),
        "already `use`-imported path must not duplicate as kind=\"path\": {imps:?}"
    );

    assert_import(
        &imps,
        "agyrs_core::AstAnalyzer",
        "path",
        Some(false),
        Some(3),
    );
    assert_import(&imps, "agyrs_core::Bar", "path", Some(false), Some(3));
    assert_import(&imps, "crate::types::Res", "path", Some(false), Some(3));
    assert_import(
        &imps,
        "agyrs_core::paths::rel_posix_under",
        "path",
        Some(false),
        Some(5),
    );
    assert_eq!(
        imps.iter()
            .filter(|m| m.specifier == "agyrs_core::paths::rel_posix_under")
            .count(),
        1,
        "repeated qualified path must deduplicate to first line: {imps:?}"
    );
    assert_import(
        &imps,
        "crate::paths::resolve_path",
        "path",
        Some(false),
        Some(7),
    );
    assert_import(
        &imps,
        "super::sibling::helper",
        "path",
        Some(false),
        Some(8),
    );
    assert_import(
        &imps,
        "::agyrs_core::limits::DEFAULT_CAP",
        "path",
        Some(false),
        Some(9),
    );
    assert_import(&imps, "serde_json::json", "path", Some(false), Some(10));
    assert_import(
        &imps,
        "agyrs_core::traits::Runner",
        "path",
        Some(false),
        Some(11),
    );
    assert_import(
        &imps,
        "agyrs_core::boxed::Wrapper",
        "path",
        Some(false),
        Some(12),
    );
    assert_import(&imps, "crate::model::Item", "path", Some(false), Some(12));

    // Inline mod normalization
    assert_import(&imps, "self::helper::run", "path", Some(false), Some(31));
    assert_import(
        &imps,
        "super::root_mod::ping",
        "path",
        Some(false),
        Some(32),
    );
    assert!(
        !imps.iter().any(|m| m.specifier.contains("local_only")),
        "inline mod `self::local_only` must be dropped: {imps:?}"
    );

    // False-positive rejection
    for forbidden in [
        "Self::default",
        "String::from",
        "Option::Some",
        "Vec::new",
        "Path::new",
        "std::fs::read",
        "core::mem::size_of",
        "alloc::vec::Vec",
        "u64::from",
        "usize::MAX",
        "x::single_letter",
    ] {
        assert!(
            !imps.iter().any(|m| m.specifier == forbidden),
            "false positive qualified path {forbidden} should be filtered: {imps:?}"
        );
    }
}

#[test]
fn ast_analyzer_handles_utf8_bom_across_syntax_noise_imports_and_bundle() {
    let analyzer = TreeSitterAstAnalyzer;

    // 1. Clean & broken syntax with leading UTF-8 BOM
    let rs_bom_ok = "\u{FEFF}use crate::cfg::Settings;\n// 顶部注释\npub fn ok() -> &'static str { \"hello\" }\n";
    let rs_clean = analyzer.check_syntax(Path::new("ok.rs"), rs_bom_ok);
    assert!(
        rs_clean.supported && rs_clean.issues.is_empty(),
        "{rs_clean:?}"
    );

    let json_bom_ok = "\u{FEFF}{\"ok\": true}\n";
    let json_clean = analyzer.check_syntax(Path::new("data.json"), json_bom_ok);
    assert!(
        json_clean.supported && json_clean.issues.is_empty(),
        "{json_clean:?}"
    );

    let rs_bom_bad = "\u{FEFF}pub fn bad() {\n    let x = ;\n}\n";
    let rs_bad = analyzer.check_syntax(Path::new("bad.rs"), rs_bom_bad);
    assert!(rs_bad.supported && !rs_bad.issues.is_empty(), "{rs_bad:?}");
    assert_eq!(rs_bad.issues[0].line, 2);

    // 2. extract_imports with leading UTF-8 BOM on line 1
    let rs_imps = analyzer.extract_imports(Path::new("ok.rs"), rs_bom_ok);
    assert_import(
        &rs_imps,
        "crate::cfg::Settings",
        "use",
        Some(false),
        Some(1),
    );

    // 3. extract_noise_spans preserves exact 3-byte BOM offset on line 1 for caller slicing
    let ts_bom = "\u{FEFF}// lead comment\nlet s = \"你好\"; // tail\n";
    let ts_lines: Vec<&str> = ts_bom.split('\n').collect();
    let ts_spans = analyzer.extract_noise_spans(Path::new("bom.ts"), ts_bom);
    assert_span_exact(
        &ts_spans,
        &ts_lines,
        1,
        NoiseKind::Comment,
        "// lead comment",
    );
    assert_span_exact(
        &ts_spans,
        &ts_lines,
        2,
        NoiseKind::StringLiteral,
        "\"你好\"",
    );
    assert_span_exact(&ts_spans, &ts_lines, 2, NoiseKind::Comment, "// tail");
    let line1_comment = ts_spans
        .iter()
        .find(|s| s.line == 1 && s.kind == NoiseKind::Comment)
        .expect("line 1 comment span");
    assert_eq!(
        line1_comment.start_byte, 3,
        "must offset past 3-byte UTF-8 BOM"
    );

    // 4. analyze_bundle single-pass consistency with BOM
    let bundle_src = "\u{FEFF}import { foo } from './foo'; // imp comment\nexport function run() { return \"ok\"; }\n";
    let bundle_lines: Vec<&str> = bundle_src.split('\n').collect();
    let bundle = analyzer.analyze_bundle(
        Path::new("bundle.ts"),
        bundle_src,
        AstBundleRequest {
            symbols: true,
            noise_spans: true,
            imports: true,
        },
    );
    assert!(
        bundle
            .symbols
            .iter()
            .any(|s| s.kind == "function" && s.name == "run")
    );
    assert_import(&bundle.imports, "./foo", "import", Some(false), Some(1));
    assert_span_exact(
        &bundle.noise_spans,
        &bundle_lines,
        1,
        NoiseKind::Comment,
        "// imp comment",
    );
    assert_span_exact(
        &bundle.noise_spans,
        &bundle_lines,
        2,
        NoiseKind::StringLiteral,
        "\"ok\"",
    );
    assert_eq!(
        bundle.noise_spans,
        analyzer.extract_noise_spans(Path::new("bundle.ts"), bundle_src)
    );
}

#[test]
fn embedded_method_names_have_exact_file_positions_on_initial_and_later_script_lines() {
    let source = "<script>class Demo { /* 中文 */ first() {}\n  second() {} }</script>";
    for path in ["demo.html", "demo.vue", "demo.svelte", "demo.astro"] {
        let symbols = TreeSitterAstAnalyzer.extract_symbols_from_str(Path::new(path), source);
        let script = symbols.iter().find(|sym| sym.kind == "script").unwrap();
        let methods = &script.children[0].children;
        let column = source.find("first").unwrap() as u32;
        assert_eq!(methods[0].name_position, Some((1, column)), "{path}");
        assert_eq!(methods[1].name_position, Some((2, 2)), "{path}");
    }
}

#[test]
fn vue_and_svelte_check_syntax_and_extract_noise_spans_across_script_template_and_style() {
    let analyzer = TreeSitterAstAnalyzer;

    // 1. Clean Vue & Svelte pass check_syntax
    let vue_ok = "\
<template>
  <div>ok</div>
</template>
<script setup lang=\"ts\">
export const count: number = 1;
</script>
";
    let vue_ok_rep = analyzer.check_syntax(Path::new("Ok.vue"), vue_ok);
    assert!(
        vue_ok_rep.supported && vue_ok_rep.issues.is_empty(),
        "{vue_ok_rep:?}"
    );

    let svelte_ok =
        "<script lang=\"ts\">\nlet count: number = 0;\n</script>\n<main>{count}</main>\n";
    let svelte_ok_rep = analyzer.check_syntax(Path::new("Ok.svelte"), svelte_ok);
    assert!(
        svelte_ok_rep.supported && svelte_ok_rep.issues.is_empty(),
        "{svelte_ok_rep:?}"
    );

    // 2. Broken Vue (plain + UTF-8 BOM) reports exact original SFC line number
    let vue_broken = "\
<template>
  <div>hi</div>
</template>
<script setup lang=\"ts\">
const ok = 1;
export function broken(a: number {
  return a;
}
</script>
";
    for src in [vue_broken.to_string(), format!("\u{FEFF}{vue_broken}")] {
        let rep = analyzer.check_syntax(Path::new("Broken.vue"), &src);
        assert!(rep.supported && !rep.issues.is_empty(), "{rep:?}");
        assert_eq!(
            rep.issues[0].line, 6,
            "expected shifted SFC line 6: {rep:?}"
        );
        assert!(rep.issues[0].snippet.contains("broken"), "{rep:?}");
    }

    // 3. Broken Svelte reports exact original SFC line number
    let svelte_broken = "\
<script lang=\"ts\">
let count = 0;
function inc(x: number {
  return x + 1;
}
</script>
<main>{count}</main>
";
    let svelte_rep = analyzer.check_syntax(Path::new("Broken.svelte"), svelte_broken);
    assert!(
        svelte_rep.supported && !svelte_rep.issues.is_empty(),
        "{svelte_rep:?}"
    );
    assert_eq!(
        svelte_rep.issues[0].line, 3,
        "expected shifted Svelte line 3: {svelte_rep:?}"
    );

    // 4. Vue noise spans cover <template> HTML comments, <script> TS noise, and <style> CSS noise
    let vue_noise_src = "\
<template>
  <!-- tpl comment -->
  <div title=\"<!-- attr not comment -->\">ok</div>
  <!-- multi
       tpl -->
</template>
<script lang=\"ts\">
// script comment
const msg = \"<!-- not html -->\";
</script>
<style scoped>
/* css comment */
.btn::after { content: \"css string\"; }
</style>
";
    let vue_lines: Vec<&str> = vue_noise_src.split('\n').collect();
    let vue_spans = analyzer.extract_noise_spans(Path::new("Noise.vue"), vue_noise_src);
    assert!(
        vue_spans
            .windows(2)
            .all(|w| (w[0].line, w[0].start_byte) <= (w[1].line, w[1].start_byte)),
        "spans must be sorted: {vue_spans:?}"
    );
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        2,
        NoiseKind::Comment,
        "<!-- tpl comment -->",
    );
    assert!(
        !vue_spans
            .iter()
            .any(|s| s.line == 3 && s.kind == NoiseKind::Comment),
        "attribute-quoted `<!--` must not be treated as HTML comment: {vue_spans:?}"
    );
    assert_span_exact(&vue_spans, &vue_lines, 4, NoiseKind::Comment, "<!-- multi");
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        5,
        NoiseKind::Comment,
        "       tpl -->",
    );
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        8,
        NoiseKind::Comment,
        "// script comment",
    );
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        9,
        NoiseKind::StringLiteral,
        "\"<!-- not html -->\"",
    );
    assert!(
        !vue_spans
            .iter()
            .any(|s| s.line == 9 && s.kind == NoiseKind::Comment),
        "JS string containing `<!--` must stay StringLiteral, not Comment: {vue_spans:?}"
    );
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        12,
        NoiseKind::Comment,
        "/* css comment */",
    );
    assert_span_exact(
        &vue_spans,
        &vue_lines,
        13,
        NoiseKind::StringLiteral,
        "\"css string\"",
    );

    let vue_bundle = analyzer.analyze_bundle(
        Path::new("Noise.vue"),
        vue_noise_src,
        AstBundleRequest {
            symbols: true,
            noise_spans: true,
            imports: false,
        },
    );
    assert_eq!(vue_bundle.noise_spans, vue_spans);

    // 5. Svelte noise spans cover top-level HTML comments (no <template> wrapper), <script>, and <style>
    let svelte_noise_src = "\
<script lang=\"ts\">
// svelte js comment
const title = \"hello\";
</script>
<!-- svelte top html comment -->
<main>ok</main>
<style>
/* svelte css comment */
main { content: 'styled'; }
</style>
";
    let svelte_lines: Vec<&str> = svelte_noise_src.split('\n').collect();
    let svelte_spans = analyzer.extract_noise_spans(Path::new("Noise.svelte"), svelte_noise_src);
    assert_span_exact(
        &svelte_spans,
        &svelte_lines,
        2,
        NoiseKind::Comment,
        "// svelte js comment",
    );
    assert_span_exact(
        &svelte_spans,
        &svelte_lines,
        3,
        NoiseKind::StringLiteral,
        "\"hello\"",
    );
    assert_span_exact(
        &svelte_spans,
        &svelte_lines,
        5,
        NoiseKind::Comment,
        "<!-- svelte top html comment -->",
    );
    assert_span_exact(
        &svelte_spans,
        &svelte_lines,
        8,
        NoiseKind::Comment,
        "/* svelte css comment */",
    );
    assert_span_exact(
        &svelte_spans,
        &svelte_lines,
        9,
        NoiseKind::StringLiteral,
        "'styled'",
    );
}

#[test]
fn extract_imports_preserves_rust_inline_mod_prefixes_and_path_attrs() {
    let analyzer = TreeSitterAstAnalyzer;
    let rs_src = "\
mod outer {
    mod inner;
    mod deep {
        pub mod leaf;
    }
}
#[path = \"custom_dir\"]
mod aliased {
    mod child;
}
#[path = \"win/impl.rs\"]
mod platform;
mod outer2 {
    #[path = \"alt.rs\"]
    mod renamed;
    mod nested {
        use super::super::top;
    }
    fn sibling() { super::api::call(); }
}
use super::outside;
";
    let imps = analyzer.extract_imports(Path::new("src/lib.rs"), rs_src);
    assert_import(&imps, "outer/inner", "mod", Some(false), Some(2));
    assert_import(&imps, "outer/deep/leaf", "mod", Some(false), Some(4));
    assert_import(&imps, "custom_dir/child", "mod", Some(false), Some(9));
    assert_import(&imps, "win/impl.rs", "mod", Some(false), Some(12));
    assert_import(&imps, "outer2/alt.rs", "mod", Some(false), Some(15));
    assert_import(&imps, "self::top", "use", Some(false), Some(17));
    assert_import(&imps, "self::api::call", "path", Some(false), Some(19));
    assert_import(&imps, "super::outside", "use", Some(false), Some(21));
    for bare in ["inner", "leaf", "child", "renamed"] {
        assert!(
            !imps.iter().any(|m| m.kind == "mod" && m.specifier == bare),
            "bare inline-mod specifier {bare:?} must not drop enclosing module prefix: {imps:?}"
        );
    }
}

#[test]
fn extract_imports_skips_rust_cfg_test_items() {
    let analyzer = TreeSitterAstAnalyzer;
    let rs_src = "\
use crate::prod::KeepMe;

pub fn prod_call() -> usize {
    crate::prod_helper::value()
}

#[cfg(test)]
use crate::mock::IgnoredUse;

#[cfg(test)]
mod external_test_mod;

#[cfg(test)]
#[allow(unused)]
mod tests {
    use super::*;
    use crate::compactor::prepare_compact_command_output;

    #[test]
    fn unit_case() {
        let _ = crate::runner::exec_it();
    }
}

#[cfg(all(test, not(miri)))]
fn test_only_helper() {
    let _ = crate::test_only::secret();
}
";
    let imps = analyzer.extract_imports(Path::new("src/sample.rs"), rs_src);
    assert_import(&imps, "crate::prod::KeepMe", "use", Some(false), Some(1));
    assert_import(
        &imps,
        "crate::prod_helper::value",
        "path",
        Some(false),
        Some(4),
    );
    for forbidden in [
        "crate::mock::IgnoredUse",
        "external_test_mod",
        "crate::compactor::prepare_compact_command_output",
        "crate::runner::exec_it",
        "crate::test_only::secret",
    ] {
        assert!(
            !imps.iter().any(|m| m.specifier == forbidden),
            "cfg(test) import {forbidden:?} must be skipped: {imps:?}"
        );
    }
}

#[test]
fn literal_indent_ranges_cover_multiline_literals_across_ts_languages() {
    let analyzer = TreeSitterAstAnalyzer;
    let cases: &[(&str, &str, &[usize], &[usize])] = &[
        (
            "demo.go",
            "package p\nfunc f() {\n\ts := `head\nbody\ntail`\n\tok := `single`\n}\n",
            &[4, 5],
            &[3, 6],
        ),
        (
            "demo.toml",
            "a = \"\"\"\nline1\nline2\n\"\"\"\nb = '''\nl3\n'''\nc = \"single\"\n",
            &[2, 3, 4, 6, 7],
            &[1, 5, 8],
        ),
        (
            "demo.cs",
            "class C {\n    string a = @\"head\nbody\";\n    string b = $@\"head {1}\nbody\";\n    string c = \"\"\"\nraw\n\"\"\";\n    string d = @\"single\";\n}\n",
            &[3, 5, 7, 8],
            &[2, 4, 6, 9],
        ),
        (
            "Demo.java",
            "class Demo {\n    String s = \"\"\"\n        body\n        \"\"\";\n    String ok = \"single\";\n}\n",
            &[3, 4],
            &[2, 5],
        ),
        (
            "demo.cpp",
            "void f() {\n    const char* s = R\"(\nline1\n)\";\n    const char* ok = R\"(single)\";\n}\n",
            &[3, 4],
            &[2, 5],
        ),
        (
            "demo.c",
            "void f(void) {\n    const char* s = \"a\\\nb\";\n    const char* ok = \"single\";\n}\n",
            &[3],
            &[2, 4],
        ),
        (
            "demo.sh",
            "f() {\n    cat <<'EOF'\n    body1\n    body2\nEOF\n    cat <<EOF\n$x\nbody3\nEOF\n    echo 'single'\n}\n",
            &[3, 4, 5, 7, 8, 9],
            &[2, 6, 10],
        ),
        (
            "demo.ps1",
            "function f {\n    $a = @'\nbody1\n'@\n    $b = @\"\n$x\nbody2\n\"@\n    $ok = 'single'\n}\n",
            &[3, 4, 6, 7, 8],
            &[2, 5, 9],
        ),
        (
            "demo.php",
            "<?php\nfunction f($x) {\n    $a = <<<'EOD'\nbody1\nEOD;\n    $b = <<<EOD\n$x\nbody2\nEOD;\n    $ok = 'single';\n}\n",
            &[4, 5, 7, 8, 9],
            &[3, 6, 10],
        ),
        (
            "demo.rb",
            "def f(x)\n  a = <<~'EOF'\n    body1\n  EOF\n  b = <<~EOF\n    #{x}\n    body2\n  EOF\n  ok = 'single'\nend\n",
            &[3, 4, 6, 7, 8],
            &[2, 5, 9],
        ),
    ];

    let mut failures = Vec::new();
    for &(file, src, expected_hit, expected_clear) in cases {
        let ranges = analyzer.literal_indent_ranges(Path::new(file), src);
        let Some(ranges) = ranges else {
            failures.push(format!("{file}: literal_indent_ranges returned None"));
            continue;
        };
        let contains = |line: usize| ranges.iter().any(|r| r.contains(&line));
        for &line in expected_hit {
            if !contains(line) {
                failures.push(format!("{file}: missed line {line}; got {ranges:?}"));
            }
        }
        for &line in expected_clear {
            if contains(line) {
                failures.push(format!(
                    "{file}: unexpected hit line {line}; got {ranges:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));
}
