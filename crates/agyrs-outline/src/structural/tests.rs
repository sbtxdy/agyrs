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
fn grammar_profile_distinguishes_unsupported_languages_from_missing_parsers() {
    for language in ["php", "ruby", "md"] {
        let Err(message) = TreeSitterAstAnalyzer.compile_ast(language, "f($X)") else {
            panic!("unexpected AST support for {language}");
        };
        assert!(
            message.starts_with("unsupported AST language;"),
            "{message}"
        );
        assert!(
            !message.contains("slim") && !message.contains("omitted"),
            "{message}"
        );
        assert_eq!(
            message.contains(", cs,"),
            cfg!(feature = "full"),
            "{message}"
        );
    }
    for language in ["c#", "cs", "csharp"] {
        let result = TreeSitterAstAnalyzer.compile_ast(language, "f($X)");
        assert_eq!(result.is_ok(), cfg!(feature = "full"));
        if let Err(message) = result {
            assert_eq!(message, agyrs_core::lang::grammar_unavailable("c-sharp"));
        }
    }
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
    assert_eq!(hits.matches.len(), 2);
    assert_eq!(
        &source[hits.matches[1].range.clone()],
        "pair(/*comment*/ 2, 2)"
    );
    assert_eq!(&source[hits.matches[1].captures["X"].clone()], "2");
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

#[test]
fn linked_grammars_match_expressions_and_keep_native_shell_variables() {
    for (lang, path, pattern, source, expected, arg) in [
        (
            "go",
            "main.go",
            "before($X)",
            "package demo\nfunc f() { before(other(2)) }\n",
            "before(other(2))",
            "other(2)",
        ),
        (
            "c",
            "api.h",
            "before($X)",
            "void f(void) { before(other(2)); }",
            "before(other(2))",
            "other(2)",
        ),
        (
            "cpp",
            "main.cpp",
            "before($X)",
            "int main() { before(other(2)); }",
            "before(other(2))",
            "other(2)",
        ),
        #[cfg(feature = "full")]
        (
            "cs",
            "Main.cs",
            "before($X)",
            "class A { void F() { before(other(2)); } }",
            "before(other(2))",
            "other(2)",
        ),
        (
            "java",
            "Demo.java",
            "before($X)",
            "class Demo { void f() { before(other(2)); } }",
            "before(other(2))",
            "other(2)",
        ),
        (
            "ps1",
            "run.psm1",
            "Write-Host $X",
            "function Test-Run { Write-Host $value }\n",
            "Write-Host $value",
            "$value",
        ),
        (
            "bash",
            "main.sh",
            "echo $X",
            "# echo no\necho $value\n",
            "echo $value",
            "$value",
        ),
    ] {
        let pattern = compile(lang, pattern);
        let result = find(&*pattern, path, source);
        assert_eq!(result.matches.len(), 1, "{lang}: {result:?}");
        let hit = &result.matches[0];
        assert_eq!(&source[hit.range.clone()], expected, "{lang}");
        assert_eq!(&source[hit.captures["X"].clone()], arg, "{lang}");
    }
    for (lang, path, pattern, source) in [
        (
            "powershell",
            "a.ps1",
            "Write-Host $env:PATH",
            "Write-Host $env:TEMP\nWrite-Host $env:PATH\n",
        ),
        (
            "ps1",
            "a.ps1",
            "Write-Host $path",
            "Write-Host $other\nWrite-Host $path\n",
        ),
        ("sh", "a.bash", "echo $HOME", "echo $other\necho $HOME\n"),
        ("sh", "a.sh", r"echo \$X", "echo $X\necho \\$X\n"),
        (
            "ps1",
            "a.ps1",
            "Write-Host $_.Name",
            "Write-Host $other.Name\nWrite-Host $_.Name\n",
        ),
        ("bash", "a.sh", "echo '$X'", "echo '$X'\necho '$Y'\n"),
        (
            "go",
            "a.go",
            "log(`$X`)",
            "package p\nfunc f() { log(`$X`); log(`$Y`) }\n",
        ),
    ] {
        let result = find(&*compile(lang, pattern), path, source);
        assert_eq!(result.matches.len(), 1, "{lang}: {result:?}");
        assert_eq!(&source[result.matches[0].range.clone()], pattern);
        assert!(result.matches[0].captures.is_empty());
    }
}

#[test]
fn comments_are_trivia_in_patterns_repeats_and_literal_prefilters() {
    let pattern = compile(
        "js",
        "/* not_a_required_token */ pair(/* ignored $BAD */ $X, $X)",
    );
    assert_eq!(pattern.required_literal(), Some("pair"));
    let source = "pair(a /* c */ + b, a+b); pair(a+b, a-b); pair(1, /* no value */ 2);";
    let hits = find(&*pattern, "test.js", source);
    assert_eq!(hits.matches.len(), 1);
    assert_eq!(
        &source[hits.matches[0].captures["X"].clone()],
        "a /* c */ + b"
    );
    let empty = compile("js", "f(/* comment */)");
    assert_eq!(
        find(&*empty, "test.js", "f();f(1);f(/*a*/);").matches.len(),
        2
    );
    let literal = compile("js", "f('/*literal*/')");
    assert_eq!(
        find(&*literal, "test.js", "f('');f('/*literal*/');")
            .matches
            .len(),
        1
    );
    for (language, path, text) in [
        ("js", "test.js", "const x = pair(a, a);"),
        ("rs", "test.rs", "fn f() { let x = pair(a, a); }"),
        ("go", "test.go", "package p\nfunc f() { x := pair(a, a) }\n"),
    ] {
        let pattern = compile(language, "pair($X, $X) // ignored $NAME");
        let hits = find(&*pattern, path, text);
        assert_eq!(hits.matches.len(), 1, "{language}: {hits:?}");
        assert_eq!(&text[hits.matches[0].range.clone()], "pair(a, a)");
    }
}

#[test]
fn cpp_block_context_preserves_offsets_and_rejects_extra_syntax() {
    let pattern = compile("cpp", "std::cout << $X // ignored");
    let text = "void print() { std::cout << value; }";
    let hits = find(&*pattern, "main.cpp", text);
    assert_eq!(hits.matches.len(), 1);
    assert_eq!(&text[hits.matches[0].range.clone()], "std::cout << value");
    assert_eq!(&text[hits.matches[0].captures["X"].clone()], "value");
    for (lang, pattern) in [("cpp", "std::cout << $X; second();"), ("bash", "echo $X &")] {
        assert!(TreeSitterAstAnalyzer.compile_ast(lang, pattern).is_err());
    }
}

#[test]
fn wildcards_and_variadic_lists_keep_ranges_and_template_escapes() {
    let pattern = compile("ts", "wrap($_, $$$ARGS, $_)");
    let source = "wrap(a, b); wrap(1, 中文, /* middle */ g(2,3), last); wrap(1);";
    let hits = find(&*pattern, "a.ts", source);
    assert_eq!(hits.matches.len(), 2);
    let first = &hits.matches[0];
    assert!(first.captures["ARGS"].is_empty());
    let last = &hits.matches[1];
    assert_eq!(last.captures.len(), 1);
    assert_eq!(
        &source[last.captures["ARGS"].clone()],
        "中文, /* middle */ g(2,3)"
    );
    let template = pattern.template("next($$$ARGS, '$$literal')").unwrap();
    assert_eq!(
        template.render(source, last, 100).unwrap(),
        "next(中文, /* middle */ g(2,3), '$literal')"
    );
    assert!(pattern.template("$_").is_err());
    assert!(template.render(source, last, 10).is_err());
    let single = compile("js", "f($X)");
    let hit = find(&*single, "a.js", "f(x)");
    assert_eq!(
        single
            .template("$$$X")
            .unwrap()
            .render("f(x)", &hit.matches[0], 2)
            .unwrap(),
        "$x"
    );
    for invalid in [
        "$_",
        "$$$ARGS",
        "f($$ARGS)",
        "f($$$)",
        "f($X,$$$X)",
        "f(1 + $$$ARGS)",
    ] {
        assert!(
            TreeSitterAstAnalyzer.compile_ast("js", invalid).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn macro_spreads_preserve_fixed_punctuation_and_only_elide_empty_separators() {
    let pattern = compile("rs", "route!(left, right, $$$REST)");
    let source = "fn f() { route!(left right, x); route!(left, right x); route!(left, right); route!(left, right, x+y, f(a,b)); }";
    let hits = find(&*pattern, "a.rs", source);
    assert_eq!(hits.matches.len(), 2);
    assert!(hits.matches[0].captures["REST"].is_empty());
    let hit = &hits.matches[1];
    assert_eq!(&source[hit.captures["REST"].clone()], "x+y, f(a,b)");
    let template = pattern.template("routed!($$$REST)").unwrap();
    assert_eq!(
        template.render(source, hit, 100).unwrap(),
        "routed!(x+y, f(a,b))"
    );

    let leading = compile("rs", "route!($$$HEAD, right)");
    let source = "fn f() { route!(left right); route!(right); route!(a+b, right); }";
    let hits = find(&*leading, "a.rs", source);
    assert_eq!(hits.matches.len(), 2);
    assert!(hits.matches[0].captures["HEAD"].is_empty());
    assert_eq!(&source[hits.matches[1].captures["HEAD"].clone()], "a+b");

    let middle = compile("rs", "route!(left, $$$MID, right)");
    let source = "fn f() { route!(left right); route!(left, right); route!(left, a, right); }";
    let hits = find(&*middle, "a.rs", source);
    assert_eq!(hits.matches.len(), 2);
    assert!(hits.matches[0].captures["MID"].is_empty());
    assert_eq!(&source[hits.matches[1].captures["MID"].clone()], "a");

    let repeated = compile("rs", "route!($$$A, pivot, $$$A)");
    let source =
        "fn f() { route!(pivot); route!(a,b,pivot,a,b); route!(a b,pivot,a,b); route!(a,pivot); }";
    let hits = find(&*repeated, "a.rs", source);
    assert_eq!(hits.matches.len(), 2);
    assert!(hits.matches[0].captures["A"].is_empty());
    assert_eq!(&source[hits.matches[1].captures["A"].clone()], "a,b");
}

#[test]
fn variadics_handle_empty_repeated_nested_and_wrapped_lists() {
    for (lang, path, pattern, source) in [
        (
            "rust",
            "a.rs",
            "log($$$ARGS)",
            "fn f() { log(); log(1, 2); }",
        ),
        ("python", "a.py", "log($$$ARGS)", "log()\nlog(1, 2)\n"),
        (
            "go",
            "a.go",
            "log($$$ARGS)",
            "package p\nfunc f() { log(); log(1, 2) }\n",
        ),
        #[cfg(feature = "full")]
        (
            "cs",
            "a.cs",
            "log($$$ARGS)",
            "class A { void F() { log(); log(1, 2); } }",
        ),
        ("bash", "a.sh", "log $$$ARGS", "log\nlog 1 2\n"),
        (
            "ps1",
            "a.ps1",
            "Write-Host $$$ARGS",
            "Write-Host\nWrite-Host 1 2\n",
        ),
    ] {
        let hits = find(&*compile(lang, pattern), path, source);
        assert_eq!(hits.matches.len(), 2, "{lang}: {hits:?}");
        assert!(hits.matches[0].captures["ARGS"].is_empty());
        let expected = if matches!(lang, "bash" | "ps1") {
            "1 2"
        } else {
            "1, 2"
        };
        assert_eq!(
            &source[hits.matches[1].captures["ARGS"].clone()],
            expected,
            "{lang}"
        );
    }
    let pattern = compile("js", "pair(f($$$A), g($$$A))");
    let source = "pair(f(a,b+c),g(a, b /*t*/ + c));pair(f(),g());pair(f(1),g(2));pair(f(1),g());";
    assert_eq!(find(&*pattern, "a.js", source).matches.len(), 2);
    let pattern = compile("js", "split($$$LEFT, marker, $$$RIGHT)");
    let source = "split(1, 2, marker, other(3));";
    let hits = find(&*pattern, "a.js", source);
    assert_eq!(&source[hits.matches[0].captures["LEFT"].clone()], "1, 2");
    assert_eq!(
        &source[hits.matches[0].captures["RIGHT"].clone()],
        "other(3)"
    );
    let pattern = compile("js", "[1, $$$REST]");
    let hits = find(&*pattern, "a.js", "[1]; [1, 2, 3]; [1,,3]; [,1];");
    assert_eq!(hits.matches.len(), 2);
    let pattern = compile("rs", "log!($$$ARGS)");
    let source = "fn f() { log!(a + b, f(3)); }";
    let hits = find(&*pattern, "a.rs", source);
    assert_eq!(
        &source[hits.matches[0].captures["ARGS"].clone()],
        "a + b, f(3)"
    );
    let pattern = compile("ts", "function f($$$ARGS) { return 0; }");
    let source = "function f(x:number, ...rest:any[]) { return 0; }";
    let hits = find(&*pattern, "a.ts", source);
    assert_eq!(
        &source[hits.matches[0].captures["ARGS"].clone()],
        "x:number, ...rest:any[]"
    );
}

#[test]
fn syntax_verdict_is_shared_across_hits_misses_and_modes_but_not_languages() {
    use super::SOURCE_PARSES;
    use agyrs_core::structural::{StructuralMode, StructuralSource};
    use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
    let hit = compile("js", "sameRevision($X)");
    let miss = compile("js", "anotherName($X)");
    let cancel = CancellationToken::new();
    let path = Path::new("revision.js");
    let text = "sameRevision(42);";
    let fp = FileFingerprint {
        len: text.len() as u64,
        mtime_ns: 17,
    };
    let version = (fp, FileChangeStamp::default());
    let valid = StructuralSource::new(path, text, version);
    let broken = StructuralSource::new(path, "sameRevision(42(;", version);
    let start = SOURCE_PARSES.get();
    assert_eq!(
        miss.scan(&valid, StructuralMode::Validate, &cancel)
            .unwrap()
            .count,
        0
    );
    assert_eq!(
        hit.scan(&valid, StructuralMode::Count, &cancel)
            .unwrap()
            .count,
        1
    );
    assert_eq!(hit.find(path, text, 1, &cancel).unwrap().matches.len(), 1);
    assert_eq!(SOURCE_PARSES.get() - start, 1);
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        hit.scan(&valid, StructuralMode::Exists, &cancelled)
            .unwrap_err()
            .contains("cancelled")
    );
    let problem = hit
        .scan(&broken, StructuralMode::Content(1), &cancel)
        .unwrap_err();
    assert!(problem.contains("syntax error"));
    assert_eq!(
        miss.scan(&broken, StructuralMode::Validate, &cancel)
            .unwrap_err(),
        problem
    );
    assert_eq!(
        miss.scan(&broken, StructuralMode::Count, &cancel)
            .unwrap_err(),
        problem
    );
    assert_eq!(
        hit.scan(&valid, StructuralMode::Exists, &cancel)
            .unwrap()
            .count,
        1
    );
    assert_eq!(SOURCE_PARSES.get() - start, 2);
    let py = compile("py", "sameRevision($X)");
    assert_eq!(find(&*py, "revision.py", text).matches.len(), 1);
    assert_eq!(SOURCE_PARSES.get() - start, 3);
}

#[test]
fn concurrent_queries_share_a_parse_and_cancelled_attempts_leave_no_verdict() {
    use super::SOURCE_PARSES;
    let pattern = compile("js", "concurrentSnapshot($X)");
    let path = Path::new("many.js");
    let text = "concurrentSnapshot(74125);";
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(pattern.find(path, text, 1, &cancel).is_err());
    let parsed = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let start = SOURCE_PARSES.get();
                    assert_eq!(find(&*pattern, "many.js", text).matches.len(), 1);
                    SOURCE_PARSES.get() - start
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .sum::<usize>()
    });
    assert_eq!(parsed, 1);
}

#[test]
fn large_tree_is_pinned_for_the_batch_and_only_its_verdict_survives_eviction() {
    use super::SOURCE_PARSES;
    use agyrs_core::structural::{StructuralMode, StructuralSource};
    let path = Path::new("large.js");
    let text = "largeBatch(75);\n".repeat(17_000);
    let cancel = CancellationToken::new();
    let hit = compile("js", "largeBatch($X)");
    let miss = compile("js", "anotherTarget($X)");
    let start = SOURCE_PARSES.get();
    {
        let source = StructuralSource::verbatim(path, &text);
        miss.scan(&source, StructuralMode::Validate, &cancel)
            .unwrap();
        let count = hit.scan(&source, StructuralMode::Count, &cancel).unwrap();
        assert_eq!(count.count, super::MAX_MATCHES);
        assert!(count.hits.truncated && count.hits.matches.is_empty());
        let first = hit.scan(&source, StructuralMode::Exists, &cancel).unwrap();
        assert_eq!(first.count, 1);
        assert_eq!(SOURCE_PARSES.get() - start, 1);
    }
    assert!(find(&*miss, "large.js", &text).matches.is_empty());
    assert_eq!(SOURCE_PARSES.get() - start, 1);
    assert_eq!(hit.find(path, &text, 1, &cancel).unwrap().matches.len(), 1);
    assert_eq!(SOURCE_PARSES.get() - start, 2);
}

#[test]
fn repeated_metavariables_match_across_wrapped_argument_sites() {
    #[cfg(feature = "full")]
    {
        let cs = compile("cs", "$X = Foo($X)");
        let cs_source =
            "class T { void M(int a, int b) { a = Foo(a); a = Foo(b); a = Foo(ref a); } }";
        let cs_hits = find(&*cs, "Test.cs", cs_source);
        assert_eq!(cs_hits.matches.len(), 1, "{:?}", cs_hits.matches);
        assert_eq!(&cs_source[cs_hits.matches[0].range.clone()], "a = Foo(a)");
        assert_eq!(&cs_source[cs_hits.matches[0].captures["X"].clone()], "a");
    }

    let ps = compile("ps1", "if ($X) { Write-Host $X }");
    let ps_source = "if ($msg) { Write-Host $msg }\nif ($msg) { Write-Host $other }\n";
    let ps_hits = find(&*ps, "script.ps1", ps_source);
    assert_eq!(ps_hits.matches.len(), 1, "{:?}", ps_hits.matches);
    assert_eq!(
        &ps_source[ps_hits.matches[0].range.clone()],
        "if ($msg) { Write-Host $msg }"
    );
    assert_eq!(&ps_source[ps_hits.matches[0].captures["X"].clone()], "$msg");
}
