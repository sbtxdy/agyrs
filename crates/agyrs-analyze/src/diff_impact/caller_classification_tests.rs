use crate::run_diff_impact;
use crate::tests::{TempDirGuard, run_git_sync};
use agyrs_core::ToolRuntimeConfig;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::sync::Arc;

fn commit_base(ws: &TempDirGuard) {
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "base"]);
}

#[tokio::test]
async fn diff_impact_groups_references_and_tracks_let_shadowing_across_blocks() {
    let ws = TempDirGuard::new("impact-reference-kinds");
    let source = r#"pub fn link(n: usize) {}
fn dispatch() {
    let callback = link;
    routes! { "go" => link, }
    link(1);
    {
        let mut link = make_handler();
        let copy = link;
        link(2);
        // } comments cannot end the local scope
        consume(link);
    }
    let before = link; link(3);
    let link = link;
    link(4);
}
"#;
    ws.write("src/lib.rs", source);
    ws.write("src/unknown.rs", "fn unknown() { link(5); }\n");
    commit_base(&ws);
    ws.write("src/lib.rs", &source.replace("n: usize", "n: u64"));
    for engine in [None, Some(agyrs_core::workspace::WorkspaceEngine::global())] {
        let out = run_diff_impact(
            json!({"paths":["src/lib.rs"],"with_callers":true}),
            ws.path(),
            ToolRuntimeConfig::default().with_workspace_engine(engine),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let callers = out.text.split_once("## Impacted Callers").unwrap().1;
        let (direct, rest) = callers.split_once("#### Registrations").unwrap();
        let (registrations, rest) = rest.split_once("#### Function values").unwrap();
        let (values, unresolved) = rest.split_once("#### Unresolved refs").unwrap();
        assert!(
            direct.contains("#### Direct calls")
                && direct.contains("src/lib.rs:5:")
                && direct.contains("src/lib.rs:13:"),
            "{callers}"
        );
        assert!(registrations.contains("src/lib.rs:4:"), "{callers}");
        assert!(
            values.contains("src/lib.rs:3:") && values.contains("src/lib.rs:14:"),
            "{callers}"
        );
        assert!(unresolved.contains("src/unknown.rs:1:"), "{callers}");
        for line in [1, 7, 8, 9, 11, 15] {
            assert!(
                !callers.contains(&format!("src/lib.rs:{line}:")),
                "{callers}"
            );
        }
        assert_eq!(callers.matches("src/lib.rs:13:").count(), 1, "{callers}");
    }
}

#[tokio::test]
async fn diff_impact_uses_staged_owners_for_each_same_named_method() {
    let ws = TempDirGuard::new("impact-member-owners");
    let definitions = r#"struct Alpha<T>(T);
impl<T> Alpha<T> {
    pub fn link(n: usize) {}
    fn refresh() { Self::link(1); }
}
struct Beta;
impl Beta {
    pub fn link(n: usize) {}
    fn refresh() { Self::link(2); }
}
"#;
    ws.write("src/lib.rs", definitions);
    ws.write(
        "src/sites.rs",
        r#"fn send() {
    Alpha::<i32>::link(1);
    Beta::link(2);
    Other::link(3);
    let link = make_handler();
    consume(link);
    let on_send = Beta::link;
    routes! { "route" => Alpha::<i32>::link, }
}
fn link(n: usize) {}
fn call_free() { link(6); }
fn call_module() { self::link(7); }
"#,
    );
    commit_base(&ws);
    ws.write("src/lib.rs", &definitions.replace("n: usize", "n: u64"));
    run_git_sync(ws.path(), &["add", "src/lib.rs"]);
    ws.write("src/sites.rs", "fn worktree() { Beta::link(10); }\n");
    let out = run_diff_impact(
        json!({"staged":true, "with_callers":true}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let callers = out.text.split_once("## Impacted Callers").unwrap().1;
    let (alpha, beta) = callers.split_once("\n### Beta::link ").unwrap();
    assert!(alpha.contains("### Alpha<T>::link "), "{callers}");
    for (group, own, wrong) in [
        (
            alpha,
            ["lib.rs:4:", "sites.rs:2:", "sites.rs:8:"],
            ["lib.rs:9:", "sites.rs:3:", "sites.rs:7:"],
        ),
        (
            beta,
            ["lib.rs:9:", "sites.rs:3:", "sites.rs:7:"],
            ["lib.rs:4:", "sites.rs:2:", "sites.rs:8:"],
        ),
    ] {
        assert!(own.iter().all(|site| group.contains(*site)), "{callers}");
        assert!(wrong.iter().all(|site| !group.contains(*site)), "{callers}");
    }
    assert!(alpha.contains("#### Registrations"), "{callers}");
    assert!(beta.contains("#### Function values"), "{callers}");
    for noise in [
        "worktree",
        "Other::",
        "sites.rs:5:",
        "sites.rs:6:",
        "sites.rs:10:",
        "sites.rs:11:",
        "sites.rs:12:",
        "lib.rs:3:",
        "lib.rs:8:",
    ] {
        assert!(!callers.contains(noise), "{callers}");
    }
}

#[tokio::test]
async fn diff_impact_resolves_type_aliases_from_the_diff_right_side() {
    let ws = TempDirGuard::new("impact-revision-alias");
    let api = "pub struct Alpha;\nimpl Alpha {\n    pub fn link(n: usize) {}\n}\n";
    ws.write("src/api.rs", api);
    ws.write(
        "src/sites.rs",
        "use crate::api::Alpha as Alias;\nfn call() { Alias::link(1); }\nfn unrelated() { Other::link(2); }\n",
    );
    commit_base(&ws);
    ws.write("src/api.rs", &api.replace("n: usize", "n: u64"));
    run_git_sync(ws.path(), &["add", "src/api.rs"]);
    ws.write(
        "src/sites.rs",
        "use crate::api::Other as Alias;\nfn dirty() { Alias::link(3); }\n",
    );
    for args in [
        json!({"staged":true,"with_callers":true}),
        json!({"base":"HEAD~1..HEAD","with_callers":true}),
    ] {
        if args.get("base").is_some() {
            run_git_sync(ws.path(), &["commit", "-qm", "change signature"]);
        }
        let out = run_diff_impact(
            args,
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        let callers = out.text.split_once("## Impacted Callers").unwrap().1;
        assert!(callers.contains("#### Direct calls"), "{callers}");
        assert!(callers.contains("Alias::link(1)"), "{callers}");
        assert!(
            !callers.contains("Other::link") && !callers.contains("dirty"),
            "{callers}"
        );
    }
}

#[tokio::test]
async fn rust_self_paths_require_the_same_file_and_full_inline_module_path() {
    let ws = TempDirGuard::new("impact-inline-self");
    let source = r#"mod outer {
    pub mod api {
        pub fn link(n: usize) {}
        fn call() { self::link(1); }
        fn keep() { let callback = self::link; }
        fn macros() { self::link!(); }
        mod other {
            fn other() { self::link(2); }
        }
    }
}
mod api {
    fn unrelated() { self::link(3); }
}
fn root() { self::link(4); }
"#;
    ws.write("src/lib.rs", source);
    ws.write(
        "src/other.rs",
        "mod outer { mod api { fn unrelated() { self::link(5); } } }\n",
    );
    commit_base(&ws);
    ws.write("src/lib.rs", &source.replace("n: usize", "n: u64"));
    let out = run_diff_impact(
        json!({"with_callers":true}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let callers = out.text.split_once("## Impacted Callers").unwrap().1;
    assert!(callers.contains("### outer::api::link "), "{callers}");
    assert!(
        callers.contains("#### Direct calls\n- src/lib.rs:4:"),
        "{callers}"
    );
    assert!(
        callers.contains("#### Function values\n- src/lib.rs:5:"),
        "{callers}"
    );
    assert_eq!(callers.matches("- src/").count(), 2, "{callers}");
}

#[tokio::test]
async fn diff_impact_keeps_calls_on_the_same_line_as_a_method_declaration() {
    let ws = TempDirGuard::new("impact-inline-method-call");
    let api = "export function link(n: number) { return n; }\n";
    ws.write("api.ts", api);
    ws.write(
        "sites.ts",
        r#"import { link } from './api'; class Other { link() { return link(1) } }
class Empty { link() {} }
abstract class Abstract { link() { return link(2) } }
export default class { link() { return link(3) } }
class Overloaded { link(n: number): number; link(n: number) { return link(n) } }
abstract class WithoutBody { abstract link(): number; }
class Field { link = () => 1; }
class Unicode { /* 中文 */ link() { return link(4) } }
class FieldCall { link = () => link(5); }
class Wrapped { link = (() => 1); }
class Private { #link() {} }
class Suffix { link$() {} }
"#,
    );
    ws.write(
        "aliases.ts",
        r#"import { link as $link, link as cb$ } from './api';
class Empty { $link() {} cb$() {} }
class Calls { $link() { return $link(6) } }
function run() { cb$(7) }
function decoy() { my$link(8); cb$other(9); link$other(10); }
"#,
    );
    commit_base(&ws);
    ws.write("api.ts", &api.replace("number", "string"));
    let out = run_diff_impact(
        json!({"with_callers":true, "max_callers_per_symbol":32}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let callers = out.text.split_once("## Impacted Callers").unwrap().1;
    assert!(!callers.contains("more callers"), "{callers}");
    let direct = callers.split_once("#### Direct calls").unwrap().1;
    let direct = direct.split("#### ").next().unwrap();
    for line in [1, 3, 4, 5, 8, 9] {
        assert!(direct.contains(&format!("- sites.ts:{line}:")), "{callers}");
    }
    assert_eq!(callers.matches("- sites.ts:").count(), 6, "{callers}");
    assert!(direct.contains("- aliases.ts:3:"), "{callers}");
    assert!(direct.contains("- aliases.ts:4:"), "{callers}");
    assert!(!callers.contains("- aliases.ts:2:"), "{callers}");
    assert!(!callers.contains("- aliases.ts:5:"), "{callers}");
}

#[tokio::test]
async fn diff_impact_keeps_initializers_with_nested_semicolons_before_shadowing() {
    let ws = TempDirGuard::new("impact-array-initializer");
    let source = r#"pub fn link(n: u16) {}
fn send() {
    let link: [fn(u8); 1] = [link];
    let after = link;
}
fn pick() {
    let link = choose!(default; link);
    let after = link;
}
"#;
    ws.write("src/lib.rs", source);
    commit_base(&ws);
    ws.write("src/lib.rs", &source.replace("u16", "u8"));
    let out = run_diff_impact(
        json!({"with_callers":true}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let callers = out.text.split_once("## Impacted Callers").unwrap().1;
    assert!(
        callers.contains("#### Function values\n- src/lib.rs:3:"),
        "{callers}"
    );
    assert!(callers.contains("- src/lib.rs:7:"), "{callers}");
    assert_eq!(callers.matches("- src/lib.rs:").count(), 2, "{callers}");
}

#[test]
fn indexed_method_declarations_do_not_hide_calls_in_other_functions() {
    use super::callers::{CallerMatchKind, CallerSource, CallerTarget, scan_callers};
    use crate::identity::SiteKind;
    use std::time::{Duration, Instant};

    let ws = TempDirGuard::new("impact-method-index");
    let mut sites = String::from("\u{feff}");
    for i in 0..512 {
        sites.push_str(&format!(
            "class Other{i} {{ link() {{}} }}\nfunction send{i}() {{ link(); }}\n",
        ));
    }
    sites.push_str("// link()\nconst text = 'link()';\n");
    let target = CallerTarget {
        display_name: "link".into(),
        bare_name: "link".into(),
        match_kind: CallerMatchKind::Call { free: false },
        exported: true,
        source_paths: vec!["src/api.ts".into()],
        def_exclusions: Vec::new(),
        qualified_owner: None,
    };
    let result = scan_callers(
        ws.path(),
        &[target],
        512,
        &TreeSitterAstAnalyzer,
        CallerSource::Snapshot {
            files: vec![("src/sites.ts".into(), sites)],
            partial: false,
        },
        Instant::now() + Duration::from_secs(10),
    );
    assert!(!result.truncated);
    let report = &result.reports[0];
    assert_eq!(report.total_hits, 512);
    for (i, hit) in report.hits.iter().enumerate() {
        assert_eq!(hit.kind, SiteKind::Direct);
        assert_eq!(hit.line, (i + 1) * 2);
    }
}

#[tokio::test]
async fn diff_impact_marks_an_incomplete_reexport_expansion_as_partial() {
    let ws = TempDirGuard::new("impact-reexport-limit");
    ws.write("src/origin.rs", "pub fn link(n: usize) {}\n");
    ws.write("src/bridge.rs", "pub use crate::origin::link;\n");
    ws.write(
        "src/sites.rs",
        "use crate::bridge::link;\nfn call() { link(1); }\n",
    );
    commit_base(&ws);
    ws.write("src/origin.rs", "pub fn link(n: u64) {}\n");
    for count in [256, 257] {
        // Each conditional export is a candidate for the same name.
        let exports: String = (0..count)
            .map(|i| format!("#[cfg(target_os = \"os{i}\")]\npub use crate::origin::link;\n"))
            .collect();
        ws.write("src/bridge.rs", &exports);
        let out = run_diff_impact(
            json!({"paths":["src/origin.rs"],"with_callers":true}),
            ws.path(),
            ToolRuntimeConfig::default(),
            Arc::new(TreeSitterAstAnalyzer),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains("src/sites.rs:2:"),
            "{}",
            out.text
        );
        let metadata = out.structured_content.unwrap();
        assert_eq!(metadata["scan_complete"], count == 256, "{metadata}");
        let reasons = metadata["reasons"].as_array().unwrap();
        assert_eq!(
            reasons.contains(&json!("caller_scan_limit")),
            count > 256,
            "{metadata}"
        );
    }
}

#[tokio::test]
async fn diff_impact_counts_the_per_symbol_cap_across_reference_groups() {
    let ws = TempDirGuard::new("impact-group-cap");
    let src = "pub fn cost(n: u8) {}\nfn call() { cost(1); }\nfn keep() { let cb = cost; }\nroutes! { key => cost, }\n";
    ws.write("src/lib.rs", src);
    commit_base(&ws);
    ws.write("src/lib.rs", &src.replace("n: u8", "n: u16"));
    let out = run_diff_impact(
        json!({"with_callers":true,"max_callers_per_symbol":1}),
        ws.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let callers = out.text.split_once("## Impacted Callers").unwrap().1;
    assert!(
        callers.contains("#### Direct calls\n- src/lib.rs:2:"),
        "{callers}"
    );
    assert!(callers.contains("(+2 more callers)"), "{callers}");
    assert_eq!(callers.matches("- src/lib.rs:").count(), 1);
    let metadata = out.structured_content.unwrap();
    assert_eq!(metadata["scan_complete"], true);
    assert_eq!(metadata["results_omitted"], true);
    assert_eq!(metadata["reasons"], json!(["max_callers_per_symbol"]));
}
