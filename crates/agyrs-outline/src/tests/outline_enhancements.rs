//! Unit and E2E tests for Rust attributes / TS decorators (B3/NF3), TS/JS exports & CJS (B8),
//! Go package vars & Python module constants (B9).

use super::{TempWorkspace, block_on, extract};
use crate::run_quick_outline;
use agyrs_core::ToolRuntimeConfig;
use serde_json::json;

#[test]
fn b3_and_nf3_rust_attributes_extend_span_render_detail_and_preserve_docs_and_body() {
    let rs_src = "\
/// Configuration payload.
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
}

#[tokio::main]
async fn main() {
    let _ = 1;
}

#[cfg(unix)]
/// Platform specific runner.
#[inline]
#[allow(dead_code)]
pub fn run_unix() {}

#[doc = \"pure doc attr\"]
pub fn doc_only() {}

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {
        assert_eq!(2 + 2, 4);
    }
}
";
    let syms = extract("lib.rs", rs_src);

    let cfg_sym = syms
        .iter()
        .find(|s| s.kind == "struct" && s.name == "Config")
        .expect("struct Config");
    assert_eq!(
        cfg_sym.start_line, 2,
        "must start at #[derive], not doc comment"
    );
    assert_eq!(cfg_sym.end_line, 5);
    assert_eq!(cfg_sym.detail.as_deref(), Some("#[derive(Debug, Clone)]"));

    let main_sym = syms
        .iter()
        .find(|s| s.kind == "fn" && s.name == "main")
        .expect("fn main");
    assert_eq!(main_sym.start_line, 7);
    assert_eq!(main_sym.detail.as_deref(), Some("#[tokio::main]"));

    let run_sym = syms
        .iter()
        .find(|s| s.kind == "fn" && s.name == "run_unix")
        .expect("fn run_unix");
    assert_eq!(run_sym.start_line, 12);
    assert_eq!(
        run_sym.detail.as_deref(),
        Some("#[cfg(unix)], #[inline], +1")
    );

    let doc_sym = syms
        .iter()
        .find(|s| s.kind == "fn" && s.name == "doc_only")
        .expect("fn doc_only");
    assert_eq!(doc_sym.start_line, 18);
    assert_eq!(
        doc_sym.detail, None,
        "pure #[doc = ...] must be omitted from detail"
    );

    let tests_mod = syms
        .iter()
        .find(|s| s.kind == "mod" && s.name == "tests")
        .expect("mod tests");
    assert_eq!(tests_mod.start_line, 21);
    assert_eq!(tests_mod.end_line, 27);
    assert_eq!(tests_mod.detail.as_deref(), Some("#[cfg(test)]"));
    let it_works = tests_mod
        .children
        .iter()
        .find(|s| s.kind == "fn" && s.name == "it_works")
        .expect("fn it_works");
    assert_eq!(it_works.start_line, 23);
    assert_eq!(it_works.end_line, 26);
    assert_eq!(it_works.detail.as_deref(), Some("#[test]"));

    // E2E: standard outline, signatures (preserving leading /// doc + fields)
    let ws = TempWorkspace::new("b3_nf3_rust");
    ws.write("lib.rs", rs_src);
    let cfg = ToolRuntimeConfig::default();

    let std_out = block_on(run_quick_outline(
        json!({ "paths": ["lib.rs"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!std_out.is_error, "{}", std_out.text);
    assert!(
        std_out
            .text
            .contains("L2-L5 [struct] Config (#[derive(Debug, Clone)])"),
        "{}",
        std_out.text
    );
    assert!(
        std_out.text.contains("L7-L10 [fn] main (#[tokio::main])"),
        "{}",
        std_out.text
    );
    assert!(
        std_out.text.contains("L21-L27 [mod] tests (#[cfg(test)])"),
        "{}",
        std_out.text
    );
    assert!(
        std_out.text.contains("L23-L26 [fn] it_works (#[test])"),
        "{}",
        std_out.text
    );

    let sig_out = block_on(run_quick_outline(
        json!({ "paths": ["lib.rs"], "signatures": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!sig_out.is_error, "{}", sig_out.text);
    assert!(
        sig_out.text.contains("/// Configuration payload."),
        "{}",
        sig_out.text
    );
    assert!(
        sig_out.text.contains("pub struct Config { pub port: u16 }"),
        "{}",
        sig_out.text
    );
}

#[test]
fn b3_and_nf3_ts_js_decorators_extend_spans_render_detail() {
    let ts_src = "\
@Controller('users')
export class UsersController {
  @Column()
  label: string;

  plainMethod() {
    return this.label;
  }

  @Get(':id')
  findOne(id: string) {
    return id;
  }

  @Post()
  // Creates a user
  @UseGuards(AuthGuard)
  create(dto: unknown) {
    return dto;
  }

  @Bind()
  onClick = () => 1;
}
";
    let syms = extract("users.controller.ts", ts_src);
    assert_eq!(syms.len(), 1);
    let ctrl = &syms[0];
    assert_eq!(ctrl.kind, "class");
    assert_eq!(ctrl.name, "UsersController");
    assert_eq!(ctrl.start_line, 1);
    assert_eq!(ctrl.detail.as_deref(), Some("@Controller('users')"));

    let plain = ctrl
        .children
        .iter()
        .find(|m| m.name == "plainMethod")
        .expect("plainMethod");
    assert_eq!(
        plain.start_line, 6,
        "@Column on preceding field must not bleed into plainMethod"
    );
    assert_eq!(plain.detail, None);

    let find_one = ctrl
        .children
        .iter()
        .find(|m| m.name == "findOne")
        .expect("findOne");
    assert_eq!(find_one.start_line, 10);
    assert_eq!(find_one.end_line, 13);
    assert_eq!(find_one.detail.as_deref(), Some("@Get(':id')"));

    let create = ctrl
        .children
        .iter()
        .find(|m| m.name == "create")
        .expect("create");
    assert_eq!(create.start_line, 15);
    assert_eq!(
        create.detail.as_deref(),
        Some("@Post(), @UseGuards(AuthGuard)")
    );

    let on_click = ctrl
        .children
        .iter()
        .find(|m| m.name == "onClick")
        .expect("onClick");
    assert_eq!(on_click.start_line, 22);
    assert_eq!(on_click.detail.as_deref(), Some("@Bind()"));

    // JS grammar (decorators live directly on method_definition/field_definition)
    let js_src = "\
@Track()
class Widget {
  @Memo()
  render() {
    return 1;
  }
}
";
    let js_syms = extract("widget.js", js_src);
    assert_eq!(js_syms.len(), 1);
    assert_eq!(js_syms[0].start_line, 1);
    assert_eq!(js_syms[0].detail.as_deref(), Some("@Track()"));
    assert_eq!(js_syms[0].children[0].start_line, 3);
    assert_eq!(js_syms[0].children[0].detail.as_deref(), Some("@Memo()"));

    // E2E: outline
    let ws = TempWorkspace::new("b3_nf3_ts");
    ws.write("users.controller.ts", ts_src);
    let cfg = ToolRuntimeConfig::default();

    let std_out = block_on(run_quick_outline(
        json!({ "paths": ["users.controller.ts"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!std_out.is_error, "{}", std_out.text);
    assert!(
        std_out
            .text
            .contains("L1-L24 [class] UsersController (@Controller('users'))"),
        "{}",
        std_out.text
    );
    assert!(
        std_out
            .text
            .contains("L10-L13 [method] findOne (@Get(':id'))"),
        "{}",
        std_out.text
    );
}

#[test]
fn b8_ts_js_exported_only_covers_export_clauses_default_ident_and_commonjs() {
    // 1. Named export clause (`export { a, b as bee, C }`)
    let clause_src = "\
function a() { return 1; }
const b = 2;
class C {
  public run() {}
  private secret() {}
}
function internalOnly() {}
const unusedConst = 99;
export { a, b as bee, C };
";
    let clause = extract("barrel.ts", clause_src);
    assert!(
        clause
            .iter()
            .any(|s| s.kind == "function" && s.name == "a" && s.exported)
    );
    assert!(
        clause
            .iter()
            .any(|s| s.kind == "const" && s.name == "b" && s.exported)
    );
    let cls_c = clause
        .iter()
        .find(|s| s.kind == "class" && s.name == "C")
        .expect("class C");
    assert!(cls_c.exported);
    assert!(cls_c.children.iter().any(|m| m.name == "run" && m.exported));
    assert!(
        cls_c
            .children
            .iter()
            .any(|m| m.name == "secret" && !m.exported)
    );
    assert!(
        clause
            .iter()
            .any(|s| s.name == "internalOnly" && !s.exported)
    );
    assert!(!clause.iter().any(|s| s.name == "unusedConst"));

    // 2. Re-export (`export { x } from './other'`) must NOT falsely export local `x`
    let reexp_src = "function x() {}\nexport { x } from './other';\n";
    let reexp = extract("reexp.ts", reexp_src);
    assert!(reexp.iter().any(|s| s.name == "x" && !s.exported));

    // 3. `export default App;` marks App exported without creating fake `[default] default`
    let def_src = "function App() {}\nfunction helper() {}\nexport default App;\n";
    let def_syms = extract("App.tsx", def_src);
    assert!(
        def_syms
            .iter()
            .any(|s| s.kind == "function" && s.name == "App" && s.exported)
    );
    assert!(def_syms.iter().any(|s| s.name == "helper" && !s.exported));
    assert!(
        !def_syms
            .iter()
            .any(|s| s.kind == "default" && s.name == "default"),
        "must not emit pseudo [default] default when App is declared locally: {def_syms:?}"
    );

    // Anonymous / external default exports still emit default entry
    let anon_def = extract("anon.ts", "export default { ok: true };\n");
    assert!(anon_def.iter().any(|s| s.kind == "default" && s.exported));
    let ext_def = extract("ext.ts", "import Ext from './ext';\nexport default Ext;\n");
    assert!(ext_def.iter().any(|s| s.kind == "default" && s.exported));

    // 4. CommonJS: `module.exports = { ... }`, `module.exports = Foo`, `exports.x = ...`
    let cjs_obj_src = "\
function foo() {}
const baz = 42;
function localOnly() {}
module.exports = {
  foo,
  bar: baz,
  inlineFn() { return 1; },
  arrow: () => 2,
  PORT: 8080,
};
";
    let cjs_obj = extract("cjs_obj.js", cjs_obj_src);
    assert!(
        cjs_obj
            .iter()
            .any(|s| s.kind == "function" && s.name == "foo" && s.exported)
    );
    assert!(
        cjs_obj
            .iter()
            .any(|s| s.kind == "const" && s.name == "bar" && s.exported)
    );
    assert!(
        !cjs_obj.iter().any(|s| s.name == "baz" && s.exported),
        "aliased local `baz` in `bar: baz` must not be marked exported: {cjs_obj:?}"
    );
    assert!(
        cjs_obj
            .iter()
            .any(|s| s.kind == "function" && s.name == "inlineFn" && s.exported)
    );
    assert!(
        cjs_obj
            .iter()
            .any(|s| s.kind == "function" && s.name == "arrow" && s.exported)
    );
    assert!(
        cjs_obj
            .iter()
            .any(|s| s.kind == "const" && s.name == "PORT" && s.exported)
    );
    assert!(cjs_obj.iter().any(|s| s.name == "localOnly" && !s.exported));

    let cjs_cls_src = "class Service {\n  ping() {}\n}\nmodule.exports = Service;\n";
    let cjs_cls = extract("cjs_cls.js", cjs_cls_src);
    assert_eq!(cjs_cls.len(), 1);
    assert!(cjs_cls[0].exported && cjs_cls[0].name == "Service");
    assert!(
        cjs_cls[0]
            .children
            .iter()
            .any(|m| m.name == "ping" && m.exported)
    );

    let cjs_fn_src = "module.exports = function init() { return 1; };\n";
    let cjs_fn = extract("cjs_fn.js", cjs_fn_src);
    assert!(
        cjs_fn
            .iter()
            .any(|s| s.kind == "function" && s.name == "init" && s.exported)
    );

    let cjs_props_src = "\
function helper() {}
function same() {}
exports.same = same;
exports.renamed = helper;
exports.run = function() {};
module.exports.LIMIT = 10;
";
    let cjs_props = extract("cjs_props.js", cjs_props_src);
    assert_eq!(
        cjs_props.iter().filter(|s| s.name == "same").count(),
        1,
        "exports.same = same must not duplicate symbol: {cjs_props:?}"
    );
    assert!(cjs_props.iter().any(|s| s.name == "same" && s.exported));
    assert!(
        cjs_props
            .iter()
            .any(|s| s.kind == "function" && s.name == "renamed" && s.exported)
    );
    assert!(
        cjs_props
            .iter()
            .any(|s| s.kind == "function" && s.name == "run" && s.exported)
    );
    assert!(
        cjs_props
            .iter()
            .any(|s| s.kind == "const" && s.name == "LIMIT" && s.exported)
    );

    // E2E: exported_only via run_quick_outline
    let ws = TempWorkspace::new("b8_exported_only");
    ws.write("barrel.ts", clause_src);
    ws.write("App.tsx", def_src);
    ws.write("cjs.js", cjs_obj_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["barrel.ts", "App.tsx", "cjs.js"], "exported_only": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("[function] a"), "{}", out.text);
    assert!(out.text.contains("[const] b"), "{}", out.text);
    assert!(out.text.contains("[class] C"), "{}", out.text);
    assert!(out.text.contains("[function] App"), "{}", out.text);
    assert!(out.text.contains("[function] inlineFn"), "{}", out.text);
    assert!(!out.text.contains("internalOnly"), "{}", out.text);
    assert!(!out.text.contains("localOnly"), "{}", out.text);
    assert!(!out.text.contains("[default] default"), "{}", out.text);
}

#[test]
fn b9_extracts_go_package_vars_and_python_module_constants() {
    let go_src = "\
package errs

import \"errors\"

const MaxRetry = 3

var ErrNotFound = errors.New(\"not found\")
var errInternal = errors.New(\"internal\")

var (
    ErrTimeout = errors.New(\"timeout\")
    defaultPort int = 8080
    ErrA, ErrB = errors.New(\"a\"), errors.New(\"b\")
    _ error = ErrNotFound
)
";
    let go = extract("errs.go", go_src);
    assert!(
        go.iter()
            .any(|s| s.kind == "const" && s.name == "MaxRetry" && s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "ErrNotFound" && s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "errInternal" && !s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "ErrTimeout" && s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "defaultPort" && !s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "ErrA" && s.exported)
    );
    assert!(
        go.iter()
            .any(|s| s.kind == "var" && s.name == "ErrB" && s.exported)
    );
    assert!(
        !go.iter().any(|s| s.name == "_"),
        "blank identifier `_` must be skipped: {go:?}"
    );

    let py_src = "\
CONST = 1
TIMEOUT: int = 5
config: dict[str, int] = {}
_INTERNAL_CONST = 2
_private_cfg: int = 0
plain_var = 123

class Holder:
    CLASS_CONST = 9
    typed_field: str = 'x'

    def method(self):
        LOCAL_CONST = 99
        return LOCAL_CONST

def run():
    INNER_CONST = 10
    return INNER_CONST
";
    let py = extract("settings.py", py_src);
    assert!(
        py.iter()
            .any(|s| s.kind == "const" && s.name == "CONST" && s.exported)
    );
    assert!(
        py.iter()
            .any(|s| s.kind == "const" && s.name == "TIMEOUT" && s.exported)
    );
    assert!(
        py.iter()
            .any(|s| s.kind == "var" && s.name == "config" && s.exported)
    );
    assert!(
        py.iter()
            .any(|s| s.kind == "const" && s.name == "_INTERNAL_CONST" && !s.exported)
    );
    assert!(
        py.iter()
            .any(|s| s.kind == "var" && s.name == "_private_cfg" && !s.exported)
    );
    for excluded in [
        "plain_var",
        "CLASS_CONST",
        "typed_field",
        "LOCAL_CONST",
        "INNER_CONST",
    ] {
        assert!(
            !py.iter().any(|s| s.name == excluded),
            "non-module/untyped variable {excluded} must not appear at top level: {py:?}"
        );
    }

    // Signatures mode must NOT truncate Python `TIMEOUT: int = 5` at the type colon
    let ws = TempWorkspace::new("b9_py_sig");
    ws.write("settings.py", py_src);
    let sig_out = block_on(run_quick_outline(
        json!({ "paths": ["settings.py"], "signatures": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!sig_out.is_error, "{}", sig_out.text);
    assert!(sig_out.text.contains("CONST = 1"), "{}", sig_out.text);
    assert!(
        sig_out.text.contains("TIMEOUT: int = 5"),
        "{}",
        sig_out.text
    );
    assert!(
        sig_out.text.contains("config: dict[str, int] = {}"),
        "{}",
        sig_out.text
    );
}

#[test]
fn extracts_ts_js_barrel_reexports_and_rust_pub_use_without_private_use() {
    let ts_src = "\
export { a, b as c } from './x';
export type { T, U as V } from './types';
export * from './all';
export * as ns from './ns';
export {
  veryLongSymbolNameOne,
  veryLongSymbolNameTwo,
  veryLongSymbolNameThree,
  veryLongSymbolNameFour,
} from './very-long-module-path';
";
    let ts = extract("index.ts", ts_src);
    assert_eq!(ts.len(), 5, "expected 5 reexport symbols: {ts:?}");
    assert!(ts.iter().all(|s| s.kind == "reexport" && s.exported));
    assert_eq!(ts[0].name, "{ a, b as c } from './x'");
    assert_eq!(ts[1].name, "type { T, U as V } from './types'");
    assert_eq!(ts[2].name, "* from './all'");
    assert_eq!(ts[3].name, "* as ns from './ns'");
    assert!(
        ts[4].name.chars().count() <= 80
            && ts[4].name.contains("...")
            && ts[4].name.contains("./very-long-module-path"),
        "long barrel reexport should truncate cleanly: {:?}",
        ts[4].name
    );

    let js_src = "\
export { a, b as c } from './x';
export * from './all';
export * as ns from './ns';
";
    let js = extract("index.js", js_src);
    assert_eq!(js.len(), 3, "expected 3 JS reexport symbols: {js:?}");
    assert!(js.iter().all(|s| s.kind == "reexport" && s.exported));
    assert_eq!(js[0].name, "{ a, b as c } from './x'");
    assert_eq!(js[1].name, "* from './all'");
    assert_eq!(js[2].name, "* as ns from './ns'");

    let rs_src = "\
use std::collections::HashMap;
use crate::internal::Secret;

pub use crate::foo::Bar;
pub use crate::multi::{
    Alpha,
    Beta as B,
};
pub(crate) use self::inner::*;

#[cfg(feature = \"extra\")]
pub use crate::opt::Opt;
";
    let rs = extract("lib.rs", rs_src);
    assert_eq!(rs.len(), 4, "private `use` must be excluded: {rs:?}");
    assert!(rs.iter().all(|s| s.kind == "reexport" && s.exported));
    assert_eq!(rs[0].name, "crate::foo::Bar");
    assert_eq!(rs[1].name, "crate::multi::{Alpha, Beta as B}");
    assert_eq!(rs[2].name, "self::inner::*");
    assert_eq!(rs[3].name, "crate::opt::Opt");
    assert_eq!(rs[3].start_line, 11);
    assert_eq!(rs[3].decl_line, 12);
    assert_eq!(rs[3].detail.as_deref(), Some("#[cfg(feature = \"extra\")]"));
    assert!(
        !rs.iter()
            .any(|s| s.name.contains("HashMap") || s.name.contains("Secret")),
        "private use leaked into outline: {rs:?}"
    );

    // E2E: exported_only preserves both TS barrel and Rust pub use reexports
    let ws = TempWorkspace::new("reexports_e2e");
    ws.write("index.ts", ts_src);
    ws.write("lib.rs", rs_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["index.ts", "lib.rs"], "exported_only": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("[reexport] { a, b as c } from './x'"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("[reexport] type { T, U as V } from './types'"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("[reexport] * from './all'"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("[reexport] * as ns from './ns'"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("[reexport] crate::foo::Bar"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("[reexport] crate::multi::{Alpha, Beta as B}"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("HashMap"), "{}", out.text);
}

#[test]
fn cfg_test_suppresses_exported_on_all_nested_rust_items_and_trait_impls() {
    let rs_src = "\
pub struct Real;
impl Default for Real {
    fn default() -> Self { Self }
}

#[cfg(not(test))]
pub fn prod_fn() {}

#[cfg(test)]
pub fn top_test_helper() {}

#[cfg(test)]
mod tests {
    pub use super::Real;
    pub struct Mock;
    impl Default for Mock {
        fn default() -> Self { Self }
    }
    pub fn helper() {}
}
";
    let syms = extract("lib.rs", rs_src);
    let real = syms.iter().find(|s| s.name == "Real").expect("Real");
    assert!(real.exported);
    let real_impl = syms
        .iter()
        .find(|s| s.kind == "impl" && s.name == "Default for Real")
        .expect("Default for Real");
    assert!(real_impl.exported);
    assert!(
        syms.iter().any(|s| s.name == "prod_fn" && s.exported),
        "cfg(not(test)) must stay exported"
    );
    assert!(
        syms.iter()
            .any(|s| s.name == "top_test_helper" && !s.exported),
        "cfg(test) item must not be exported"
    );

    let tests_mod = syms.iter().find(|s| s.name == "tests").expect("mod tests");
    assert!(!tests_mod.exported);
    assert!(
        tests_mod
            .children
            .iter()
            .all(|c| !c.exported && c.children.iter().all(|gc| !gc.exported)),
        "all children inside #[cfg(test)] mod tests must have exported=false: {:?}",
        tests_mod.children
    );

    let ws = TempWorkspace::new("cfg_test_exported");
    ws.write("lib.rs", rs_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["lib.rs"], "exported_only": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Real") && out.text.contains("prod_fn"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("Mock")
            && !out.text.contains("top_test_helper")
            && !out.text.contains("helper"),
        "cfg(test) items must be omitted by exported_only:\n{}",
        out.text
    );

    let any_src = "\
#[cfg(any(test, doctest))]
pub fn doctest_or_test_api() {}
";
    let any_syms = extract("any_cfg.rs", any_src);
    assert!(
        any_syms
            .iter()
            .any(|s| s.name == "doctest_or_test_api" && s.exported),
        "cfg(any(test, doctest)) item remains exported outside test builds: {any_syms:?}"
    );
}

#[test]
fn rust_private_mod_suppresses_inner_exports_while_keeping_macro_export() {
    let rs_src = "\
trait Trait {
    fn run(&self);
}

mod detail {
    pub struct Helper;
    pub fn step() {}
    impl Trait for Helper {
        fn run(&self) {}
    }
    #[macro_export]
    macro_rules! m { () => {} }
}
pub use detail::Helper;
";
    let syms = extract("lib.rs", rs_src);

    let detail_mod = syms
        .iter()
        .find(|s| s.kind == "mod" && s.name == "detail")
        .expect("mod detail");
    assert!(!detail_mod.exported, "private mod must not be exported");

    let helper = detail_mod
        .children
        .iter()
        .find(|s| s.kind == "struct" && s.name == "Helper")
        .expect("struct Helper");
    assert!(
        !helper.exported,
        "pub struct inside private mod must not be exported"
    );

    let step = detail_mod
        .children
        .iter()
        .find(|s| s.kind == "fn" && s.name == "step")
        .expect("fn step");
    assert!(
        !step.exported,
        "pub fn inside private mod must not be exported"
    );

    let trait_impl = detail_mod
        .children
        .iter()
        .find(|s| s.kind == "impl" && s.name == "Trait for Helper")
        .expect("impl Trait for Helper");
    assert!(
        !trait_impl.exported,
        "trait impl inside private mod must not be exported"
    );
    let run_method = trait_impl
        .children
        .iter()
        .find(|s| s.kind == "fn" && s.name == "run")
        .expect("fn run");
    assert!(
        !run_method.exported,
        "trait impl method inside private mod must not be exported"
    );

    let macro_m = detail_mod
        .children
        .iter()
        .find(|s| s.kind == "macro" && s.name == "m")
        .expect("macro m");
    assert!(
        macro_m.exported,
        "#[macro_export] inside private mod remains crate-exported"
    );

    let reexport = syms
        .iter()
        .find(|s| s.kind == "reexport" && s.name == "detail::Helper")
        .expect("pub use detail::Helper");
    assert!(reexport.exported, "outer pub use must remain exported");

    let ws = TempWorkspace::new("private_mod_exported_only");
    ws.write("lib.rs", rs_src);
    let out = block_on(run_quick_outline(
        json!({ "paths": ["lib.rs"], "exported_only": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("[macro] m"), "{}", out.text);
    assert!(
        out.text.contains("[reexport] detail::Helper"),
        "{}",
        out.text
    );
    assert!(
        !out.text.contains("[struct] Helper")
            && !out.text.contains("[fn] step")
            && !out.text.contains("Trait for Helper")
            && !out.text.contains("[fn] run"),
        "private mod inner items must be excluded by exported_only:\n{}",
        out.text
    );
}
