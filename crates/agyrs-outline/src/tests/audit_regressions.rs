//! Regression tests for signature decl_line anchoring, nested containers,
//! decorator/annotation/template decl_line, Go const/generic receiver,
//! JS/TS destructured/aliased/CJS exports, slash-filter path literals, and Rust `::std::` filtering.

use super::{TempWorkspace, block_on, extract};
use crate::{OutlineRuntimeConfig, TreeSitterAstAnalyzer, run_quick_outline};
use agyrs_core::AstAnalyzer;
use serde_json::json;
use std::path::Path;

#[test]
fn rust_cfg_attr_before_long_doc_block_preserves_signature_and_doc_summary() {
    let mut rs_src = String::from("#[cfg(unix)]\n");
    for i in 1..=25 {
        rs_src.push_str(&format!("/// Doc detail line {i}.\n"));
    }
    rs_src.push_str(
        "#[inline]\npub fn run_platform(\n    path: &str,\n    strict: bool,\n) -> Result<usize, String> {\n    let hidden_body = path.len();\n    if strict && hidden_body == 0 {\n        Err(\"empty\".to_string())\n    } else {\n        Ok(hidden_body)\n    }\n}\n",
    );

    let syms = extract("platform.rs", &rs_src);
    assert_eq!(syms.len(), 1);
    assert_eq!(syms[0].start_line, 1);
    assert_eq!(syms[0].decl_line, 28);

    let ws = TempWorkspace::new("rust_cfg_long_doc_sig");
    ws.write("platform.rs", &rs_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["platform.rs"], "signatures": true }),
        &ws.dir,
        OutlineRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("/// Doc detail line 1."), "{}", out.text);
    assert!(out.text.contains("/// ..."), "{}", out.text);
    assert!(out.text.contains("/// Doc detail line 25."), "{}", out.text);
    assert!(
        !out.text.contains("/// Doc detail line 15."),
        "25-line doc block should be summarized:\n{}",
        out.text
    );
    assert!(
        out.text.contains("pub fn run_platform(")
            && out.text.contains(") -> Result<usize, String>"),
        "signature header dropped behind long doc block:\n{}",
        out.text
    );
    assert!(!out.text.contains("hidden_body"), "{}", out.text);
}

#[test]
fn nested_containers_extract_items_in_rust_mod_ts_namespace_and_python_classes() {
    let rs_src = "\
mod inner {
    pub struct S {
        pub id: u32,
    }
    impl S {
        pub fn m(&self) -> u32 {
            fn local_helper() -> u32 {
                1
            }
            self.id + local_helper()
        }
    }
}
";
    let rs = extract("nested.rs", rs_src);
    assert_eq!(rs.len(), 1);
    assert_eq!((rs[0].kind.as_str(), rs[0].name.as_str()), ("mod", "inner"));
    assert!(
        rs[0]
            .children
            .iter()
            .any(|s| s.kind == "struct" && s.name == "S")
    );
    let impl_s = rs[0]
        .children
        .iter()
        .find(|s| s.kind == "impl" && s.name == "S")
        .expect("impl S inside mod inner");
    assert!(
        impl_s
            .children
            .iter()
            .any(|s| s.kind == "fn" && s.name == "m" && s.exported)
    );
    assert!(
        !impl_s.children.iter().any(|s| s.name == "local_helper"),
        "function-local fn must not be emitted: {:?}",
        impl_s.children
    );

    let ts_src = "\
export namespace Api {
  export class Client {
    public get(id: string) {
      const localFn = () => id;
      return localFn();
    }
    private secret() {}
  }
}
";
    let ts = extract("api.ts", ts_src);
    assert_eq!(ts.len(), 1);
    assert_eq!(
        (ts[0].kind.as_str(), ts[0].name.as_str()),
        ("namespace", "Api")
    );
    let client = ts[0]
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Client")
        .expect("class Client inside namespace Api");
    assert!(
        client
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "get" && m.exported)
    );
    assert!(
        client
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "secret" && !m.exported)
    );
    assert!(
        !client.children.iter().any(|m| m.name == "localFn"),
        "method-local arrow must not be emitted: {:?}",
        client.children
    );

    let py_src = "\
class Outer:
    class Inner:
        def run(self):
            def local_step():
                return 1
            return local_step()

        def _hidden(self):
            pass
";
    let py = extract("nested.py", py_src);
    assert_eq!(py.len(), 1);
    assert_eq!(
        (py[0].kind.as_str(), py[0].name.as_str()),
        ("class", "Outer")
    );
    let inner = py[0]
        .children
        .iter()
        .find(|s| s.kind == "class" && s.name == "Inner")
        .expect("nested class Inner");
    assert!(
        inner
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "run" && m.exported)
    );
    assert!(
        inner
            .children
            .iter()
            .any(|m| m.kind == "method" && m.name == "_hidden" && !m.exported)
    );
    assert!(
        !inner.children.iter().any(|m| m.name == "local_step"),
        "method-local def must not be emitted: {:?}",
        inner.children
    );
}

#[test]
fn decl_line_points_to_declaration_for_decorated_annotated_and_templated_symbols() {
    let ts_src = "\
@Controller('app')
class App {
  @Get('/ping')
  fetch() {
    return 1;
  }
  @Bind()
  onClick = () => 2;
}
";
    let ts = extract("app.ts", ts_src);
    assert_eq!(ts.len(), 1);
    assert_eq!((ts[0].start_line, ts[0].decl_line), (1, 2));
    let fetch = ts[0]
        .children
        .iter()
        .find(|m| m.name == "fetch")
        .expect("fetch");
    assert_eq!((fetch.start_line, fetch.decl_line), (3, 4));
    let on_click = ts[0]
        .children
        .iter()
        .find(|m| m.name == "onClick")
        .expect("onClick");
    assert_eq!((on_click.start_line, on_click.decl_line), (7, 8));

    let js_src = "\
@Track()
class Box {
  @Memo()
  render() {
    return 1;
  }
}
";
    let js = extract("box.js", js_src);
    assert_eq!((js[0].start_line, js[0].decl_line), (1, 2));
    assert_eq!(
        (js[0].children[0].start_line, js[0].children[0].decl_line),
        (3, 4)
    );

    let java_src = "\
@Service
public class UserService {
    @Override
    public void save() {}
}

@FunctionalInterface
public interface Mapper<T, R> {
    R map(T input);
}

@Deprecated
public record UserDto(String id) {}
";
    let java = extract("UserService.java", java_src);
    let user_svc = java
        .iter()
        .find(|s| s.name == "UserService")
        .expect("UserService");
    assert_eq!((user_svc.start_line, user_svc.decl_line), (1, 2));
    let save = user_svc
        .children
        .iter()
        .find(|m| m.name == "save")
        .expect("save");
    assert_eq!((save.start_line, save.decl_line), (3, 4));
    let mapper = java.iter().find(|s| s.name == "Mapper").expect("Mapper");
    assert_eq!((mapper.start_line, mapper.decl_line), (7, 8));
    let user_dto = java.iter().find(|s| s.name == "UserDto").expect("UserDto");
    assert_eq!((user_dto.start_line, user_dto.decl_line), (12, 13));

    let cs_src = "\
[ApiController]
public class ItemsController {
    [HttpGet]
    public void Bar() {}

    [JsonIgnore]
    public int Count { get; set; }
}

[Serializable]
public record Order(int Id);
";
    let cs = extract("ItemsController.cs", cs_src);
    let ctrl = cs
        .iter()
        .find(|s| s.name == "ItemsController")
        .expect("ItemsController");
    assert_eq!((ctrl.start_line, ctrl.decl_line), (1, 2));
    let bar = ctrl.children.iter().find(|m| m.name == "Bar").expect("Bar");
    assert_eq!((bar.start_line, bar.decl_line), (3, 4));
    let count = ctrl
        .children
        .iter()
        .find(|m| m.name == "Count")
        .expect("Count");
    assert_eq!((count.start_line, count.decl_line), (6, 7));
    let order = cs.iter().find(|s| s.name == "Order").expect("Order");
    assert_eq!((order.start_line, order.decl_line), (10, 11));

    let cpp_src = "\
template <typename T>
class Box {
public:
    template <typename U>
    U convert(T v) {
        return static_cast<U>(v);
    }
};

template <typename T>
T add(T a, T b) {
    return a + b;
}

template <typename T>
using List = Box<T>;
";
    let cpp = extract("box.hpp", cpp_src);
    let cpp_box = cpp
        .iter()
        .find(|s| s.kind == "class" && s.name == "Box")
        .expect("Box");
    assert_eq!((cpp_box.start_line, cpp_box.decl_line), (1, 2));
    let convert = cpp_box
        .children
        .iter()
        .find(|m| m.name == "convert")
        .expect("convert");
    assert_eq!((convert.start_line, convert.decl_line), (4, 5));
    let add = cpp
        .iter()
        .find(|s| s.kind == "function" && s.name == "add")
        .expect("add");
    assert_eq!((add.start_line, add.decl_line), (10, 11));
    let list = cpp
        .iter()
        .find(|s| s.kind == "type" && s.name == "List")
        .expect("List");
    assert_eq!((list.start_line, list.decl_line), (15, 16));
}

#[test]
fn go_const_multi_name_blank_skip_and_generic_receiver_filter() {
    let go_src = "\
package cache

const (
    _ = iota
    Alpha, beta = 1, 2
    Gamma = 3
)

type Cache[K comparable, V any] struct {
    items map[K]V
}

func (c *Cache[K, V]) Get(key K) (V, bool) {
    v, ok := c.items[key]
    return v, ok
}
";
    let syms = extract("cache.go", go_src);
    assert!(
        syms.iter()
            .any(|s| s.kind == "const" && s.name == "Alpha" && s.exported)
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "const" && s.name == "beta" && !s.exported)
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "const" && s.name == "Gamma" && s.exported)
    );
    assert!(
        !syms.iter().any(|s| s.name == "_"),
        "blank const `_` must be skipped: {syms:?}"
    );

    let ws = TempWorkspace::new("go_generic_recv");
    ws.write("cache.go", go_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["cache.go"], "filter": "Cache.Get" }),
        &ws.dir,
        OutlineRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Get"),
        "Cache.Get should match generic receiver:\n{}",
        out.text
    );
    assert!(!out.text.contains("Alpha"), "{}", out.text);
}

#[test]
fn js_ts_destructured_exports_aliased_exports_bracket_cjs_and_cjs_class_kind() {
    let ts_src = "\
const obj = { a: 1, b: 2, nested: { c: 3 } };
export const { a, b: renamedB, nested: { c } } = obj;
export const [first, second] = [1, 2];
const { localOnly } = obj;

function internal() { return 1; }
class InternalCls {}
export { internal as publicApi, InternalCls as PublicCls };
";
    let ts = extract("exports.ts", ts_src);
    for expected in ["a", "renamedB", "c", "first", "second"] {
        assert!(
            ts.iter()
                .any(|s| s.kind == "const" && s.name == expected && s.exported),
            "missing exported destructured const {expected}: {ts:?}"
        );
    }
    assert!(
        !ts.iter().any(|s| s.name == "b"),
        "property key `b` must not emit binding: {ts:?}"
    );
    assert!(
        !ts.iter().any(|s| s.name == "localOnly"),
        "unexported destructuring leaked: {ts:?}"
    );
    assert!(
        ts.iter().any(|s| {
            s.kind == "function"
                && s.name == "publicApi"
                && s.exported
                && s.detail.as_deref() == Some("alias of internal")
        }),
        "missing renamed function export `publicApi`: {ts:?}"
    );
    assert!(
        ts.iter().any(|s| {
            s.kind == "class"
                && s.name == "PublicCls"
                && s.exported
                && s.detail.as_deref() == Some("alias of InternalCls")
        }),
        "missing renamed class export `PublicCls`: {ts:?}"
    );

    let cjs_src = "\
class Worker {
  run() {}
}
const Builder = class {
  build() {}
};
exports['k'] = () => 1;
exports[\"doubleKey\"] = 42;
module.exports['Service'] = Worker;
exports.PublicWorker = Worker;
exports.PublicBuilder = Builder;
";
    let cjs = extract("cjs.js", cjs_src);
    assert!(
        cjs.iter()
            .any(|s| s.kind == "function" && s.name == "k" && s.exported)
    );
    assert!(
        cjs.iter()
            .any(|s| s.kind == "const" && s.name == "doubleKey" && s.exported)
    );
    assert!(
        cjs.iter()
            .any(|s| s.kind == "class" && s.name == "Service" && s.exported)
    );
    assert!(
        cjs.iter()
            .any(|s| s.kind == "class" && s.name == "PublicWorker" && s.exported)
    );
    assert!(
        cjs.iter()
            .any(|s| s.kind == "class" && s.name == "PublicBuilder" && s.exported)
    );

    let cjs_expr_cls = extract(
        "widget.js",
        "const Widget = class {\n  ping() {}\n};\nmodule.exports = Widget;\n",
    );
    assert_eq!(cjs_expr_cls.len(), 1);
    assert_eq!(
        (cjs_expr_cls[0].kind.as_str(), cjs_expr_cls[0].name.as_str()),
        ("class", "Widget")
    );
    assert!(cjs_expr_cls[0].exported);
    assert!(
        cjs_expr_cls[0]
            .children
            .iter()
            .any(|m| m.name == "ping" && m.exported)
    );
}

#[test]
fn filter_treats_path_literals_as_substring_and_slash_regex_as_regex() {
    let ws = TempWorkspace::new("filter_path_vs_regex");
    ws.write(
        "routes.md",
        "# Route /api/ui\n# Route /v1/users/list\n# Route /v1/users/ui\n# getUser\n# GET_ALL\n# setUser\n",
    );
    let cfg = OutlineRuntimeConfig::default();

    let api_ui = block_on(run_quick_outline(
        json!({ "paths": ["routes.md"], "filter": "/api/ui" }),
        &ws.dir,
        cfg,
    ));
    assert!(!api_ui.is_error, "{}", api_ui.text);
    assert!(api_ui.text.contains("Route /api/ui"), "{}", api_ui.text);
    assert!(
        !api_ui.text.contains("Route /v1/users/list"),
        "{}",
        api_ui.text
    );
    assert!(
        !api_ui.text.contains("Route /v1/users/ui"),
        "{}",
        api_ui.text
    );

    let multi_seg = block_on(run_quick_outline(
        json!({ "paths": ["routes.md"], "filter": "/v1/users/ui" }),
        &ws.dir,
        cfg,
    ));
    assert!(!multi_seg.is_error, "{}", multi_seg.text);
    assert!(
        multi_seg.text.contains("Route /v1/users/ui"),
        "{}",
        multi_seg.text
    );
    assert!(
        !multi_seg.text.contains("Route /api/ui"),
        "{}",
        multi_seg.text
    );

    let regex_out = block_on(run_quick_outline(
        json!({ "paths": ["routes.md"], "filter": "/^get/i" }),
        &ws.dir,
        cfg,
    ));
    assert!(!regex_out.is_error, "{}", regex_out.text);
    assert!(regex_out.text.contains("getUser"), "{}", regex_out.text);
    assert!(regex_out.text.contains("GET_ALL"), "{}", regex_out.text);
    assert!(!regex_out.text.contains("setUser"), "{}", regex_out.text);
    assert!(
        !regex_out.text.contains("Route /api/ui"),
        "{}",
        regex_out.text
    );
}

#[test]
fn rust_leading_double_colon_stdlib_paths_are_filtered_from_imports() {
    let rs_src = "\
pub fn demo() {
    let _ = ::std::collections::HashMap::<String, usize>::new();
    let _ = ::core::mem::size_of::<u8>();
    let _ = ::alloc::vec::Vec::<u8>::new();
    let _ = ::agyrs_core::limits::DEFAULT_CAP;
}
";
    let imps = TreeSitterAstAnalyzer.extract_imports(Path::new("src/demo.rs"), rs_src);
    assert!(
        imps.iter()
            .any(|m| m.specifier == "::agyrs_core::limits::DEFAULT_CAP" && m.kind == "path"),
        "external crate leading-:: path should be preserved: {imps:?}"
    );
    for forbidden in [
        "::std::collections::HashMap",
        "::core::mem::size_of",
        "::alloc::vec::Vec",
    ] {
        assert!(
            !imps.iter().any(|m| m.specifier == forbidden),
            "stdlib leading-:: path {forbidden} must be filtered: {imps:?}"
        );
    }
}

#[test]
fn signatures_handle_vue_svelte_ts_generics_html_scripts_and_multiline_json() {
    let ws = TempWorkspace::new("sigs_vue_svelte_html_json");
    ws.write(
        "App.vue",
        "\
<template>
  <div class=\"app\">Hello</div>
</template>
<script setup lang=\"ts\">
export function loadItem<T extends { id: string }>(
  item: T,
  opts: { strict: boolean },
): {
  ok: boolean;
  id: string;
} {
  const hidden_vue_body = item.id;
  return { ok: opts.strict, id: hidden_vue_body };
}
</script>
",
    );
    ws.write(
        "Panel.svelte",
        "\
<script lang=\"ts\">
export function formatRecord<T extends { name: string }>(
  rec: T,
): Promise<{ label: string }> {
  const hidden_svelte_body = rec.name;
  return Promise.resolve({ label: hidden_svelte_body });
}
</script>
<main><p>ok</p></main>
",
    );
    ws.write(
        "index.html",
        "\
<html>
<body>
<main id=\"root\"><h1>App</h1></main>
<script>
function fetchItems(
  url,
  opts = { method: \"GET\" }
) {
  const hidden_html_body = url;
  return fetch(hidden_html_body, opts);
}
</script>
</body>
</html>
",
    );
    ws.write(
        "package.json",
        "\
{
  \"name\": \"demo-app\",
  \"dependencies\": {
    \"alpha\": \"1.0.0\",
    \"beta\": \"2.0.0\"
  },
  \"files\": [
    \"dist/a.js\",
    \"dist/b.js\",
    \"dist/c.js\"
  ]
}
",
    );

    let out = block_on(run_quick_outline(
        json!({
            "paths": ["App.vue", "Panel.svelte", "index.html", "package.json"],
            "signatures": true
        }),
        &ws.dir,
        OutlineRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);

    // Vue <script lang="ts"> multiline generics + inline return type without leaking body
    assert!(
        out.text
            .contains("export function loadItem<T extends { id: string }>("),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("ok: boolean;") && out.text.contains("id: string;"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("hidden_vue_body"), "{}", out.text);

    // Svelte <script lang="ts"> multiline generics without leaking body
    assert!(
        out.text
            .contains("export function formatRecord<T extends { name: string }>("),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("): Promise<{ label: string }>"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("hidden_svelte_body"), "{}", out.text);

    // HTML embedded <script> multiline function without leaking body
    assert!(out.text.contains("function fetchItems("), "{}", out.text);
    assert!(
        out.text.contains("opts = { method: \"GET\" }"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("hidden_html_body"), "{}", out.text);

    // Multiline JSON keys stay single-line summaries without flattening array/object bodies
    assert!(out.text.contains("\"name\": \"demo-app\","), "{}", out.text);
    assert!(
        out.text.contains("\"dependencies\": { ... }"),
        "{}",
        out.text
    );
    assert!(out.text.contains("\"files\": [ ... ]"), "{}", out.text);
    assert!(
        !out.text.contains("dist/b.js"),
        "multiline JSON array leaked into signature:\n{}",
        out.text
    );
}

#[test]
fn filter_matches_code_symbol_literals_without_regex_misinterpretation() {
    let ws = TempWorkspace::new("filter_code_literals");
    ws.write(
        "unit.rs",
        "#[test]\nfn unit_case() {}\nfn hash_t_name() {}\n",
    );
    ws.write(
        "functor.cpp",
        "struct Functor {\n  int operator()(int x);\n  int operator_plain(int x);\n};\n",
    );
    ws.write(
        "server.go",
        "package srv\ntype Server struct{}\nfunc (s *Server) Start() {}\nfunc (s Server) Stop() {}\n",
    );
    ws.write(
        "steps.md",
        "# Step (1)\n# Step 1\n# Engine\n# start\n# stop\n# getUser\n# setUser\n# Route /api/ui\n",
    );
    let cfg = OutlineRuntimeConfig::default();

    let rs_test = block_on(run_quick_outline(
        json!({ "paths": ["unit.rs"], "filter": "#[test]" }),
        &ws.dir,
        cfg,
    ));
    assert!(!rs_test.is_error, "{}", rs_test.text);
    assert!(rs_test.text.contains("unit_case"), "{}", rs_test.text);
    assert!(!rs_test.text.contains("hash_t_name"), "{}", rs_test.text);

    let cpp_op = block_on(run_quick_outline(
        json!({ "paths": ["functor.cpp"], "filter": "operator()" }),
        &ws.dir,
        cfg,
    ));
    assert!(!cpp_op.is_error, "{}", cpp_op.text);
    assert!(cpp_op.text.contains("operator()"), "{}", cpp_op.text);
    assert!(!cpp_op.text.contains("operator_plain"), "{}", cpp_op.text);

    let go_recv = block_on(run_quick_outline(
        json!({ "paths": ["server.go"], "filter": "(s *Server)" }),
        &ws.dir,
        cfg,
    ));
    assert!(!go_recv.is_error, "{}", go_recv.text);
    assert!(go_recv.text.contains("Start"), "{}", go_recv.text);
    assert!(!go_recv.text.contains("Stop"), "{}", go_recv.text);

    let md_step = block_on(run_quick_outline(
        json!({ "paths": ["steps.md"], "filter": "Step (1)" }),
        &ws.dir,
        cfg,
    ));
    assert!(!md_step.is_error, "{}", md_step.text);
    assert!(md_step.text.contains("Step (1)"), "{}", md_step.text);
    assert!(!md_step.text.contains("Step 1"), "{}", md_step.text);

    let bare_alt = block_on(run_quick_outline(
        json!({ "paths": ["steps.md"], "filter": "Engine|start|stop" }),
        &ws.dir,
        cfg,
    ));
    assert!(!bare_alt.is_error, "{}", bare_alt.text);
    assert!(
        bare_alt.text.contains("Engine")
            && bare_alt.text.contains("start")
            && bare_alt.text.contains("stop"),
        "{}",
        bare_alt.text
    );
    assert!(!bare_alt.text.contains("Step (1)"), "{}", bare_alt.text);

    let slash_re = block_on(run_quick_outline(
        json!({ "paths": ["steps.md"], "filter": "/^get/i" }),
        &ws.dir,
        cfg,
    ));
    assert!(!slash_re.is_error, "{}", slash_re.text);
    assert!(slash_re.text.contains("getUser"), "{}", slash_re.text);
    assert!(!slash_re.text.contains("setUser"), "{}", slash_re.text);

    let path_lit = block_on(run_quick_outline(
        json!({ "paths": ["steps.md"], "filter": "/api/ui" }),
        &ws.dir,
        cfg,
    ));
    assert!(!path_lit.is_error, "{}", path_lit.text);
    assert!(path_lit.text.contains("Route /api/ui"), "{}", path_lit.text);
    assert!(!path_lit.text.contains("Engine"), "{}", path_lit.text);
}

#[test]
fn cjs_object_aliased_pairs_export_key_without_exporting_private_local() {
    let src = "\
function foo() {}
function same() {}
function both() {}
class Worker {
  run() {}
}
const secret = 99;
module.exports = {
  bar: foo,
  parenBar: (foo),
  same: same,
  both,
  aliasBoth: both,
  Service: Worker,
  'quotedKey': secret,
};
";
    let syms = extract("aliased_cjs.js", src);

    assert!(
        syms.iter()
            .any(|s| s.kind == "function" && s.name == "bar" && s.exported),
        "expected exported key `bar`: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "function" && s.name == "parenBar" && s.exported),
        "expected exported key `parenBar`: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "function" && s.name == "foo" && !s.exported),
        "private local `foo` referenced via `bar: foo` must stay unexported: {syms:?}"
    );
    assert_eq!(
        syms.iter().filter(|s| s.name == "same").count(),
        1,
        "`same: same` must not emit duplicate symbols: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "function" && s.name == "same" && s.exported),
        "expected `same` exported: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "function" && s.name == "both" && s.exported)
            && syms
                .iter()
                .any(|s| s.kind == "function" && s.name == "aliasBoth" && s.exported),
        "shorthand `both` + aliased `aliasBoth: both` should both be exported: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "class" && s.name == "Service" && s.exported)
            && syms
                .iter()
                .any(|s| s.kind == "class" && s.name == "Worker" && !s.exported),
        "aliased `Service: Worker` must export `Service` without exporting `Worker`: {syms:?}"
    );
    assert!(
        syms.iter()
            .any(|s| s.kind == "const" && s.name == "quotedKey" && s.exported)
            && !syms.iter().any(|s| s.name == "secret" && s.exported),
        "quoted aliased key must export `quotedKey` without exporting `secret`: {syms:?}"
    );
}

#[test]
fn js_ts_parenthesized_default_exports_preserve_function_and_class_symbols() {
    for ext in ["ts", "js"] {
        let arrow = extract(
            &format!("arrow.{ext}"),
            "export default (async () => {\n  return 1;\n});\n",
        );
        assert!(
            arrow
                .iter()
                .any(|s| s.kind == "function" && s.name == "default" && s.exported),
            "{ext}: parenthesized async arrow must emit [function] default: {arrow:?}"
        );
        assert!(
            !arrow.iter().any(|s| s.kind == "default"),
            "{ext}: must not degrade to [default] default: {arrow:?}"
        );

        let cls = extract(
            &format!("cls.{ext}"),
            "export default (class Foo {\n  run() {\n    return 1;\n  }\n});\n",
        );
        let foo = cls
            .iter()
            .find(|s| s.kind == "class" && s.name == "Foo" && s.exported)
            .unwrap_or_else(|| panic!("{ext}: missing [class] Foo: {cls:?}"));
        assert!(
            foo.children
                .iter()
                .any(|m| m.kind == "method" && m.name == "run" && m.exported),
            "{ext}: missing class method run: {foo:?}"
        );

        let named_fn = extract(
            &format!("named.{ext}"),
            "export default ((function myHandler() {\n  return 2;\n}));\n",
        );
        assert!(
            named_fn
                .iter()
                .any(|s| s.kind == "function" && s.name == "myHandler" && s.exported),
            "{ext}: nested parenthesized named function must emit [function] myHandler: {named_fn:?}"
        );

        let anon_cls = extract(
            &format!("anon_cls.{ext}"),
            "export default (class {\n  ping() {}\n});\n",
        );
        assert!(
            anon_cls.iter().any(|s| {
                s.kind == "class"
                    && s.name == "default"
                    && s.exported
                    && s.children.iter().any(|m| m.name == "ping" && m.exported)
            }),
            "{ext}: parenthesized anonymous class must emit [class] default: {anon_cls:?}"
        );
    }
}
