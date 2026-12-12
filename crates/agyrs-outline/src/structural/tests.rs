use super::{MAX_AST_ANALYSIS_BYTES, Matcher};
use crate::TreeSitterAstAnalyzer;
use agyrs_core::AstAnalyzer;
use agyrs_core::structural::{CancellationToken, StructuralMatches, StructuralPattern};
use std::path::Path;

fn compile(language: &str, pattern: &str) -> Box<dyn StructuralPattern> {
    TreeSitterAstAnalyzer
        .compile_ast(language, pattern)
        .unwrap()
}

fn find(pattern: &dyn StructuralPattern, path: &str, source: &str) -> StructuralMatches {
    pattern
        .find(Path::new(path), source, 100, &CancellationToken::new())
        .unwrap()
}

#[test]
fn all_grammars_match_a_whole_subtree_in_source_coordinates() {
    for (language, path, source) in [
        ("rust", "lib.rs", "fn f() { let 名 = before(调用(2)); }"),
        ("js", "mod.mjs", "// 😀\r\nconst 名 = before(调用(2));"),
        ("typescript", "mod.ts", "const 名: any = before(调用(2));"),
        ("tsx", "app.tsx", "const 名 = <p>{before(调用(2))}</p>;"),
        (
            "python",
            "main.py",
            "def 示例():\n    return before(调用(2))\n",
        ),
    ] {
        let pattern = compile(language, "before($ARG_2)");
        let hits = find(&*pattern, path, source);
        assert_eq!(hits.matches.len(), 1, "{language}");
        let hit = &hits.matches[0];
        assert_eq!(&source[hit.range.clone()], "before(调用(2))");
        assert_eq!(&source[hit.captures["ARG_2"].clone()], "调用(2)");
    }
}

#[test]
fn repeat_compares_tree_shape_tokens_and_literals_not_just_source_bytes() {
    let pattern = compile("js", "pair($X, $X)");
    let source = r#"
        pair(a + b, a+b);
        pair(a + b, a-b);
        pair(a, b);
        pair('a b', 'ab');
        pair(foo(), (foo()));
        pair(1, 1, 1);
        // pair(1,1);
        const text = "pair(2, 2)";
        pair(/*comment*/ 2, 2);
    "#;
    let hits = find(&*pattern, "test.js", source);
    assert_eq!(hits.matches.len(), 1);
    let hit = &hits.matches[0];
    assert_eq!(&source[hit.range.clone()], "pair(a + b, a+b)");
    assert_eq!(&source[hit.captures["X"].clone()], "a + b");
}

#[test]
fn punctuation_and_placeholder_spelling_do_not_cause_textual_matches() {
    let source = "fn main() { let name = set(3, _X); set(2, _X); set(1, 1); }";
    let expression = compile("rs", "set($X, _X)");
    let statement = compile("rs", "set($X, _X);");
    assert_eq!(find(&*expression, "main.rs", source).matches.len(), 2);
    let hits = find(&*statement, "main.rs", source);
    assert_eq!(hits.matches.len(), 1);
    assert_eq!(&source[hits.matches[0].range.clone()], "set(2, _X);");
}

#[test]
fn literal_contents_are_exact_and_never_capture_pattern_variables() {
    let pattern = compile("py", "compare($X, $X)");
    let source = "compare(f'{a + b}', f'{a+b}')\ncompare('a', 'a')\n";
    let hits = find(&*pattern, "main.py", source);
    assert_eq!(hits.matches.len(), 1);
    assert_eq!(&source[hits.matches[0].range.clone()], "compare('a', 'a')");
    assert!(TreeSitterAstAnalyzer.compile_ast("py", "f'{$X}'").is_err());
}

#[test]
fn nested_matches_are_preserved_and_limit_is_reported_only_on_overflow() {
    let pattern = compile("ts", "f($X)");
    let source = "f(f(2)); f(3);";
    let path = Path::new("code.ts");
    let cancel = CancellationToken::new();
    let all = pattern.find(path, source, 3, &cancel).unwrap();
    assert!(!all.truncated);
    assert_eq!(all.matches.len(), 3);
    assert_eq!(all.matches[0].range, 0..7);
    assert_eq!(all.matches[1].range, 2..6);
    let some = pattern.find(path, source, 1, &cancel).unwrap();
    assert!(some.truncated);
    assert_eq!(some.matches, all.matches[..1]);
    assert!(pattern.find(path, source, 0, &cancel).unwrap().truncated);
    let none = pattern.find(path, "g(1)", 0, &cancel).unwrap();
    assert!(!none.truncated && none.matches.is_empty());
}

#[test]
fn template_substitutes_once_from_source_and_never_truncates() {
    let pattern = compile("ts", "f($A, $B)");
    let source = "f('$B', π + 1);";
    let hits = find(&*pattern, "test.ts", source);
    let hit = &hits.matches[0];
    let template = pattern.template("g($B, $A, '$$A', $A)").unwrap();
    let expected = "g(π + 1, '$B', '$A', '$B')";
    assert_eq!(
        template.render(source, hit, expected.len()).unwrap(),
        expected
    );
    assert!(template.render(source, hit, expected.len() - 1).is_err());
    assert!(template.render("", hit, 100).is_err());
    assert!(pattern.template("$UNKNOWN").is_err());
    assert!(pattern.template("$A$").is_err());
    assert_eq!(
        pattern
            .template("")
            .unwrap()
            .render(source, hit, 0)
            .unwrap(),
        ""
    );
}

#[test]
fn invalid_patterns_and_wrong_or_broken_sources_fail_closed() {
    for text in [
        "",
        "f(",
        "$X",
        "f($lower)",
        "f($Xyz)",
        "f($1)",
        "f(`${$X}`)",
        "f(name$X)",
        "f(); g();",
        "// endless",
    ] {
        assert!(
            TreeSitterAstAnalyzer.compile_ast("js", text).is_err(),
            "{text}"
        );
    }
    assert!(TreeSitterAstAnalyzer.compile_ast("md", "f($X)").is_err());
    assert!(
        TreeSitterAstAnalyzer
            .compile_ast("js", &"a".repeat(4097))
            .is_err()
    );
    let pattern = compile("ts", "f($X)");
    assert!(!pattern.supports_path(Path::new("main.tsx")));
    let cancel = CancellationToken::new();
    assert!(
        pattern
            .find(Path::new("main.py"), "f(1)", 1, &cancel)
            .is_err()
    );
    let path = Path::new("main.ts");
    assert!(pattern.find(path, "f(1); bad(", 1, &cancel).is_err());
    assert!(
        pattern
            .find(path, &" ".repeat(MAX_AST_ANALYSIS_BYTES + 1), 1, &cancel)
            .is_err()
    );
    cancel.cancel();
    assert!(
        pattern
            .find(path, "f(1)", 1, &cancel)
            .unwrap_err()
            .contains("cancelled")
    );
    let mut matcher = Matcher {
        source: "",
        cancel: &cancel,
        remaining: 0,
    };
    assert!(matcher.visit().unwrap_err().contains("budget"));
}

#[test]
fn rust_semicolonless_statements_and_expressions_match_source() {
    let source = "fn f<'a>(ok: i32, opt: Option<i32>) -> i32 {\n    let a = 1;\n    let s: &'a str = \"$1\";\n    let b = opt.unwrap();\n    opt.unwrap();\n    return ok;\n}\n";

    let let_pat = compile("rs", "let $X = $Y");
    let let_hits = find(&*let_pat, "lib.rs", source);
    assert_eq!(let_hits.matches.len(), 2);
    assert_eq!(&source[let_hits.matches[0].range.clone()], "let a = 1;");
    assert_eq!(&source[let_hits.matches[0].captures["X"].clone()], "a");
    assert_eq!(&source[let_hits.matches[0].captures["Y"].clone()], "1");
    assert_eq!(
        &source[let_hits.matches[1].range.clone()],
        "let b = opt.unwrap();"
    );
    assert_eq!(&source[let_hits.matches[1].captures["X"].clone()], "b");
    assert_eq!(
        &source[let_hits.matches[1].captures["Y"].clone()],
        "opt.unwrap()"
    );

    let ret_pat = compile("rs", "return $X");
    let ret_hits = find(&*ret_pat, "lib.rs", source);
    assert_eq!(ret_hits.matches.len(), 1);
    assert_eq!(&source[ret_hits.matches[0].range.clone()], "return ok");
    assert_eq!(&source[ret_hits.matches[0].captures["X"].clone()], "ok");

    let expr_pat = compile("rs", "$X.unwrap()");
    let expr_hits = find(&*expr_pat, "lib.rs", source);
    assert_eq!(expr_hits.matches.len(), 2);
    for hit in &expr_hits.matches {
        assert_eq!(&source[hit.range.clone()], "opt.unwrap()");
        assert_eq!(&source[hit.captures["X"].clone()], "opt");
    }

    let lifetime_pat = compile("rs", "let $X: &'a str = \"$1\"");
    let lifetime_hits = find(&*lifetime_pat, "lib.rs", source);
    assert_eq!(lifetime_hits.matches.len(), 1);
    assert_eq!(&source[lifetime_hits.matches[0].captures["X"].clone()], "s");
}

#[test]
fn dollars_in_literals_and_regex_match_verbatim_while_code_rejects_invalid() {
    let js_log = compile("js", "console.log(\"$1\")");
    let js_src = "console.log(\"$1\"); console.log(\"_1\");\n";
    let js_hits = find(&*js_log, "app.js", js_src);
    assert_eq!(js_hits.matches.len(), 1);
    assert_eq!(
        &js_src[js_hits.matches[0].range.clone()],
        "console.log(\"$1\")"
    );

    let js_lit_var = compile("ts", "f('$X')");
    let js_lit_src = "f('$X'); f('_X'); f('other');";
    let js_lit_hits = find(&*js_lit_var, "app.ts", js_lit_src);
    assert_eq!(js_lit_hits.matches.len(), 1);
    assert_eq!(&js_lit_src[js_lit_hits.matches[0].range.clone()], "f('$X')");
    assert!(js_lit_hits.matches[0].captures.is_empty());

    let js_regex = compile("js", "s.replace(/$1/g, $X)");
    let js_regex_src = "s.replace(/$1/g, out); s.replace(/_1/g, out);";
    let js_regex_hits = find(&*js_regex, "app.js", js_regex_src);
    assert_eq!(js_regex_hits.matches.len(), 1);
    assert_eq!(
        &js_regex_src[js_regex_hits.matches[0].captures["X"].clone()],
        "out"
    );

    let js_div = compile("js", "$A / $B");
    let js_div_hits = find(&*js_div, "app.js", "const q = num / den;");
    assert_eq!(js_div_hits.matches.len(), 1);
    assert_eq!(
        &"const q = num / den;"[js_div_hits.matches[0].captures["A"].clone()],
        "num"
    );
    assert_eq!(
        &"const q = num / den;"[js_div_hits.matches[0].captures["B"].clone()],
        "den"
    );

    let js_tpl = compile("js", "log(`$1 ${foo}`)");
    let js_tpl_src = "log(`$1 ${foo}`); log(`_1 ${foo}`);";
    let js_tpl_hits = find(&*js_tpl, "app.js", js_tpl_src);
    assert_eq!(js_tpl_hits.matches.len(), 1);
    assert_eq!(
        &js_tpl_src[js_tpl_hits.matches[0].range.clone()],
        "log(`$1 ${foo}`)"
    );

    let py_re = compile("py", "re.match(\"^a$\", $X)");
    let py_src = "re.match(\"^a$\", line)\nre.match(\"^a_\", line)\n";
    let py_hits = find(&*py_re, "main.py", py_src);
    assert_eq!(py_hits.matches.len(), 1);
    assert_eq!(
        &py_src[py_hits.matches[0].range.clone()],
        "re.match(\"^a$\", line)"
    );
    assert_eq!(&py_src[py_hits.matches[0].captures["X"].clone()], "line");

    let py_triple = compile("py", "re.match(r\"\"\"^a$\"\"\", $X)");
    let py_triple_src = "re.match(r\"\"\"^a$\"\"\", val)\nre.match(r\"\"\"^a_\"\"\", val)\n";
    let py_triple_hits = find(&*py_triple, "main.py", py_triple_src);
    assert_eq!(py_triple_hits.matches.len(), 1);
    assert_eq!(
        &py_triple_src[py_triple_hits.matches[0].captures["X"].clone()],
        "val"
    );

    let rs_fmt = compile("rs", "format!(\"$1 {}\", $X)");
    let rs_src = "fn f(v: i32) { let _ = format!(\"$1 {}\", v); let _ = format!(\"_1 {}\", v); }";
    let rs_fmt_hits = find(&*rs_fmt, "lib.rs", rs_src);
    assert_eq!(rs_fmt_hits.matches.len(), 1);
    assert_eq!(
        &rs_src[rs_fmt_hits.matches[0].range.clone()],
        "format!(\"$1 {}\", v)"
    );
    assert_eq!(&rs_src[rs_fmt_hits.matches[0].captures["X"].clone()], "v");

    let rs_raw = compile("rs", "let $X = r#\"$foo\"#");
    let rs_raw_src = "fn f() { let a = r#\"$foo\"#; let b = r#\"_foo\"#; }";
    let rs_raw_hits = find(&*rs_raw, "lib.rs", rs_raw_src);
    assert_eq!(rs_raw_hits.matches.len(), 1);
    assert_eq!(
        &rs_raw_src[rs_raw_hits.matches[0].captures["X"].clone()],
        "a"
    );

    let rs_char = compile("rs", "let $X = '$'");
    let rs_char_src = "fn f() { let c = '$'; let d = '_'; }";
    let rs_char_hits = find(&*rs_char, "lib.rs", rs_char_src);
    assert_eq!(rs_char_hits.matches.len(), 1);
    assert_eq!(
        &rs_char_src[rs_char_hits.matches[0].captures["X"].clone()],
        "c"
    );

    for (lang, bad) in [
        ("js", "f($foo)"),
        ("js", "f($1)"),
        ("py", "f($foo)"),
        ("py", "f($1)"),
        ("rs", "let $foo = 1"),
        ("rs", "let $1 = 1"),
    ] {
        assert!(
            TreeSitterAstAnalyzer.compile_ast(lang, bad).is_err(),
            "{lang}: {bad}"
        );
    }
}
