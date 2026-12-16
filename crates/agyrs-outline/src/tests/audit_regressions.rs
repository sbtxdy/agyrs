use super::{TempWorkspace, block_on, extract};
use crate::{TreeSitterAstAnalyzer, run_quick_outline};
use agyrs_core::{AstAnalyzer, ToolRuntimeConfig};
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
        ToolRuntimeConfig::default(),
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
pub mod inner {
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

    #[cfg(feature = "full")]
    {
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
    }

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
        ToolRuntimeConfig::default(),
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
    let cfg = ToolRuntimeConfig::default();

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
        ToolRuntimeConfig::default(),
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
    let cfg = ToolRuntimeConfig::default();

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

#[test]
fn edit_scope_accepts_ts_js_decorated_declarations_and_rejects_shared_lines() {
    use crate::ts::edit_scope::owns_complete_lines;

    let ts_src = "\
@Controller('users')
export class UsersController {
  @Get(':id')
  // comment between decorators
  @UseGuards(Auth)
  findOne(id: string) {
    return id;
  }

  @Bind()
  onClick = () => 1;
}

@Sealed
class InternalBox {
  @Memo
  compute() {
    return 2;
  }
}
";
    let ts_syms = extract("ctrl.ts", ts_src);
    let analyzer = TreeSitterAstAnalyzer;
    for (sym_name, start, end) in [
        ("UsersController", 1, 12),
        ("UsersController::findOne", 3, 8),
        ("UsersController::onClick", 10, 11),
        ("InternalBox", 14, 20),
        ("InternalBox::compute", 16, 19),
    ] {
        assert!(
            owns_complete_lines(Path::new("ctrl.ts"), ts_src, &ts_syms, start, end),
            "expected TS owns_complete_lines for {sym_name} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym_name, &ts_syms, Path::new("ctrl.ts"), ts_src)
            .unwrap_or_else(|e| panic!("resolve_symbol_range failed for {sym_name}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    for ext in ["tsx", "js", "jsx"] {
        let filename = format!("widget.{ext}");
        let src = "\
@Track()
class Widget {
  @Memo()
  render() {
    return 1;
  }
}
";
        let syms = extract(&filename, src);
        assert!(
            owns_complete_lines(Path::new(&filename), src, &syms, 1, 7),
            "{ext}: decorated class should own lines 1..=7"
        );
        assert!(
            owns_complete_lines(Path::new(&filename), src, &syms, 3, 6),
            "{ext}: decorated method should own lines 3..=6"
        );
    }

    // Shared-line & syntax-error anti-regression cases.
    let shared_start = "\
class BadStart {
  const_prefix = 0; @Dec()
  run() {
    return 1;
  }
}
";
    let syms_start = extract("bad_start.ts", shared_start);
    assert!(
        !owns_complete_lines(Path::new("bad_start.ts"), shared_start, &syms_start, 2, 5),
        "must reject decorator sharing line with preceding code"
    );

    let shared_end = "\
class BadEnd {
  @Dec()
  run() {
    return 1;
  } other = 2;
}
";
    let syms_end = extract("bad_end.ts", shared_end);
    assert!(
        !owns_complete_lines(Path::new("bad_end.ts"), shared_end, &syms_end, 2, 5),
        "must reject decorated method sharing closing line with trailing code"
    );

    let two_on_one_line = "\
class BadTwo {
  @Dec() run() { return 1; } extra() { return 2; }
}
";
    let syms_two = extract("bad_two.ts", two_on_one_line);
    assert!(
        !owns_complete_lines(Path::new("bad_two.ts"), two_on_one_line, &syms_two, 2, 2),
        "must reject multiple declarations on one line"
    );

    let syntax_err = "\
class BadSyntax {
  @Dec(
  run() { return 1; }
}
";
    let syms_err = extract("bad_err.ts", syntax_err);
    assert!(
        !owns_complete_lines(Path::new("bad_err.ts"), syntax_err, &syms_err, 2, 3),
        "must reject decorated declaration with syntax errors"
    );
}

#[test]
fn edit_scope_accepts_go_type_and_method_declarations_and_rejects_shared_lines() {
    use crate::ts::edit_scope::owns_complete_lines;

    let go_src = "\
package svc

type Config struct {
	Host string
	Port int
}

type Handler interface {
	Handle(id string) error
}

type Alias = string

func (c *Config) Load() string {
	return c.Host
}

func (c Config) Snapshot() int {
	return c.Port
}
";
    let syms = extract("svc.go", go_src);
    let analyzer = TreeSitterAstAnalyzer;
    for (sym_name, start, end) in [
        ("Config", 3, 6),
        ("Handler", 8, 10),
        ("Alias", 12, 12),
        ("(c *Config) Load", 14, 16),
        ("(c Config) Snapshot", 18, 20),
    ] {
        assert!(
            owns_complete_lines(Path::new("svc.go"), go_src, &syms, start, end),
            "expected Go owns_complete_lines for {sym_name} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym_name, &syms, Path::new("svc.go"), go_src)
            .unwrap_or_else(|e| panic!("resolve_symbol_range failed for {sym_name}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    // Shared-line & grouped-type anti-regression cases.
    let shared_type = "package svc\ntype Bad struct{}; var stray = 1\n";
    let syms_shared_type = extract("bad_type.go", shared_type);
    assert!(
        !owns_complete_lines(
            Path::new("bad_type.go"),
            shared_type,
            &syms_shared_type,
            2,
            2
        ),
        "must reject Go type_declaration sharing a line with another statement"
    );

    let shared_method = "package svc\ntype S struct{}\nfunc (s *S) Bad() {} func extra() {}\n";
    let syms_shared_method = extract("bad_method.go", shared_method);
    assert!(
        !owns_complete_lines(
            Path::new("bad_method.go"),
            shared_method,
            &syms_shared_method,
            3,
            3,
        ),
        "must reject Go method_declaration sharing a line with another function"
    );

    let grouped_shared = "package svc\ntype ( A int; B string )\n";
    let syms_grouped = extract("grouped.go", grouped_shared);
    assert!(
        !owns_complete_lines(Path::new("grouped.go"), grouped_shared, &syms_grouped, 2, 2),
        "must reject Go grouped type block sharing a line across multiple specs"
    );
}

#[test]
fn edit_scope_accepts_rust_impl_items_and_rejects_shared_lines() {
    use crate::ts::edit_scope::owns_complete_lines;

    let rs_src = "\
pub struct Widget<T>(T);

impl<T> Widget<T> {
    pub fn inner(&self) -> &T {
        &self.0
    }
}

#[allow(dead_code)]
impl std::fmt::Debug for Widget<i32> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, \"Widget({})\", self.0)
    }
}
";
    let syms = extract("widget.rs", rs_src);
    let analyzer = TreeSitterAstAnalyzer;
    for (sym_name, start, end) in [
        ("Widget<T>", 3, 7),
        ("std::fmt::Debug for Widget<i32>", 9, 14),
    ] {
        assert!(
            owns_complete_lines(Path::new("widget.rs"), rs_src, &syms, start, end),
            "expected Rust impl owns_complete_lines for {sym_name} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym_name, &syms, Path::new("widget.rs"), rs_src)
            .unwrap_or_else(|e| panic!("resolve_symbol_range failed for {sym_name}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    let shared_impl = "struct S;\nimpl S {} fn other() {}\n";
    let syms_shared = extract("bad_impl.rs", shared_impl);
    assert!(
        !owns_complete_lines(Path::new("bad_impl.rs"), shared_impl, &syms_shared, 2, 2),
        "must reject Rust impl sharing a line with another item"
    );

    let shared_attr_impl = "struct S;\nfn before() {} #[allow(dead_code)]\nimpl S {}\n";
    let syms_attr = extract("bad_attr_impl.rs", shared_attr_impl);
    assert!(
        !owns_complete_lines(
            Path::new("bad_attr_impl.rs"),
            shared_attr_impl,
            &syms_attr,
            2,
            3,
        ),
        "must reject attributed Rust impl when attribute shares line with prior item"
    );
}

#[test]
fn edit_scope_accepts_cpp_template_declarations_and_rejects_shared_lines() {
    use crate::ts::edit_scope::owns_complete_lines;

    let cpp_src = "\
template <typename T>
class Box {
public:
  T val;
  void reset();
};

template <typename T>
T add(T a, T b) {
  return a + b;
}

template <typename T>
T* make_ptr() {
  return nullptr;
}

template <typename T>
using Ptr = T*;

template <typename T>
void Box<T>::reset() {}
";
    let syms = extract("box.hpp", cpp_src);
    let analyzer = TreeSitterAstAnalyzer;
    for (sym_name, start, end) in [
        ("Box", 1, 6),
        ("add", 8, 11),
        ("make_ptr", 13, 16),
        ("Ptr", 18, 19),
        ("Box<T>::reset", 21, 22),
    ] {
        assert!(
            owns_complete_lines(Path::new("box.hpp"), cpp_src, &syms, start, end),
            "expected C++ template owns_complete_lines for {sym_name} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym_name, &syms, Path::new("box.hpp"), cpp_src)
            .unwrap_or_else(|e| panic!("resolve_symbol_range failed for {sym_name}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    let shared_cpp = "template <typename T> T bad(T x) { return x; } int stray = 0;\n";
    let syms_shared = extract("bad_tpl.hpp", shared_cpp);
    assert!(
        !owns_complete_lines(Path::new("bad_tpl.hpp"), shared_cpp, &syms_shared, 1, 1),
        "must reject C++ template_declaration sharing a line with another declaration"
    );

    let shared_start_cpp = "int lead = 0; template <typename T>\nvoid ok() {}\n";
    let syms_start = extract("bad_start.hpp", shared_start_cpp);
    assert!(
        !owns_complete_lines(
            Path::new("bad_start.hpp"),
            shared_start_cpp,
            &syms_start,
            1,
            2
        ),
        "must reject C++ template_declaration sharing its start line with prior code"
    );
}

#[test]
fn quick_outline_binds_ast_cache_entry_to_handle_fingerprint_without_toctou_poisoning() {
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::OnceLock;

    static TEST_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = TEST_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let ws = TempWorkspace::new("outline-toctou");
    ws.write("a.rs", "pub fn old_fn() -> u32 { 1 }\n");
    let abs_a = ws.dir.join("a.rs");
    let old_fp = FileFingerprint::from_path(&abs_a).expect("stat old a.rs");

    // Overwrite `a.rs` with new content & different length so `new_fp != old_fp` without
    // updating `pre_fp`, simulating the TOCTOU window between metadata read and file open.
    ws.write(
        "a.rs",
        "pub fn new_fn_much_longer_after_race() -> u32 { 42 }\n",
    );
    let new_fp = FileFingerprint::from_path(&abs_a).expect("stat new a.rs");
    assert_ne!(old_fp, new_fp);

    let (loaded_src, loaded_syms) = crate::tool::load_file_for_toctou_test(
        &ws.dir,
        abs_a.clone(),
        "a.rs".to_string(),
        Some(old_fp),
        engine,
    )
    .expect("load_file_for_toctou_test succeeds");
    assert!(loaded_src.contains("new_fn_much_longer_after_race"));
    assert!(
        loaded_syms
            .iter()
            .any(|s| s.name == "new_fn_much_longer_after_race")
    );

    assert!(
        engine.ast_cache().get_outline(&abs_a, old_fp).is_none(),
        "stale pre-read fingerprint must NEVER be poisoned with newer file contents"
    );
    let cached = engine
        .ast_cache()
        .get_outline(&abs_a, new_fp)
        .expect("entry must be cached under the file handle's true fingerprint");
    assert!(cached.source_text.contains("new_fn_much_longer_after_race"));

    // End-to-end `run_quick_outline` populates the cache under the file's actual fingerprint.
    ws.write("b.rs", "pub fn clean_b() -> u32 { 7 }\n");
    let abs_b = ws.dir.join("b.rs");
    let fp_b = FileFingerprint::from_path(&abs_b).expect("stat b.rs");
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let out = block_on(run_quick_outline(
        json!({ "paths": ["b.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("clean_b"));
    assert!(engine.ast_cache().get_outline(&abs_b, fp_b).is_some());
}

#[test]
fn edit_scope_supports_ts_ambient_go_const_var_python_assignment_and_ruby_singleton() {
    use crate::ts::edit_scope::owns_complete_lines;

    let analyzer = TreeSitterAstAnalyzer;

    // 1. TypeScript ambient declarations, trailing `;` on method_definition, anonymous default export, and UTF-8 BOM.
    let ts_src = "\u{FEFF}\
declare function ping(x: string): void;
declare class Client {
    send(): void;
}
export declare const API_VERSION: string;
class Runner {
    run() {};
}
export default function() {
    return 1;
}
";
    let ts_syms = extract("ambient.ts", ts_src);
    for (sym, start, end) in [
        ("ping", 1, 1),
        ("Client", 2, 4),
        ("API_VERSION", 5, 5),
        ("run", 7, 7),
        ("default", 9, 11),
    ] {
        assert!(
            owns_complete_lines(Path::new("ambient.ts"), ts_src, &ts_syms, start, end),
            "expected TS owns_complete_lines for {sym} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym, &ts_syms, Path::new("ambient.ts"), ts_src)
            .unwrap_or_else(|e| panic!("TS resolve_symbol_range failed for {sym}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    let ts_anon_arrow = "export default () => 42;\n";
    let arrow_syms = extract("arrow_default.ts", ts_anon_arrow);
    assert_eq!(
        analyzer
            .resolve_symbol_range(
                "default",
                &arrow_syms,
                Path::new("arrow_default.ts"),
                ts_anon_arrow
            )
            .expect("anonymous default arrow"),
        (1, 1)
    );

    let ts_shared = "declare function a(): void; declare function b(): void;\n";
    let ts_shared_syms = extract("bad_ambient.ts", ts_shared);
    assert!(
        !owns_complete_lines(
            Path::new("bad_ambient.ts"),
            ts_shared,
            &ts_shared_syms,
            1,
            1
        ),
        "must reject shared-line TS ambient declarations"
    );

    // 2. Go single const / single-item const(...) / var declarations, rejecting multi-name specs.
    let go_src = "\
package cfg

const DefaultPort = 8080

const (
    SingleGrouped = \"ok\"
)

var GlobalTimeout = 30

const ( InlineGrouped = \"x\"; )
";
    let syntax = analyzer.check_syntax(Path::new("cfg.go"), go_src);
    assert!(
        syntax.issues.is_empty(),
        "go syntax issues: {:?}",
        syntax.issues
    );
    let go_syms = extract("cfg.go", go_src);
    for (sym, start, end) in [
        ("DefaultPort", 3, 3),
        ("SingleGrouped", 6, 6),
        ("GlobalTimeout", 9, 9),
        ("InlineGrouped", 11, 11),
    ] {
        assert!(
            owns_complete_lines(Path::new("cfg.go"), go_src, &go_syms, start, end),
            "expected Go owns_complete_lines for {sym} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym, &go_syms, Path::new("cfg.go"), go_src)
            .unwrap_or_else(|e| panic!("Go resolve_symbol_range failed for {sym}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    let go_multi = "package cfg\nconst A, _ = 1, 2\n";
    let go_multi_syms = extract("bad_multi.go", go_multi);
    assert!(
        !owns_complete_lines(Path::new("bad_multi.go"), go_multi, &go_multi_syms, 2, 2),
        "must reject multi-identifier Go const_spec sharing a line"
    );

    // 3. Python module-level single-identifier constant / annotated var assignments & functions,
    // plus PHP and Bash `function_definition` nodes (which use `name`, not C/C++ `declarator`).
    let py_src = "\
API_URL = \"https://example.com\"
MAX_RETRIES: int = 3
def py_fn(x):
    return x
";
    let py_syms = extract("settings.py", py_src);
    for (sym, start, end) in [("API_URL", 1, 1), ("MAX_RETRIES", 2, 2), ("py_fn", 3, 4)] {
        assert!(
            owns_complete_lines(Path::new("settings.py"), py_src, &py_syms, start, end),
            "expected Python owns_complete_lines for {sym} ({start}..={end})"
        );
        let resolved = analyzer
            .resolve_symbol_range(sym, &py_syms, Path::new("settings.py"), py_src)
            .unwrap_or_else(|e| panic!("Python resolve_symbol_range failed for {sym}: {e}"));
        assert_eq!(resolved, (start, end));
    }

    #[cfg(feature = "full")]
    {
        let php_src = "<?php\nfunction php_fn() {\n  return 1;\n}\n";
        let php_syms = extract("funcs.php", php_src);
        assert_eq!(
            analyzer.resolve_symbol_range("php_fn", &php_syms, Path::new("funcs.php"), php_src),
            Ok((2, 4))
        );
    }

    let bash_src = "bash_fn() {\n  echo ok\n}\n";
    let bash_syms = extract("funcs.sh", bash_src);
    assert_eq!(
        analyzer.resolve_symbol_range("bash_fn", &bash_syms, Path::new("funcs.sh"), bash_src),
        Ok((1, 3))
    );

    #[cfg(feature = "full")]
    {
        // 4. Ruby singleton_class and singleton_method.
        let rb_src = "\
class Builder
  class << self
    def build
      1
    end
  end
  def self.create
    2
  end
end
";
        let rb_syms = extract("builder.rb", rb_src);
        for (sym, start, end) in [("<< self", 2, 6), ("self.create", 7, 9)] {
            assert!(
                owns_complete_lines(Path::new("builder.rb"), rb_src, &rb_syms, start, end),
                "expected Ruby owns_complete_lines for {sym} ({start}..={end})"
            );
            let resolved = analyzer
                .resolve_symbol_range(sym, &rb_syms, Path::new("builder.rb"), rb_src)
                .unwrap_or_else(|e| panic!("Ruby resolve_symbol_range failed for {sym}: {e}"));
            assert_eq!(resolved, (start, end));
        }
    }
}

#[test]
fn quick_outline_warm_index_falls_back_when_workspace_has_unreadable_entries() {
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};

    struct BlindSpotFixtureGuard {
        root: PathBuf,
        blocked_dir: PathBuf,
        repo: Option<Arc<RepoHandle>>,
    }
    impl Drop for BlindSpotFixtureGuard {
        fn drop(&mut self) {
            if let Some(repo) = self.repo.take() {
                repo.stop_watcher();
            }
            let _ = Command::new("icacls")
                .arg(&self.blocked_dir)
                .args(["/remove:d", "*S-1-1-0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "agyrs-outline-blind-spot-{}-{id}",
            std::process::id()
        ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).expect("create fixture git boundary");
    std::fs::create_dir_all(root.join("src")).expect("create src dir");
    std::fs::create_dir_all(root.join("blocked_dir")).expect("create blocked_dir");
    std::fs::write(
        root.join("src/visible.rs"),
        "pub fn visible_outline_marker() -> usize { 1 }\n",
    )
    .expect("write visible.rs");
    std::fs::write(
        root.join("blocked_dir/hidden.rs"),
        "pub fn hidden_outline_marker() -> usize { 2 }\n",
    )
    .expect("write hidden.rs");
    let blocked_dir = root.join("blocked_dir");

    let mut guard = BlindSpotFixtureGuard {
        root: root.clone(),
        blocked_dir: blocked_dir.clone(),
        repo: None,
    };
    let status = Command::new("icacls")
        .arg(&blocked_dir)
        .args(["/deny", "*S-1-1-0:(RD)"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("invoke icacls to deny directory listing");
    assert!(status.success(), "icacls /deny failed: {status}");
    assert!(
        std::fs::read_dir(&blocked_dir).is_err(),
        "blocked_dir must reject read_dir after icacls /deny *S-1-1-0:(RD)"
    );

    static BLINDSPOT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = BLINDSPOT_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let canon_root = canonicalize_best_effort(&root);
    let repo = engine.get_or_create_repo(&canon_root);
    repo.sync_if_needed(true);
    guard.repo = Some(Arc::clone(&repo));
    {
        let st = repo.read_state();
        assert!(!repo.is_ephemeral(), "fixture must be non-ephemeral");
        assert!(st.initialized, "warm repo must be initialized");
        assert!(st.watcher_active, "warm repo watcher must be active");
        assert_eq!(
            st.unreachable_dirs, 1,
            "expected 1 unreachable dir recorded in RepoState"
        );
    }

    let cold = block_on(run_quick_outline(
        json!({ "paths": ["."] }),
        &root,
        ToolRuntimeConfig::default(),
    ));
    let hot = block_on(run_quick_outline(
        json!({ "paths": ["."] }),
        &root,
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
    ));

    assert!(!cold.is_error, "cold error: {}", cold.text);
    assert!(!hot.is_error, "hot error: {}", hot.text);
    assert!(
        hot.text.contains("[incomplete dir scan:"),
        "warm quick_outline must disclose blind spots:\n{}",
        hot.text
    );
    assert!(
        hot.text.contains("visible_outline_marker"),
        "expected visible symbol in warm outline:\n{}",
        hot.text
    );
    assert_eq!(
        hot.text, cold.text,
        "warm indexed quick_outline must match cold disk walk blind-spot output"
    );
    drop(guard);
}
