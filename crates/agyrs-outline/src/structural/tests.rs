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
        "f('$X')",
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
