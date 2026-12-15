use super::{parse_tree_for_lang, rust_has_cfg_test, rust_is_test_item};
use crate::tests::{TempWorkspace, block_on, extract};
use crate::{run_quick_outline, run_read_slices};
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::lang::FileLang;
use serde_json::json;

#[test]
fn long_identifiers_survive_extraction_filtering_and_qualified_slices() {
    let prefix = "名称".repeat(50);
    let first = format!("{prefix}First");
    let second = format!("{prefix}Second");
    let owner = format!("{prefix}Owner");
    let source = format!(
        "pub struct {owner};\nimpl {owner} {{\n    fn {first}() {{}}\n    fn {second}() {{}}\n}}\npub use crate::api::{second};\n"
    );
    let symbols = extract("lib.rs", &source);
    assert_eq!(symbols[0].name, owner);
    assert_eq!(symbols[1].name, owner);
    assert_eq!(symbols[1].children[0].name, first);
    assert_eq!(symbols[1].children[1].name, second);
    assert_eq!(symbols[2].name, format!("crate::api::{second}"));
    for (path, source) in [
        ("api.ts", format!("export function {second}() {{}}")),
        ("api.py", format!("def {second}():\n    pass\n")),
        ("api.go", format!("package api\nfunc {second}() {{}}\n")),
    ] {
        assert_eq!(extract(path, &source)[0].name, second, "{path}");
    }

    let ws = TempWorkspace::new("long-identifiers");
    ws.write("lib.rs", &source);
    let qualified = format!("{owner}::{second}");
    let slices = block_on(run_read_slices(
        json!({"slices":[{"path":"lib.rs", "symbol":qualified}]}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!slices.is_error, "{}", slices.text);
    assert!(
        slices.text.contains(&format!("fn {second}()")),
        "{}",
        slices.text
    );
    assert!(!slices.text.contains(&first), "{}", slices.text);
    let outline = block_on(run_quick_outline(
        json!({"paths":["lib.rs"],"symbols":[qualified]}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!outline.is_error, "{}", outline.text);
    assert!(
        outline.text.contains("Second") && outline.text.contains("..."),
        "{}",
        outline.text
    );
    assert!(!outline.text.contains("First"), "{}", outline.text);
    let names = block_on(run_quick_outline(
        json!({"paths":["lib.rs"],"view":"names","kinds":"fn"}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(
        names.text.contains("First") && names.text.contains("Second"),
        "{}",
        names.text
    );
}

#[test]
fn rust_test_items_share_attribute_walk_and_inherit_test_only_scopes() {
    let source = r#"
#[test] fn plain() {}
#[tokio::test(flavor = "current_thread")] async fn async_case() {}
#[rstest] fn table() {}
#[tokio::test_helper] fn normal() {}
#[cfg(not(test))] fn production() {}
#[cfg(any(test, feature = "extra"))] fn shared() {}
#[allow(unused)]
#[allow(unreachable_code)]
#[cfg(all(unix,
          test))]
// Keep scanning past comments and truncated display metadata.
mod checks { impl Registry { pub fn open() {} } }
"#;
    let tree = parse_tree_for_lang(FileLang::Rust, source).expect("Rust tree");
    let root = tree.root_node();
    let mut cursor = root.walk();
    let flags: Vec<_> = root
        .named_children(&mut cursor)
        .filter(|node| matches!(node.kind(), "function_item" | "mod_item"))
        .map(|node| {
            (
                rust_has_cfg_test(node, source.as_bytes()),
                rust_is_test_item(node, source.as_bytes()),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            (false, true),
            (false, true),
            (false, true),
            (false, false),
            (false, false),
            (false, false),
            (true, true),
        ]
    );
    let symbols = extract("lib.rs", source);
    assert_eq!(
        symbols
            .iter()
            .map(|sym| sym.inline_test)
            .collect::<Vec<_>>(),
        [true, true, true, false, false, false, true]
    );
    let method = &symbols[6].children[0].children[0];
    assert!(method.inline_test && !method.exported);
}
