//! Cross-block findings depend on the declaration and binding in the proposed tree.
use super::*;

const GREET: &str = "export function greet() {}\n";
const CALL: &str = "import {greet} from './api';\ngreet();";

async fn hints(ws: &TempDirGuard, patch: &str) -> String {
    let out = preview(ws, patch, 12000).await;
    assert!(!out.is_error, "{patch}\n{}", out.text);
    let (rows, _) = out.text.split_once("Joint preview:").expect(&out.text);
    assert!(
        !out.text.contains("[partial] Joint"),
        "{patch}\n{}",
        out.text
    );
    rows.to_owned()
}

#[tokio::test]
async fn named_calls_require_the_requested_export_not_just_an_exported_declaration() {
    let ws = TempDirGuard::new("changed-visibility");
    ws.write("api.ts", GREET);
    let caller = "import {greet} from './api';\ngreet('Ada');";
    for prefix in ["export default ", ""] {
        let def = SIGNATURE.replace("+export ", &format!("+{prefix}"));
        let rows = hints(&ws, &joint_caller(&def, caller)).await;
        assert!(!rows.contains("arity"), "{prefix}: {rows}");
        if !prefix.is_empty() {
            let valid = "import hi from './api';\nhi('Ada');";
            let rows = hints(&ws, &joint_caller(&def, valid)).await;
            assert!(rows.contains("arity matches"), "{rows}");
        }
    }
    ws.write("api.ts", "export default function greet() {}\n");
    let deleted = "*** Delete File: api.ts";
    let rows = hints(&ws, &joint_caller(deleted, caller)).await;
    assert!(!rows.contains("removed symbol"), "{rows}");
    let rows = hints(
        &ws,
        &joint_caller(deleted, "import hi from './api';\nhi();"),
    )
    .await;
    assert!(rows.contains("removed symbol: greet"), "{rows}");
}

#[tokio::test]
async fn explicit_destructured_values_take_precedence_over_a_star() {
    let ws = TempDirGuard::new("destructured-exports");
    ws.write("api.ts", GREET);
    let patch = joint_caller(SIGNATURE, "import {greet} from './index';\ngreet();");
    for (decl, forwarded) in [
        ("{greet} = {greet: () => 0}", false),
        ("{hello: greet} = {hello: () => 0}", false),
        ("[greet = () => 0] = []", false),
        ("{greet: hello} = {greet: () => 0}", true),
    ] {
        ws.write(
            "index.ts",
            &format!("export * from './api';\nexport const {decl};\n"),
        );
        let rows = hints(&ws, &patch).await;
        assert_eq!(
            rows.contains("forwarded, arity mismatch"),
            forwarded,
            "{decl}: {rows}"
        );
    }
}

#[tokio::test]
async fn removing_overloads_does_not_remove_the_surviving_implementation() {
    let ws = TempDirGuard::new("removed-overload");
    let before = "export function greet(a: string): void;\nexport function greet(a: string, b: string): void;\nexport function greet() {}";
    ws.write("api.ts", &format!("{before}\n"));
    let def = format!(
        "*** Update File: api.ts\n@@\n-{}\n+export function greet(a: string) {{}}",
        before.replace('\n', "\n-")
    );
    let rows = hints(&ws, &joint_caller(&def, CALL)).await;
    assert!(
        rows.contains("arity mismatch") && !rows.contains("removed symbol"),
        "{rows}"
    );
}

#[tokio::test]
async fn require_namespace_keeps_static_commonjs_exports() {
    let ws = TempDirGuard::new("commonjs-namespace");
    for (line, public) in [
        ("module.exports = {greet};", true),
        ("exports.greet = greet;", true),
        ("module.exports = {greet: (greet)};", true),
        ("exports.greet = obj.other;", false),
        ("module.exports = {greet: obj.other};", false),
        ("module.exports = {greet: () => 0};", false),
        ("module.exports = {greet() {}};", false),
        ("", false),
    ] {
        ws.write(
            "api.ts",
            &format!("function greet() {{}}\nconst obj = {{other: () => 0}};\n{line}\n"),
        );
        let patch = joint_caller(
            &SIGNATURE.replace("export ", ""),
            "const api = require('./api');\napi.greet();",
        );
        let rows = hints(&ws, &patch).await;
        assert_eq!(rows.contains("P1 -> P2"), public, "{line}: {rows}");
        assert_eq!(rows.contains("arity mismatch"), public, "{line}: {rows}");
    }
}

#[tokio::test]
async fn default_overloads_retain_the_binding_but_have_no_fixed_arity() {
    let ws = TempDirGuard::new("default-overload");
    ws.write("api.ts", "export default function greet(a: string): void;\nexport default function greet(a: string, b: string): void;\nexport default function greet() {}\n");
    let def = SIGNATURE.replace("export function", "export default function");
    let rows = hints(&ws, &joint_caller(&def, "import hi from './api';\nhi();")).await;
    assert!(
        rows.contains("check signature") && !rows.contains("arity"),
        "{rows}"
    );
}

#[tokio::test]
async fn separate_component_scripts_respect_local_declarations() {
    let ws = TempDirGuard::new("sfc-scopes");
    ws.write("api.ts", GREET);
    for (file, first, second) in [
        ("App.svelte", " context=\"module\"", ""),
        ("App.vue", "", " setup"),
    ] {
        for local in [
            "const hi = () => 0;",
            "function hi() {}",
            "const {hi} = obj;",
        ] {
            let caller = block(&format!(
                "*** Add File: {file}\n+<script{first}>import {{greet as hi}} from './api'; hi();</script>\n+<script{second}>{local} hi()</script>"
            ));
            let rows = hints(&ws, &format!("{}\n{caller}", block(SIGNATURE))).await;
            assert!(rows.contains(&format!("{file}:1:")), "{local}: {rows}");
            assert!(!rows.contains(&format!("{file}:2:")), "{local}: {rows}");
        }
    }
}

#[tokio::test]
async fn unrelated_exports_do_not_hide_a_lost_alias() {
    let ws = TempDirGuard::new("mixed-exports");
    ws.write("api.ts", GREET);
    let export = "export {greet as title} from './api';";
    ws.write(
        "labels.ts",
        &format!("{export}\nexport const version = 1;\nexport type Code = string;\n"),
    );
    let def = format!(
        "*** Update File: labels.ts\n@@\n-{export}\n+export {{greet as heading}} from './api';"
    );
    let patch = joint_caller(&def, "import {title, heading} from './labels';");
    let rows = hints(&ws, &patch).await;
    assert!(
        rows.contains("still requests title from labels.ts"),
        "{rows}"
    );
    assert!(!rows.contains("still requests heading"), "{rows}");
}

#[tokio::test]
async fn renamed_module_still_checks_the_import_at_its_new_path() {
    let ws = TempDirGuard::new("moved-reexport");
    ws.write("api.ts", GREET);
    ws.write("labels.ts", "export {greet as title} from './api';\n");
    let def = "*** Update File: labels.ts\n*** Move to: next.ts\n@@\n-export {greet as title} from './api';\n+export {greet as heading} from './api';";
    let rows = hints(&ws, &joint_caller(def, "import {title} from './next';")).await;
    assert!(rows.contains("still requests title from next.ts"), "{rows}");
    assert!(!rows.contains("moved import"), "{rows}");
}

#[tokio::test]
async fn implementation_moved_behind_the_same_export_does_not_break_consumers() {
    let ws = TempDirGuard::new("preserved-api");
    ws.write("api.ts", GREET);
    ws.write("real.ts", GREET);
    for clause in ["{greet}", "*"] {
        let def = format!(
            "*** Update File: api.ts\n@@\n-export function greet() {{}}\n+export {clause} from './real';"
        );
        let rows = hints(&ws, &joint_caller(&def, CALL)).await;
        assert!(!rows.contains("removed symbol"), "{clause}: {rows}");
    }
}

#[tokio::test]
async fn private_function_cannot_override_a_forwarded_export() {
    let ws = TempDirGuard::new("private-and-forwarded");
    ws.write("real.ts", GREET);
    for clause in ["*", "{greet}"] {
        ws.write(
            "api.ts",
            &format!("function greet() {{}}\nexport {clause} from './real';\n// tail\n"),
        );
        let def = SIGNATURE.replace("export ", "");
        let caller = "*** Update File: api.ts\n@@\n-// tail\n+greet();\n*** Add File: use.ts\n+import {greet} from './api';\n+greet();";
        let rows = hints(&ws, &format!("{}\n{}", block(&def), block(caller))).await;
        assert!(
            rows.contains("arity mismatch: greet at api.ts:3"),
            "{clause}: {rows}"
        );
        assert!(!rows.contains("use.ts"), "{clause}: {rows}");
    }
}

#[tokio::test]
async fn unresolved_imports_do_not_fall_back_to_the_deleted_local() {
    let ws = TempDirGuard::new("external-import");
    ws.write("api.ts", &format!("{GREET}// keep\n// tail\n"));
    ws.write("other.ts", GREET);
    ws.write(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@alias/*":["./*"]}}}"#,
    );
    let def = block("*** Update File: api.ts\n@@\n-export function greet() {}");
    for module in ["external-pkg", "@alias/other", "./missing", "./other"] {
        let caller = block(&format!(
            "*** Update File: api.ts\n@@\n-// tail\n+import {{greet}} from '{module}';\n+greet();"
        ));
        let rows = hints(&ws, &format!("{def}\n{caller}")).await;
        assert!(!rows.contains("P1 -> P2"), "{module}: {rows}");
    }
}

#[tokio::test]
async fn esm_bindings_use_specifiers_independently_of_spacing_and_comments() {
    let ws = TempDirGuard::new("esm-tokens");
    ws.write("api.ts", GREET);
    ws.write("api2.ts", "export function other() {}\n");
    ws.write(
        "index.ts",
        "export { greet /* source */ as hello } from './api';\n",
    );
    for caller in [
        "import {greet /* name */ as hi} from './api';\nhi();",
        "import * as api from'./api';\napi.greet();",
        "import {other} from './api2'; import {greet as hi} from './api';\nhi();",
        "import {hello} from './index';\nhello();",
    ] {
        let rows = hints(&ws, &joint_caller(SIGNATURE, caller)).await;
        assert!(
            rows.contains("arity mismatch") && rows.contains("z.ts:2"),
            "{caller}: {rows}"
        );
    }
}

#[tokio::test]
async fn an_explicit_type_only_name_masks_a_value_star_for_that_name() {
    let ws = TempDirGuard::new("type-shadowing");
    ws.write("api.ts", GREET);
    ws.write("types.ts", "export type greet = string;\n");
    let patch = joint_caller(SIGNATURE, "import {greet} from './index';\ngreet();");
    for type_export in [
        "export type {greet} from './types';",
        "export {type greet} from './types';",
        "export type * as greet from './types';",
        "export type greet = string;",
        "export interface greet {v: string}",
    ] {
        ws.write(
            "index.ts",
            &format!("export * from './api';\n{type_export}\n"),
        );
        let rows = hints(&ws, &patch).await;
        assert!(!rows.contains("P1 -> P2"), "{type_export}: {rows}");
    }
}

#[tokio::test]
async fn namespace_and_type_exports_do_not_hide_a_value_star() {
    let ws = TempDirGuard::new("star-exports");
    ws.write("api.ts", GREET);
    ws.write("types.ts", "export interface Other { x: number }\n");
    let patch = joint_caller(SIGNATURE, "import {greet} from './index';\ngreet();");
    for extra in ["export * as ns", "export type *", "export type {Other}"] {
        ws.write(
            "index.ts",
            &format!("export * from './api';\n{extra} from './types';\n"),
        );
        let rows = hints(&ws, &patch).await;
        assert!(
            rows.contains("forwarded, arity mismatch"),
            "{extra}: {rows}"
        );
    }
}

#[tokio::test]
async fn two_changed_modules_with_the_same_name_keep_their_own_signatures() {
    let ws = TempDirGuard::new("two-modules");
    ws.write("api.ts", GREET);
    ws.write("other.ts", GREET);
    let second = SIGNATURE
        .replace("api.ts", "other.ts")
        .replace("name: string", "a: string, b: string");
    let user = "import {greet as one} from './api';\nimport {greet as two} from './other';\none('hi');\ntwo('hi');";
    let patch = format!("{}\n{}", block(SIGNATURE), joint_caller(&second, user));
    let rows = hints(&ws, &patch).await;
    assert!(
        rows.contains("P1 -> P3 arity matches: greet at z.ts:3"),
        "{rows}"
    );
    assert!(
        rows.contains("P2 -> P3 arity mismatch: greet at z.ts:4"),
        "{rows}"
    );
}

#[tokio::test]
async fn only_edits_inside_the_multiline_call_own_its_hint() {
    let ws = TempDirGuard::new("call-arguments");
    ws.write("api.ts", "export function greet(name: string) {}\n");
    ws.write(
        "z.ts",
        "import {greet} from './api';\n// before\ngreet(\n  'Ada'\n);\n// after\n",
    );
    let def = block(
        "*** Update File: api.ts\n@@\n-export function greet(name: string) {}\n+export function greet(name: string, id: number) {}",
    );
    for (edit, expected) in [
        ("-// before", false),
        ("-// after", false),
        ("-  'Ada'\n+  'Bea'", true),
        ("-  'Ada'", true),
    ] {
        let caller = block(&format!("*** Update File: z.ts\n@@\n{edit}"));
        let rows = hints(&ws, &format!("{def}\n{caller}")).await;
        assert_eq!(
            rows.contains("P1 -> P2 arity mismatch"),
            expected,
            "{edit}: {rows}"
        );
    }
}

#[tokio::test]
async fn unchanged_overloads_preclude_a_fixed_implementation_arity() {
    let ws = TempDirGuard::new("overload");
    ws.write("api.ts", "export function greet(a: string): void;\nexport function greet(a: string, b: string): void;\nexport function greet() {}\n");
    let patch = joint_caller(
        SIGNATURE,
        "import {greet} from './api';\ngreet('hi', 'there');",
    );
    let rows = hints(&ws, &patch).await;
    assert!(
        rows.contains("check signature") && !rows.contains("arity"),
        "{rows}"
    );
}

#[tokio::test]
async fn typed_return_and_typescript_extensions_preserve_simple_arity() {
    for (file, specifier) in [
        ("api.ts", "./api"),
        ("api.tsx", "./api"),
        ("api.mts", "./api.mjs"),
        ("api.cts", "./api.cjs"),
        ("api.TS", "./api"),
    ] {
        let ws = TempDirGuard::new("ts-extensions");
        ws.write(file, GREET);
        let def = SIGNATURE
            .replace("api.ts", file)
            .replace("string) {}", "string): void {}");
        let rows = hints(&ws, &joint_caller(&def, &CALL.replace("./api", specifier))).await;
        assert!(
            rows.contains("arity mismatch: greet at z.ts:2"),
            "{file}: {rows}"
        );
    }
}

#[tokio::test]
async fn component_script_calls_retain_aliases_and_original_line_numbers() {
    let ws = TempDirGuard::new("sfc-scripts");
    ws.write("api.ts", GREET);
    for file in ["App.vue", "App.svelte"] {
        let caller = block(&format!(
            "*** Add File: {file}\n+<!-- hi() -->\n+<script lang=\"ts\">\n+import {{greet as hi}} from './api';\n+hi();\n+</script>"
        ));
        let rows = hints(&ws, &format!("{}\n{caller}", block(SIGNATURE))).await;
        assert!(
            rows.contains(&format!("arity mismatch: greet at {file}:4:1")),
            "{file}: {rows}"
        );
    }
}

#[tokio::test]
async fn constructor_and_method_display_names_do_not_break_association() {
    for (lang, prefix, before, after, suffix, caller) in [
        (
            "ts",
            "export class Foo {\n",
            "  constructor() {}",
            "  constructor(id: number) {}",
            "}\n",
            "import {Foo as Bar} from './api';\nnew Bar();",
        ),
        (
            "js",
            "export class Foo {\n",
            "  constructor() {}",
            "  constructor(id) {}",
            "}\n",
            "import {Foo} from './api.js';\nnew Foo();",
        ),
        (
            "py",
            "class Foo:\n",
            "    def __init__(self):",
            "    def __init__(self, name):",
            "        pass\n",
            "from api import Foo\nFoo()",
        ),
        (
            "go",
            "package example\ntype Server struct{}\n",
            "func (s *Server) Handle() {}",
            "func (s *Server) Handle(id int) {}",
            "",
            "package example\nfunc serve(s *Server) { s.Handle() }",
        ),
    ] {
        let ws = TempDirGuard::new("method-signatures");
        ws.write(
            &format!("api.{lang}"),
            &format!("{prefix}{before}\n{suffix}"),
        );
        let def = format!("*** Update File: api.{lang}\n@@\n-{before}\n+{after}");
        let patch = joint_caller(&def, caller).replace("z.ts", &format!("z.{lang}"));
        let rows = hints(&ws, &patch).await;
        assert!(
            rows.contains("P1 -> P2") && rows.contains(&format!("z.{lang}:2")),
            "{lang}: {rows}"
        );
    }
}

#[tokio::test]
async fn same_file_redeclaration_or_external_require_does_not_hit_removed_symbol() {
    let ws = TempDirGuard::new("same-file-local-shadow");
    ws.write("api.ts", &format!("{GREET}// tail\n"));
    let def = block("*** Update File: api.ts\n@@\n-export function greet() {}");
    for added in [
        "const greet = makeFn();\n+greet();",
        "const greet = require('external-pkg').greet;\n+greet();",
        "const {greet} = require('external-pkg');\n+greet();",
    ] {
        let caller = block(&format!("*** Update File: api.ts\n@@\n-// tail\n+{added}"));
        let rows = hints(&ws, &format!("{def}\n{caller}")).await;
        assert!(!rows.contains("P1 -> P2"), "{added}: {rows}");
    }
    let unshadowed = block("*** Update File: api.ts\n@@\n-// tail\n+greet();");
    let rows = hints(&ws, &format!("{def}\n{unshadowed}")).await;
    assert!(
        rows.contains("P1 -> P2 removed symbol: greet at api.ts:1"),
        "{rows}"
    );
}

#[tokio::test]
async fn same_file_component_instance_local_shadows_module_declaration() {
    let ws = TempDirGuard::new("sfc-same-file-shadow");
    for (file, first, second) in [
        ("App.vue", " lang=\"ts\"", " setup lang=\"ts\""),
        (
            "App.svelte",
            " context=\"module\" lang=\"ts\"",
            " lang=\"ts\"",
        ),
    ] {
        ws.write(
            file,
            &format!(
                "<script{first}>\nexport function greet() {{}}\n</script>\n<script{second}>\n// slot\n</script>\n"
            ),
        );
        for def_hunk in [
            "-export function greet() {}\n+export function greet(name: string) {}",
            "-export function greet() {}",
        ] {
            let def = block(&format!("*** Update File: {file}\n@@\n{def_hunk}"));
            let shadowed = block(&format!(
                "*** Update File: {file}\n@@\n-// slot\n+const greet = () => 0;\n+greet();"
            ));
            let rows = hints(&ws, &format!("{def}\n{shadowed}")).await;
            assert!(!rows.contains("P1 -> P2"), "{file} / {def_hunk}: {rows}");

            let direct = block(&format!("*** Update File: {file}\n@@\n-// slot\n+greet();"));
            let rows = hints(&ws, &format!("{def}\n{direct}")).await;
            assert!(rows.contains("P1 -> P2"), "{file} / {def_hunk}: {rows}");
        }
    }
}
