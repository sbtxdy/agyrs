use super::{TempDirGuard, run_git_sync};
use crate::diff_impact::git::{ContentSource, fetch_file_content};
use crate::diff_impact::signature::extract_signature_fingerprint_with_lang;
use crate::run_diff_impact;
use agyrs_core::ToolRuntimeConfig;
use agyrs_core::lang::FileLang;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn encode_utf16be_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_be_bytes());
    }
    out
}

#[test]
fn signature_matrix_handles_generics_type_braces_callbacks_go_py_cpp_and_inline_attrs() {
    let ts_generic = [
        "export function pick<T extends { id: string }>(item: T): { ok: boolean } {",
        "  return { ok: Boolean(item.id) };",
        "}",
    ];
    let (sig, end_ln) =
        extract_signature_fingerprint_with_lang(&ts_generic, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(
        sig,
        "export function pick<T extends { id: string }>(item: T): { ok: boolean }"
    );
    assert_eq!(end_ln, 1);

    let ts_cb = [
        "export const run = (cb: (x: number) => void): { ok: boolean } => {",
        "  cb(1);",
        "  return { ok: true };",
        "};",
    ];
    let (cb_sig, _) =
        extract_signature_fingerprint_with_lang(&ts_cb, 1, 4, Some(FileLang::TypeScript));
    assert_eq!(
        cb_sig,
        "export const run = (cb: (x: number) => void): { ok: boolean } =>"
    );

    let ts_type_v1 = ["export type Config = { host: string; port: number };"];
    let ts_type_v2 = ["export type Config = { host: string; port: string };"];
    let (t1, _) =
        extract_signature_fingerprint_with_lang(&ts_type_v1, 1, 1, Some(FileLang::TypeScript));
    let (t2, _) =
        extract_signature_fingerprint_with_lang(&ts_type_v2, 1, 1, Some(FileLang::TypeScript));
    assert_eq!(t1, "export type Config = { host: string; port: number }");
    assert_ne!(t1, t2);

    let ts_iface = ["export interface User {", "  id: string;", "}"];
    let (iface_sig, _) =
        extract_signature_fingerprint_with_lang(&ts_iface, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(iface_sig, "export interface User { id: string; }");

    let ts_cmp = ["export function cmp(flag = a < b) {", "  return flag;", "}"];
    let (cmp_sig, _) =
        extract_signature_fingerprint_with_lang(&ts_cmp, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(cmp_sig, "export function cmp(flag = a < b)");

    let go_empty = [
        "func notify(done chan struct{}, payload interface{}) struct{} {",
        "    return struct{}{}",
        "}",
    ];
    let (go_sig, _) = extract_signature_fingerprint_with_lang(&go_empty, 1, 3, Some(FileLang::Go));
    assert_eq!(
        go_sig,
        "func notify(done chan struct{}, payload interface{}) struct{}"
    );

    let py_v1 = ["def calc(x: int) -> int: return x + 1"];
    let py_v2 = ["def calc(x: int) -> int: return x + 2"];
    let py_v3 = ["def calc(x: float) -> int: return int(x)"];
    let (p1, _) = extract_signature_fingerprint_with_lang(&py_v1, 1, 1, Some(FileLang::Python));
    let (p2, _) = extract_signature_fingerprint_with_lang(&py_v2, 1, 1, Some(FileLang::Python));
    let (p3, _) = extract_signature_fingerprint_with_lang(&py_v3, 1, 1, Some(FileLang::Python));
    assert_eq!(p1, "def calc(x: int) -> int:");
    assert_eq!(p1, p2);
    assert_ne!(p1, p3);

    let cpp_cls = [
        "class Derived :",
        "    public Base {",
        "public:",
        "    int x;",
        "};",
    ];
    let (cpp_sig, cpp_end) =
        extract_signature_fingerprint_with_lang(&cpp_cls, 1, 5, Some(FileLang::Cpp));
    assert_eq!(cpp_sig, "class Derived : public Base");
    assert_eq!(cpp_end, 2);

    let rust_inline_attr = [
        "#[inline] pub fn calc(a: i32) -> i32",
        "{",
        "    a + 1",
        "}",
    ];
    let (rust_sig, _) =
        extract_signature_fingerprint_with_lang(&rust_inline_attr, 1, 4, Some(FileLang::Rust));
    assert_eq!(rust_sig, "pub fn calc(a: i32) -> i32");

    let ts_inline_dec = ["@Injectable() export class Svc {", "  run() {}", "}"];
    let (dec_sig, _) =
        extract_signature_fingerprint_with_lang(&ts_inline_dec, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(dec_sig, "export class Svc");
}

#[tokio::test]
async fn diff_impact_single_base_includes_untracked_code_files() {
    let dir = TempDirGuard::new("diff-impact-single-untracked");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/lib.rs", "pub fn stable(x: i32) -> i32 { x }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write("src/lib.rs", "pub fn stable(x: i32) -> i32 { x + 1 }\n");
    dir.write(
        "src/brand_new.rs",
        "pub fn brand_new_helper(n: usize) -> usize { n * 2 }\n",
    );

    let out = run_diff_impact(
        json!({ "base": "HEAD", "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("### src/brand_new.rs"),
        "expected untracked file in Single base diff:\n{}",
        out.text
    );
    assert!(
        out.text.contains("+ fn brand_new_helper"),
        "expected added symbol for untracked file:\n{}",
        out.text
    );
}

#[tokio::test]
async fn diff_impact_fetches_utf16_git_blobs_and_rejects_binary_blobs() {
    let dir = TempDirGuard::new("diff-impact-utf16-blob");
    run_git_sync(dir.path(), &["init"]);

    let le_src = "export function greet(name: string): string { return name; }\n";
    let be_src = "export function farewell(name: string): string { return name; }\n";
    std::fs::create_dir_all(dir.path().join("src")).expect("create src");
    std::fs::write(dir.path().join("src/u16le.ts"), encode_utf16le_bom(le_src))
        .expect("write utf16le");
    std::fs::write(dir.path().join("src/u16be.ts"), encode_utf16be_bom(be_src))
        .expect("write utf16be");
    std::fs::write(dir.path().join("src/raw.bin"), [0x00u8, 0x01, 0x02, 0x03])
        .expect("write binary");

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "utf16 and binary blobs"]);

    let deadline = Instant::now() + Duration::from_secs(10);
    let head = ContentSource::GitRef("HEAD".to_string());

    let le = fetch_file_content(dir.path(), &head, "src/u16le.ts", deadline)
        .await
        .expect("utf16le git blob should decode");
    assert_eq!(le.as_deref(), Some(le_src));

    let be = fetch_file_content(dir.path(), &head, "src/u16be.ts", deadline)
        .await
        .expect("utf16be git blob should decode");
    assert_eq!(be.as_deref(), Some(be_src));

    let bin = fetch_file_content(dir.path(), &head, "src/raw.bin", deadline).await;
    assert_eq!(bin.unwrap_err(), "binary file");
}

#[tokio::test]
async fn diff_impact_tracks_short_names_lang_gated_ctor_turbofish_and_super_callers() {
    let dir = TempDirGuard::new("diff-impact-caller-fixes");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/utils.ts",
        "\
export function cn(a: string): string {
  return a;
}

export function t(k: string): string {
  return k;
}

export class BaseSvc {
  constructor(url: string) {}
}
",
    );
    dir.write(
        "src/sub.ts",
        "\
import { cn, BaseSvc } from './utils';

export class ChildSvc extends BaseSvc {
  constructor() {
    super('https://example.com');
  }
}

class Unrelated {
  constructor() {
    super();
  }
}

export const cls = cn('btn');
",
    );
    dir.write(
        "src/rust_box.rs",
        "\
pub struct Boxed<T>(pub T);

impl<T> Boxed<T> {
    pub fn new(v: T) -> Self {
        Self(v)
    }

    pub fn constructor(v: T) -> Self {
        Self(v)
    }

    pub fn wrap(v: T) -> Self {
        Self::new(v)
    }
}
",
    );
    dir.write(
        "src/use_box.rs",
        "\
use crate::rust_box::Boxed;

pub fn demo() {
    let _a = Boxed::<i32>::new(1);
    let _b = Boxed::new::<i32>(2);
}
",
    );
    dir.write(
        "src/py_base.py",
        "\
class BaseStore:
    def __init__(self, path):
        self.path = path
",
    );
    dir.write(
        "src/py_sub.py",
        "\
from py_base import BaseStore

class ChildStore(BaseStore):
    def __init__(self):
        super().__init__('data.db')

class OtherSub(OtherBase):
    def __init__(self):
        super().__init__()
",
    );

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write(
        "src/utils.ts",
        "\
export function cn(a: string, b: string): string {
  return a + b;
}

export function t(k: string, ns: string): string {
  return ns + k;
}

export class BaseSvc {
  constructor(url: string, timeoutMs: number) {}
}
",
    );
    dir.write(
        "src/rust_box.rs",
        "\
pub struct Boxed<T>(pub T);

impl<T> Boxed<T> {
    pub fn new(v: T, tag: u8) -> Self {
        let _ = tag;
        Self(v)
    }

    pub fn constructor(v: T, tag: u8) -> Self {
        let _ = tag;
        Self(v)
    }

    pub fn wrap(v: T) -> Self {
        Self::new(v)
    }
}
",
    );
    dir.write(
        "src/py_base.py",
        "\
class BaseStore:
    def __init__(self, path, readonly=False):
        self.path = path
        self.readonly = readonly
",
    );

    let out = run_diff_impact(
        json!({ "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let callers = out.text.split("## Impacted Callers").nth(1).unwrap_or("");
    for expected in [
        "### cn (2 callers)",
        "src/sub.ts:15: export const cls = cn('btn');",
        "t [skipped: noise name]",
        "Boxed<T>::constructor [skipped: noise name]",
        "### Boxed::new (3 callers)",
        "src/rust_box.rs:15: Self::new(v)",
        "src/use_box.rs:4: let _a = Boxed::<i32>::new(1);",
        "src/use_box.rs:5: let _b = Boxed::new::<i32>(2);",
        "### BaseSvc.constructor (via new BaseSvc(...)) (1 caller)",
        "src/sub.ts:5: super('https://example.com');",
        "### BaseStore.__init__ (via BaseStore(...)) (1 caller)",
        "src/py_sub.py:5: super().__init__('data.db')",
    ] {
        assert!(
            callers.contains(expected),
            "missing {expected:?} in Impacted Callers:\n{}",
            out.text
        );
    }
    for forbidden in [
        "Boxed.constructor (via new Boxed",
        "src/sub.ts:11:",
        "src/py_sub.py:9:",
    ] {
        assert!(
            !callers.contains(forbidden),
            "unexpected false hit {forbidden:?} in Impacted Callers:\n{}",
            out.text
        );
    }
}

#[tokio::test]
async fn diff_impact_handles_trait_impl_keys_go_receiver_rename_and_shifted_container_body() {
    let dir = TempDirGuard::new("diff-impact-symbol-fixes");
    run_git_sync(dir.path(), &["init"]);

    dir.write(
        "src/meter.rs",
        "\
pub struct Meter(pub i64);

impl From<u32> for Meter {
    fn from(v: u32) -> Self {
        Self(i64::from(v))
    }
}

impl From<i64> for Meter {
    fn from(v: i64) -> Self {
        Self(v)
    }
}
",
    );
    dir.write(
        "src/server.go",
        "\
package app

type Server struct{}

func (s *Server) Start(addr string) error {
	return nil
}
",
    );
    dir.write(
        "src/holder.ts",
        "\
export class Holder {
  // legacy note outside child methods
  run(): number {
    return 1;
  }
}
",
    );

    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    // Remove only `impl From<u32> for Meter`; `impl From<i64> for Meter` stays intact.
    dir.write(
        "src/meter.rs",
        "\
pub struct Meter(pub i64);

impl From<i64> for Meter {
    fn from(v: i64) -> Self {
        Self(v)
    }
}
",
    );
    // Rename Go receiver variable `s` -> `srv` without changing receiver type `*Server`.
    dir.write(
        "src/server.go",
        "\
package app

type Server struct{}

func (srv *Server) Start(addr string) error {
	return nil
}
",
    );
    // Shift class down by 10 lines, remove container-level comment outside `run()`, and edit `run()`.
    dir.write(
        "src/holder.ts",
        "\
// pad 1
// pad 2
// pad 3
// pad 4
// pad 5
// pad 6
// pad 7
// pad 8
// pad 9
// pad 10
export class Holder {
  run(): number {
    return 2;
  }
}
",
    );

    let out = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("- - fn From<u32> for Meter::from"),
        "expected trait-qualified removed impl method:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("From<i64> for Meter"),
        "untouched second trait impl must not cascade:\n{}",
        out.text
    );
    assert!(
        out.text.contains("~ method (srv *Server) Start"),
        "Go receiver rename should match existing method:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("- - method (s *Server) Start")
            && !out.text.contains("- + method (srv *Server) Start"),
        "Go receiver rename must not trigger remove + add:\n{}",
        out.text
    );
    assert!(
        out.text.contains("~ class Holder [body]"),
        "old-side deletion outside child methods must keep container [body]:\n{}",
        out.text
    );
}

#[tokio::test]
async fn diff_impact_reports_oversized_untracked_source_as_incomplete() {
    let dir = TempDirGuard::new("diff-impact-untracked-limit");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "big.rs",
        &format!("pub fn skipped() {{}}\n//{}", "x".repeat(2 * 1024 * 1024)),
    );
    let out = run_diff_impact(
        json!({"paths":["big.rs"],"with_callers":false}),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error && out.text.contains("big.rs"), "{}", out.text);
    let meta = out.structured_content.unwrap();
    assert_eq!(meta["complete"], false);
    assert_eq!(meta["scan_complete"], false);
    assert_eq!(meta["reasons"], json!(["skipped_files"]));
}

#[tokio::test]
async fn diff_impact_reports_accurate_hint_for_non_ast_untracked_files_only() {
    let dir = TempDirGuard::new("diff-impact-non-ast-untracked");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/lib.rs", "pub fn keep() -> i32 { 1 }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    dir.write("notes.txt", "release checklist\n");

    let out = run_diff_impact(
        json!({ "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains("No git diff changes detected."),
        "expected no-diff header:\n{}",
        out.text
    );
    assert!(
        out.text.contains(
            "Untracked files (1): notes.txt (non-AST, oversized, or over-cap; not eligible for AST symbol diff)"
        ),
        "expected accurate non-AST untracked hint:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("stage or commit"),
        "outdated `stage or commit` advice must not appear:\n{}",
        out.text
    );
}

#[tokio::test]
async fn diff_impact_rejects_windows_drive_relative_and_control_char_paths() {
    let dir = TempDirGuard::new("diff-impact-checked-paths");
    run_git_sync(dir.path(), &["init"]);
    dir.write("src/lib.rs", "pub fn keep() -> i32 { 1 }\n");
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "initial"]);

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);

    for bad in ["C:foo", r"\foo", "/foo/bar"] {
        let bad_path = run_diff_impact(
            json!({ "paths": [bad], "with_callers": false }),
            dir.path(),
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        assert!(
            bad_path.is_error && bad_path.text.contains("Windows drive-relative path"),
            "expected drive-relative rejection for diff_impact path {bad:?}, got: {}",
            bad_path.text
        );

        let bad_cwd = run_diff_impact(
            json!({ "with_callers": false }),
            Path::new(bad),
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        assert!(
            bad_cwd.is_error && bad_cwd.text.contains("Windows drive-relative path"),
            "expected drive-relative rejection for diff_impact cwd {bad:?}, got: {}",
            bad_cwd.text
        );
    }

    let ctrl_path = run_diff_impact(
        json!({ "paths": ["src/a\0b.rs"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(
        ctrl_path.is_error && ctrl_path.text.contains("control characters"),
        "expected control-char rejection for diff_impact path, got: {}",
        ctrl_path.text
    );

    let ctrl_cwd = run_diff_impact(
        json!({ "with_callers": false }),
        Path::new("bad\ncwd"),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        ctrl_cwd.is_error && ctrl_cwd.text.contains("control characters"),
        "expected control-char rejection for diff_impact cwd, got: {}",
        ctrl_cwd.text
    );
}

#[test]
fn signature_stops_on_ts_parenthesized_arrow_return_and_ruby_method_bodies() {
    let ts_union_v1 = [
        "export const make = (x: number): (A | B) => {",
        "  return x > 0 ? a : b;",
        "};",
    ];
    let ts_union_v2 = [
        "export const make = (x: number): (A | B) => {",
        "  const shifted = x + 10;",
        "  return shifted > 5 ? b : a;",
        "};",
    ];
    let (u1, u1_end) =
        extract_signature_fingerprint_with_lang(&ts_union_v1, 1, 3, Some(FileLang::TypeScript));
    let (u2, u2_end) =
        extract_signature_fingerprint_with_lang(&ts_union_v2, 1, 4, Some(FileLang::TypeScript));
    assert_eq!(u1, "export const make = (x: number): (A | B) =>");
    assert_eq!(u1, u2);
    assert_eq!(u1_end, 1);
    assert_eq!(u2_end, 1);

    let ts_paren_fn_v1 =
        ["export const curried = (x: number): ((y: number) => string) => (y) => String(x + y);"];
    let ts_paren_fn_v2 =
        ["export const curried = (x: number): ((y: number) => string) => (y) => `${x}:${y}`;"];
    let (pf1, _) =
        extract_signature_fingerprint_with_lang(&ts_paren_fn_v1, 1, 1, Some(FileLang::TypeScript));
    let (pf2, _) =
        extract_signature_fingerprint_with_lang(&ts_paren_fn_v2, 1, 1, Some(FileLang::TypeScript));
    assert_eq!(
        pf1,
        "export const curried = (x: number): ((y: number) => string) =>"
    );
    assert_eq!(pf1, pf2);

    let ts_cond_ret = [
        "export const cond = <T>(v: T): (T extends string ? number : boolean) => {",
        "  return typeof v === 'string' ? 1 : false;",
        "};",
    ];
    let (cr_sig, cr_end) =
        extract_signature_fingerprint_with_lang(&ts_cond_ret, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(
        cr_sig,
        "export const cond = <T>(v: T): (T extends string ? number : boolean) =>"
    );
    assert_eq!(cr_end, 1);

    let ts_unparen_fn_v1 = [
        "export const mk = (x: number): (y?: number) => string => {",
        "  return (y = 0) => String(x + y);",
        "};",
    ];
    let ts_unparen_fn_v2 = [
        "export const mk = (x: number): (y?: number) => number => {",
        "  return (y = 0) => x + y;",
        "};",
    ];
    let (uf1, _) = extract_signature_fingerprint_with_lang(
        &ts_unparen_fn_v1,
        1,
        3,
        Some(FileLang::TypeScript),
    );
    let (uf2, _) = extract_signature_fingerprint_with_lang(
        &ts_unparen_fn_v2,
        1,
        3,
        Some(FileLang::TypeScript),
    );
    assert_eq!(
        uf1,
        "export const mk = (x: number): (y?: number) => string =>"
    );
    assert_ne!(uf1, uf2);

    let ts_lhs_typed = [
        "export const handler: (x: number) => string = (x) => {",
        "  return String(x);",
        "};",
    ];
    let (lhs_sig, lhs_end) =
        extract_signature_fingerprint_with_lang(&ts_lhs_typed, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(
        lhs_sig,
        "export const handler: (x: number) => string = (x) =>"
    );
    assert_eq!(lhs_end, 1);

    let rb_method_v1 = [
        "def greet(name, role: :member) # comment",
        "  msg = \"hello #{name}\"",
        "  \"#{role}:#{msg.upcase}\"",
        "end",
    ];
    let rb_method_v2 = [
        "def greet(name, role: :member)",
        "  \"#{role}:#{name.downcase}\"",
        "end",
    ];
    let rb_method_sig_changed = [
        "def greet(name, role: :admin)",
        "  \"#{role}:#{name.downcase}\"",
        "end",
    ];
    let (r1, r1_end) =
        extract_signature_fingerprint_with_lang(&rb_method_v1, 1, 4, Some(FileLang::Ruby));
    let (r2, r2_end) =
        extract_signature_fingerprint_with_lang(&rb_method_v2, 1, 3, Some(FileLang::Ruby));
    let (r3, _) =
        extract_signature_fingerprint_with_lang(&rb_method_sig_changed, 1, 3, Some(FileLang::Ruby));
    assert_eq!(r1, "def greet(name, role: :member)");
    assert_eq!(r1, r2);
    assert_eq!(r1_end, 1);
    assert_eq!(r2_end, 1);
    assert_ne!(r1, r3);

    let rb_zero_arg = ["def ping", "  @count += 1", "  :pong", "end"];
    let (rz_sig, rz_end) =
        extract_signature_fingerprint_with_lang(&rb_zero_arg, 1, 4, Some(FileLang::Ruby));
    assert_eq!(rz_sig, "def ping");
    assert_eq!(rz_end, 1);

    let rb_multiline = [
        "def build(",
        "  host,",
        "  port: 8080",
        ")",
        "  connect(host, port)",
        "end",
    ];
    let (rm_sig, rm_end) =
        extract_signature_fingerprint_with_lang(&rb_multiline, 1, 6, Some(FileLang::Ruby));
    assert_eq!(rm_sig, "def build(host, port: 8080)");
    assert_eq!(rm_end, 4);

    let rb_setter = ["def title=(val)", "  @title = val.strip", "end"];
    let (rs_sig, rs_end) =
        extract_signature_fingerprint_with_lang(&rb_setter, 1, 3, Some(FileLang::Ruby));
    assert_eq!(rs_sig, "def title=(val)");
    assert_eq!(rs_end, 1);

    let rb_endless_v1 = ["def square(x) = x * x"];
    let rb_endless_v2 = ["def square(x) = x * x + 1"];
    let (re1, _) =
        extract_signature_fingerprint_with_lang(&rb_endless_v1, 1, 1, Some(FileLang::Ruby));
    let (re2, _) =
        extract_signature_fingerprint_with_lang(&rb_endless_v2, 1, 1, Some(FileLang::Ruby));
    assert_eq!(re1, "def square(x) =");
    assert_eq!(re1, re2);

    let rb_class_v1 = [
        "class Worker < BaseWorker",
        "  def run",
        "    1",
        "  end",
        "end",
    ];
    let rb_class_v2 = [
        "class Worker < BaseWorker",
        "  def run",
        "    2",
        "  end",
        "end",
    ];
    let (rc1, rc1_end) =
        extract_signature_fingerprint_with_lang(&rb_class_v1, 1, 5, Some(FileLang::Ruby));
    let (rc2, _) =
        extract_signature_fingerprint_with_lang(&rb_class_v2, 1, 5, Some(FileLang::Ruby));
    assert_eq!(rc1, "class Worker < BaseWorker");
    assert_eq!(rc1, rc2);
    assert_eq!(rc1_end, 1);
}

#[tokio::test]
async fn diff_impact_ts_parenthesized_arrow_return_body_edit_skips_caller_scan() {
    let dir = TempDirGuard::new("diff-impact-ts-paren-arrow-body");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "src/arrow.ts",
        "type A = { kind: 'a' };\ntype B = { kind: 'b' };\nexport const makeItem = (x: number): (A | B) => {\n  return x > 0 ? { kind: 'a' } : { kind: 'b' };\n};\n",
    );
    dir.write(
        "src/consumer.ts",
        "import { makeItem } from './arrow';\nexport const item = makeItem(1);\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "src/arrow.ts",
        "type A = { kind: 'a' };\ntype B = { kind: 'b' };\nexport const makeItem = (x: number): (A | B) => {\n  const ok = x >= 10;\n  return ok ? { kind: 'a' } : { kind: 'b' };\n};\n",
    );

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let body_out = run_diff_impact(
        json!({ "paths": ["src/arrow.ts"], "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!body_out.is_error, "unexpected error: {}", body_out.text);
    assert!(
        body_out.text.contains("makeItem [body]")
            && !body_out.text.contains("[SIG CHANGED]")
            && !body_out.text.contains("## Impacted Callers"),
        "body-only edit to TS parenthesized arrow return function must not report SIG CHANGED:\n{}",
        body_out.text
    );

    dir.write(
        "src/arrow.ts",
        "type A = { kind: 'a' };\ntype B = { kind: 'b' };\nexport const makeItem = (x: number, flag: boolean): (A | B) => {\n  return flag && x >= 10 ? { kind: 'a' } : { kind: 'b' };\n};\n",
    );
    let sig_out = run_diff_impact(
        json!({ "paths": ["src/arrow.ts"], "with_callers": true }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!sig_out.is_error, "unexpected error: {}", sig_out.text);
    assert!(
        sig_out.text.contains("makeItem [SIG CHANGED]")
            && sig_out.text.contains("src/consumer.ts:2:"),
        "expected SIG CHANGED + caller scan when parameter changes:\n{}",
        sig_out.text
    );
}

#[tokio::test]
async fn signature_and_diff_impact_detect_js_ts_private_hash_method_changes() {
    let ts_priv_v1 = [
        "  #compute(a: number): number {",
        "    return a * 2;",
        "  }",
    ];
    let ts_priv_v2 = [
        "  #compute(a: number, b: string): number {",
        "    return a * 2 + b.length;",
        "  }",
    ];
    let (s1, _) =
        extract_signature_fingerprint_with_lang(&ts_priv_v1, 1, 3, Some(FileLang::TypeScript));
    let (s2, _) =
        extract_signature_fingerprint_with_lang(&ts_priv_v2, 1, 3, Some(FileLang::TypeScript));
    assert_eq!(s1, "#compute(a: number): number");
    assert_eq!(s2, "#compute(a: number, b: string): number");
    assert_ne!(s1, s2);

    let js_async_v1 = ["  async #load(url) {", "    return url;", "  }"];
    let js_async_v2 = ["  async #load(url, opts) {", "    return url;", "  }"];
    let (j1, _) =
        extract_signature_fingerprint_with_lang(&js_async_v1, 1, 3, Some(FileLang::JavaScript));
    let (j2, _) =
        extract_signature_fingerprint_with_lang(&js_async_v2, 1, 3, Some(FileLang::JavaScript));
    assert_eq!(j1, "async #load(url)");
    assert_eq!(j2, "async #load(url, opts)");
    assert_ne!(j1, j2);

    let ts_dec_priv = [
        "  @memoize()",
        "  #calc(x: number): number {",
        "    return x;",
        "  }",
    ];
    let (dec_sig, _) =
        extract_signature_fingerprint_with_lang(&ts_dec_priv, 1, 4, Some(FileLang::TypeScript));
    assert_eq!(dec_sig, "#calc(x: number): number");

    let py_commented = [
        "# leading python comment",
        "def work(x: int) -> int: # inline comment",
        "    return x",
    ];
    let (py_sig, _) =
        extract_signature_fingerprint_with_lang(&py_commented, 1, 3, Some(FileLang::Python));
    assert_eq!(py_sig, "def work(x: int) -> int:");

    // E2E diff_impact: body-only vs signature edit on JS/TS `#method(...)`
    let dir = TempDirGuard::new("diff-impact-ts-private-hash-method");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "src/vault.ts",
        "\
export class Vault {
  #compute(a: number): number {
    return a * 2;
  }

  async #fetch(id: string): Promise<number> {
    return id.length;
  }
}
",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "src/vault.ts",
        "\
export class Vault {
  #compute(a: number): number {
    return a * 3;
  }

  async #fetch(id: string): Promise<number> {
    return id.length;
  }
}
",
    );
    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let body_out = run_diff_impact(
        json!({ "paths": ["src/vault.ts"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!body_out.is_error, "unexpected error: {}", body_out.text);
    assert!(
        body_out.text.contains("method Vault::#compute [body]")
            && !body_out.text.contains("[SIG CHANGED]"),
        "body-only edit on #compute must stay [body]:\n{}",
        body_out.text
    );

    dir.write(
        "src/vault.ts",
        "\
export class Vault {
  #compute(a: number, factor: number): number {
    return a * factor;
  }

  async #fetch(id: string, strict: boolean): Promise<number> {
    return strict ? id.length : 0;
  }
}
",
    );
    let sig_out = run_diff_impact(
        json!({ "paths": ["src/vault.ts"], "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!sig_out.is_error, "unexpected error: {}", sig_out.text);
    assert!(
        sig_out
            .text
            .contains("method Vault::#compute [SIG CHANGED]")
            && sig_out.text.contains("method Vault::#fetch [SIG CHANGED]"),
        "signature edits on JS/TS private #methods must report [SIG CHANGED]:\n{}",
        sig_out.text
    );
}

#[tokio::test]
async fn list_untracked_files_strips_truncation_markers_and_reports_timeout_or_failure() {
    use crate::diff_impact::format::{
        DiffImpactRenderInput, format_diff_impact_output, format_no_diff_output,
    };
    use crate::diff_impact::git::{
        MAX_UNTRACKED_OUTPUT_BYTES, list_untracked_files, parse_untracked_ls_files_output,
    };
    use agyrs_core::process::ExecOutput;

    // 1) Truncation marker stripping: drop the seam record and both partial neighbors, keep valid paths.
    let truncated_out = ExecOutput {
        exit_code: Some(0),
        stdout: "src/ok_head.rs\0src/cut_head_part\n...[truncated 4096 bytes]...\ncut_tail_part.rs\0dir with spaces/ok_tail.rs\0".to_string(),
        stderr: String::new(),
        timed_out: false,
        error: None,
    };
    let parsed_trunc = parse_untracked_ls_files_output(
        &truncated_out,
        Some("src/ok_head.rs\0src/cut_head_part".len()),
        MAX_UNTRACKED_OUTPUT_BYTES,
    );
    let literal = ExecOutput {
        stdout: "src/...[truncated 4096 bytes]file.rs\0".into(),
        ..truncated_out.clone()
    };
    let unchanged = parse_untracked_ls_files_output(&literal, None, MAX_UNTRACKED_OUTPUT_BYTES);
    assert_eq!(unchanged.files, ["src/...[truncated 4096 bytes]file.rs"]);
    assert!(unchanged.incomplete_reason.is_none());
    assert_eq!(
        parsed_trunc.files,
        vec![
            "src/ok_head.rs".to_string(),
            "dir with spaces/ok_tail.rs".to_string(),
        ]
    );
    assert!(
        parsed_trunc
            .incomplete_reason
            .as_deref()
            .is_some_and(|r| r.contains("truncated")),
        "expected incomplete_reason on truncation seam: {:?}",
        parsed_trunc.incomplete_reason
    );
    assert!(
        !parsed_trunc
            .files
            .iter()
            .any(|f| f.contains("truncated") || f.contains("cut_")),
        "marker or partial seam fragments must never survive: {:?}",
        parsed_trunc.files
    );

    // 2) Trailing unterminated fragment (missing final NUL) or output > cap sets incomplete_reason.
    let unterminated = ExecOutput {
        exit_code: Some(0),
        stdout: "src/complete.rs\0src/partial_without_nul".to_string(),
        stderr: String::new(),
        timed_out: false,
        error: None,
    };
    let parsed_unterm =
        parse_untracked_ls_files_output(&unterminated, None, MAX_UNTRACKED_OUTPUT_BYTES);
    assert_eq!(parsed_unterm.files, vec!["src/complete.rs".to_string()]);
    assert!(parsed_unterm.incomplete_reason.is_some());

    let over_cap = ExecOutput {
        exit_code: Some(0),
        stdout: "a.rs\0b.rs\0".to_string(),
        stderr: String::new(),
        timed_out: false,
        error: None,
    };
    let parsed_over = parse_untracked_ls_files_output(&over_cap, None, 4);
    assert_eq!(
        parsed_over.files,
        vec!["a.rs".to_string(), "b.rs".to_string()]
    );
    assert!(parsed_over.incomplete_reason.is_some());

    // 3) Timeout and spawn/non-zero failures set incomplete_reason and return empty files.
    let timed_out = ExecOutput {
        exit_code: None,
        stdout: "src/ignored.rs\0".to_string(),
        stderr: String::new(),
        timed_out: true,
        error: None,
    };
    let parsed_timeout =
        parse_untracked_ls_files_output(&timed_out, None, MAX_UNTRACKED_OUTPUT_BYTES);
    assert!(parsed_timeout.files.is_empty());
    assert!(
        parsed_timeout
            .incomplete_reason
            .as_deref()
            .is_some_and(|r| r.contains("timed out")),
        "{:?}",
        parsed_timeout.incomplete_reason
    );

    let failed = ExecOutput {
        exit_code: Some(128),
        stdout: String::new(),
        stderr: "fatal: not a git repository".to_string(),
        timed_out: false,
        error: None,
    };
    let parsed_failed = parse_untracked_ls_files_output(&failed, None, MAX_UNTRACKED_OUTPUT_BYTES);
    assert!(parsed_failed.files.is_empty());
    assert!(
        parsed_failed
            .incomplete_reason
            .as_deref()
            .is_some_and(|r| r.contains("not a git repository")),
        "{:?}",
        parsed_failed.incomplete_reason
    );

    // 4) Real git invocation in a non-git directory surfaces incomplete_reason instead of silent empty.
    let non_git = TempDirGuard::new("untracked-non-git");
    non_git.write("hello.txt", "world\n");
    let live_res =
        list_untracked_files(non_git.path(), &[], Instant::now() + Duration::from_secs(5)).await;
    assert!(live_res.files.is_empty());
    assert!(
        live_res.incomplete_reason.is_some(),
        "non-git directory must report incomplete_reason"
    );

    // 5) Real git invocation with spaced/non-ASCII untracked filenames preserves exact -z paths.
    let git_dir = TempDirGuard::new("untracked-z-paths");
    run_git_sync(git_dir.path(), &["init"]);
    git_dir.write("a.txt", "init\n");
    run_git_sync(git_dir.path(), &["add", "a.txt"]);
    run_git_sync(git_dir.path(), &["commit", "-m", "init"]);
    git_dir.write("dir with space/中文文件.rs", "pub fn ok() {}\n");
    let z_res =
        list_untracked_files(git_dir.path(), &[], Instant::now() + Duration::from_secs(5)).await;
    assert_eq!(z_res.incomplete_reason, None);
    assert_eq!(z_res.files, vec!["dir with space/中文文件.rs".to_string()]);

    // 6) Both diff_impact renderers surface `[warning: ...]` when untracked_incomplete_reason is present.
    let reason = parsed_timeout
        .incomplete_reason
        .as_deref()
        .expect("timeout reason");
    let no_diff = format_no_diff_output(&parsed_trunc.files, Some(reason));
    assert!(
        no_diff.contains("[warning: git ls-files timed out]"),
        "{no_diff}"
    );
    let with_diff = format_diff_impact_output(&DiffImpactRenderInput {
        scope_label: "HEAD..WORKTREE",
        summaries: &[],
        caller_reports: &[],
        with_callers: false,
        caller_scan_truncated: false,
        skipped_caller_symbols: &[],
        noise_skipped_symbols: &[],
        diff_truncated: false,
        untracked_files: &parsed_trunc.files,
        untracked_incomplete_reason: Some(reason),
        max_chars: 4_000,
        max_bytes: 4_000,
    })
    .text;
    assert!(
        with_diff.contains("[warning: git ls-files timed out]"),
        "{with_diff}"
    );
}

#[tokio::test]
async fn diff_impact_uses_single_line_header_fingerprint_for_markdown_toml_yaml() {
    let md_v1 = ["## Overview", "First paragraph.", "More details."];
    let md_v2 = ["## Overview", "Updated paragraph.", "Extra line."];
    let md_renamed = ["## Architecture", "Updated paragraph.", "Extra line."];
    assert_eq!(
        extract_signature_fingerprint_with_lang(&md_v1, 1, 3, Some(FileLang::Markdown)),
        ("## Overview".to_string(), 1)
    );
    assert_eq!(
        extract_signature_fingerprint_with_lang(&md_v1, 1, 3, Some(FileLang::Markdown)),
        extract_signature_fingerprint_with_lang(&md_v2, 1, 3, Some(FileLang::Markdown))
    );
    assert_ne!(
        extract_signature_fingerprint_with_lang(&md_v1, 1, 3, Some(FileLang::Markdown)),
        extract_signature_fingerprint_with_lang(&md_renamed, 1, 3, Some(FileLang::Markdown))
    );

    let toml_v1 = ["[dependencies]", "serde = \"1.0\""];
    let toml_v2 = ["[dependencies]", "serde = \"1.0\"", "tokio = \"1.0\""];
    assert_eq!(
        extract_signature_fingerprint_with_lang(&toml_v1, 1, 2, Some(FileLang::Toml)),
        ("[dependencies]".to_string(), 1)
    );
    assert_eq!(
        extract_signature_fingerprint_with_lang(&toml_v1, 1, 2, Some(FileLang::Toml)),
        extract_signature_fingerprint_with_lang(&toml_v2, 1, 3, Some(FileLang::Toml))
    );

    let yaml_v1 = ["jobs:", "  build:", "    runs-on: ubuntu-latest"];
    let yaml_v2 = ["jobs:", "  test:", "    runs-on: windows-latest"];
    assert_eq!(
        extract_signature_fingerprint_with_lang(&yaml_v1, 1, 3, Some(FileLang::Yaml)),
        ("jobs:".to_string(), 1)
    );
    assert_eq!(
        extract_signature_fingerprint_with_lang(&yaml_v1, 1, 3, Some(FileLang::Yaml)),
        extract_signature_fingerprint_with_lang(&yaml_v2, 1, 3, Some(FileLang::Yaml))
    );

    let dir = TempDirGuard::new("diff-impact-single-line-headers");
    run_git_sync(dir.path(), &["init"]);
    dir.write(
        "README.md",
        "# Title\n\nIntro\n\n## Guide\nStep one.\n\n## Unchanged\nKeep.\n",
    );
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\nfeatures = [\n  \"a\",\n]\n",
    );
    dir.write("ci.yaml", "jobs:\n  build:\n    runs-on: ubuntu-latest\n");
    dir.write(
        "steps.yml",
        "steps:\n  - name: test\n    env:\n      OLD: 1\n",
    );
    run_git_sync(dir.path(), &["add", "."]);
    run_git_sync(dir.path(), &["commit", "-m", "init"]);

    dir.write(
        "README.md",
        "# Title\n\nIntro\n\n## Guide\nStep one updated.\n\n## Unchanged\nKeep.\n",
    );
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\n\n[dependencies]\nfeatures = [\n  \"b\",\n]\nbar = \"1\"\n",
    );
    dir.write("ci.yaml", "jobs:\n  build:\n    runs-on: windows-latest\n");
    dir.write(
        "steps.yml",
        "steps:\n  - name: test\n    env:\n      NEW: 1\n",
    );

    let out = run_diff_impact(
        json!({ "base": "HEAD", "with_callers": false }),
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        !out.text.contains("[SIG CHANGED]"),
        "body edits in Markdown/TOML/YAML must not emit [SIG CHANGED]:\n{}",
        out.text
    );
    assert!(
        out.text.contains("~ h2 Title::Guide [body]")
            && out.text.contains("~ key dependencies::features [body]")
            && out.text.contains("+ key dependencies::bar")
            && out.text.contains("~ key jobs::build [body]")
            && out.text.contains("~ key jobs::build::runs-on [body]")
            && !out.text.contains("~ key jobs [body]"),
        "body edits must still surface as [body] / Added:\n{}",
        out.text
    );
    assert!(
        out.text.contains("- key steps::test::env::OLD")
            && out.text.contains("+ key steps::test::env::NEW"),
        "renamed YAML keys must surface as removed and added:\n{}",
        out.text
    );
}

#[tokio::test]
async fn qualified_caller_filter_keeps_uppercase_const_and_rust_value_receivers() {
    use crate::diff_impact::callers_filter::is_qualified_match_rejected;

    // Non-Rust languages: SCREAMING_SNAKE_CASE / all-caps constants and single-letter receivers
    // must NOT be filtered as rival PascalCase classes, while rival PascalCase types still are.
    for (line, owner, lang, expected_rejected) in [
        (
            "API_CLIENT.send(req)",
            "Client",
            Some(FileLang::TypeScript),
            false,
        ),
        (
            "DB_POOL.send(req)",
            "Client",
            Some(FileLang::JavaScript),
            false,
        ),
        ("DB.send(req)", "Client", Some(FileLang::Python), false),
        ("T.send(req)", "Client", Some(FileLang::TypeScript), false),
        (
            "OtherClient.send(req)",
            "Client",
            Some(FileLang::TypeScript),
            true,
        ),
        (
            "Client.send(req)",
            "Client",
            Some(FileLang::TypeScript),
            false,
        ),
        // Rust `.` is always instance/value access (never a static qualifier), while `::` still filters.
        ("SESSION.list()", "Session", Some(FileLang::Rust), false),
        ("GlobalState.list()", "Session", Some(FileLang::Rust), false),
        ("OtherStruct::list()", "Session", Some(FileLang::Rust), true),
        ("Session::list()", "Session", Some(FileLang::Rust), false),
        ("Self::list()", "Session", Some(FileLang::Rust), false),
    ] {
        let method = if line.contains("send") {
            "send"
        } else {
            "list"
        };
        let start = line.find(method).expect("method token");
        let end = start + method.len();
        assert_eq!(
            is_qualified_match_rejected(line, start, end, owner, lang),
            expected_rejected,
            "mismatch for line={line:?}, owner={owner:?}, lang={lang:?}"
        );
    }

    // End-to-end check via `run_symbol_refs_request` with qualified owner (`Client::send` & `Session::list`).
    let dir = TempDirGuard::new("refs-uppercase-receivers");
    dir.write(
        "src/client.ts",
        "export class Client {\n  send(v: string, retry: boolean): void {}\n}\nexport const API_CLIENT = new Client();\n",
    );
    dir.write(
        "src/other.ts",
        "class OtherClient {\n  send(v: string): void {}\n}\n",
    );
    dir.write(
        "src/use_ts.ts",
        "import { API_CLIENT } from './client';\nAPI_CLIENT.send('ok');\nOtherClient.send('static-skip');\n",
    );
    dir.write(
        "src/session.rs",
        "pub struct Session;\nimpl Session {\n    pub fn list(&self, limit: usize) -> usize { limit }\n}\n",
    );
    dir.write(
        "src/use_rs.rs",
        "use crate::session::Session;\npub struct GlobalState;\nimpl GlobalState { pub fn list(&self) -> usize { 1 } }\npub fn call_it(SESSION: &Session, gs: &GlobalState) {\n    let _ = SESSION.list();\n    let _ = GlobalState.list();\n    let _ = OtherStruct::list();\n}\n",
    );

    let ts_refs = crate::run_symbol_refs_request(
        crate::SymbolRefsRequest {
            symbol: "Client::send".to_string(),
            ..crate::SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!ts_refs.is_error, "{}", ts_refs.text);
    assert!(
        ts_refs.text.contains("src/use_ts.ts:2"),
        "SCREAMING_SNAKE_CASE receiver must remain in refs:\n{}",
        ts_refs.text
    );
    assert!(
        !ts_refs.text.contains("OtherClient.send('static-skip')"),
        "rival PascalCase static call must still be rejected:\n{}",
        ts_refs.text
    );

    let rs_refs = crate::run_symbol_refs_request(
        crate::SymbolRefsRequest {
            symbol: "Session::list".to_string(),
            ..crate::SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!rs_refs.is_error, "{}", rs_refs.text);
    assert!(
        rs_refs.text.contains("src/use_rs.rs:5") && rs_refs.text.contains("src/use_rs.rs:6"),
        "Rust dot-receiver calls must be preserved:\n{}",
        rs_refs.text
    );
    assert!(
        !rs_refs.text.contains("OtherStruct::list()"),
        "Rust rival :: static call must still be rejected:\n{}",
        rs_refs.text
    );
}

#[tokio::test]
async fn barrel_expansion_binds_ast_cache_to_handle_fingerprint() {
    use agyrs_core::AstBundleRequest;
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::OnceLock;

    static BARREL_TEST_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = BARREL_TEST_ENGINE.get_or_init(WorkspaceEngine::new_default);

    let dir = TempDirGuard::new("barrel-handle-fp");
    dir.write(
        "package.json",
        r#"{ "name": "barrel-fp", "private": true }"#,
    );
    dir.write(
        "src/def.ts",
        "export function targetApi(): number {\n  return 1;\n}\n",
    );
    dir.write("src/index.ts", "export { targetApi } from './def';\n");
    dir.write(
        "src/consumer.ts",
        "import { targetApi } from './index';\nexport const val = targetApi();\n",
    );

    let barrel_abs = canonicalize_best_effort(&dir.path().join("src/index.ts"));
    let fp_v1 = FileFingerprint::from_path(&barrel_abs).expect("fp v1");

    let out1 = crate::run_symbol_refs_request(
        crate::SymbolRefsRequest {
            symbol: "targetApi".to_string(),
            def_file: Some("src/def.ts".to_string()),
            ..crate::SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out1.is_error, "{}", out1.text);
    assert!(
        out1.text.contains("## Confirmed Importers (1)") && out1.text.contains("src/consumer.ts:2"),
        "expected confirmed importer via barrel:\n{}",
        out1.text
    );
    let want = AstBundleRequest {
        symbols: true,
        noise_spans: false,
        imports: true,
    };
    let cached_v1 = engine
        .ast_cache()
        .get_cached_bundle_canonical(&barrel_abs, fp_v1, want)
        .expect("cold barrel read must populate ast_cache under handle fp_v1");
    assert!(cached_v1.imports.is_some());

    // Update the barrel file on disk with a different length; subsequent run must miss stale fp_v1
    // and reflect the removed re-export cleanly.
    dir.write(
        "src/index.ts",
        "// re-export removed from barrel\nexport const unrelated = 1;\n",
    );
    let fp_v2 = FileFingerprint::from_path(&barrel_abs).expect("fp v2");
    assert_ne!(fp_v1, fp_v2);

    let out2 = crate::run_symbol_refs_request(
        crate::SymbolRefsRequest {
            symbol: "targetApi".to_string(),
            def_file: Some("src/def.ts".to_string()),
            ..crate::SymbolRefsRequest::default()
        },
        dir.path(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out2.is_error, "{}", out2.text);
    assert!(
        !out2.text.contains("## Confirmed Importers"),
        "updated barrel must not serve stale cached re-export:\n{}",
        out2.text
    );
    assert!(
        engine
            .ast_cache()
            .get_cached_bundle_canonical(&barrel_abs, fp_v2, want)
            .is_some(),
        "re-read barrel must be cached under updated fp_v2"
    );
}

#[tokio::test]
async fn bounded_source_reads_use_disk_after_the_ram_snapshot() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let ws = TempDirGuard::watched("bounded-source");
    ws.write("lib.ts", "export function beforeUpdate() {}\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    let repo = engine.get_or_create_repo(ws.path());
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    for tool in ["pack", "repo_map", "refs"] {
        let source = repo.root().join("lib.ts");
        ws.write("lib.ts", "export function beforeUpdate() {}\n");
        engine.invalidate_paths(std::slice::from_ref(&source));
        repo.sync_if_needed(true);
        assert!(repo.read_state().watcher_active);
        crate::workspace_io::cached_read_test_hook::register(
            source,
            "export function currentDefinitionWithLongerName() {}\n".into(),
        );
        let ast = Arc::new(TreeSitterAstAnalyzer);
        let out = match tool {
            "pack" => {
                crate::run_pack_context(json!({"paths": ["lib.ts"]}), repo.root(), cfg, ast).await
            }
            "repo_map" => {
                crate::run_repo_map(
                    json!({"paths": ["lib.ts"], "mode": "names"}),
                    repo.root(),
                    cfg,
                    ast,
                )
                .await
            }
            _ => {
                crate::run_symbol_refs(
                    json!({"symbol": "currentDefinitionWithLongerName", "def_file":"lib.ts"}),
                    repo.root(),
                    cfg,
                    ast,
                )
                .await
            }
        };
        assert!(
            !out.is_error
                && out.text.contains("currentDefinitionWithLongerName")
                && !out.text.contains("beforeUpdate"),
            "{tool}: {}",
            out.text
        );
        if tool == "refs" {
            assert!(out.text.contains("Definitions (1)"), "{}", out.text);
        }
    }
    repo.stop_watcher();
}

#[tokio::test]
async fn scoped_diff_checks_callers_outside_the_diff_before_serving_cached_results() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    let ws = TempDirGuard::watched("caller-drift");
    ws.write(
        "src/def.ts",
        "export function computeAmount(x: number) { return x; }\n",
    );
    ws.write("src/old.ts", "export const amount = computeAmount(1);\n");
    ws.write("src/consumer.ts", "export const amount = 0;\n");
    ws.write("src/index.ts", "export const marker = 0;\n");
    run_git_sync(ws.path(), &["init", "-q"]);
    run_git_sync(ws.path(), &["add", "."]);
    run_git_sync(ws.path(), &["commit", "-qm", "init"]);
    ws.write(
        "src/def.ts",
        "export function computeAmount(x: number, y: number) { return x + y; }\n",
    );

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let repo = engine.get_or_create_repo(ws.path());
    repo.sync_if_needed(true);
    assert!(repo.read_state().watcher_active);
    let args = json!({"paths": ["src/def.ts"], "with_callers": true});
    let initial_key = crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), || {});
    let first = run_diff_impact(
        args.clone(),
        repo.root(),
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(first.text.contains("src/old.ts"), "{}", first.text);
    assert_eq!(
        engine.get_diff_cache(initial_key.get().unwrap()).as_deref(),
        Some(first.text.as_str())
    );
    let hit = run_diff_impact(
        args.clone(),
        repo.root(),
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert_eq!(hit, first);

    let src = repo.root().join("src");
    let changed_key = crate::diff_impact::register_post_sync_hook(
        repo.root().to_owned(),
        move || {
            std::fs::remove_file(src.join("old.ts")).unwrap();
            std::fs::write(src.join("consumer.ts"), "import { computeAmount } from './index';\nexport const amount = computeAmount(2, 3);\n").unwrap();
            std::fs::write(
                src.join("index.ts"),
                "export { computeAmount } from './def';\n",
            )
            .unwrap();
            std::fs::write(
                src.join("new.ts"),
                "export const amount = computeAmount(4, 5);\n",
            )
            .unwrap();
        },
    );
    let actual = run_diff_impact(args, repo.root(), cfg, Arc::new(TreeSitterAstAnalyzer)).await;
    assert!(
        !actual.is_error
            && !actual.text.contains("src/old.ts")
            && actual.text.contains("src/new.ts")
            && actual.text.contains("src/consumer.ts"),
        "{}",
        actual.text
    );
    assert!(engine.get_diff_cache(changed_key.get().unwrap()).is_none());
    // Change a caller after Git validation, while the result is being assembled.
    engine.invalidate_paths(&[repo.root().join("src")]);
    repo.sync_if_needed(true);
    let late_key = crate::diff_impact::register_post_sync_hook(repo.root().to_owned(), || {});
    crate::workspace_io::cached_read_test_hook::register(repo.root().join("src/consumer.ts"),
        "import { computeAmount } from './index';\nexport const amount = computeAmount(200, 333);\n".into());
    let late = run_diff_impact(
        json!({"paths":["src/def.ts"], "with_callers":true, "max_callers_per_symbol":7}),
        repo.root(),
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(
        late.text.contains("computeAmount(200, 333)"),
        "{}",
        late.text
    );
    assert!(engine.get_diff_cache(late_key.get().unwrap()).is_none());
    repo.stop_watcher();
}
#[tokio::test]
async fn diff_impact_detects_stale_ram_and_skips_poisoning_diff_cache() {
    use agyrs_core::workspace::{RepoHandle, WorkspaceEngine};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    struct WatchedRepoGuard {
        path: PathBuf,
        hook_key: Option<PathBuf>,
        repo: Option<Arc<RepoHandle>>,
    }
    impl Drop for WatchedRepoGuard {
        fn drop(&mut self) {
            if let Some(ref key) = self.hook_key {
                crate::diff_impact::clear_post_sync_hook(key);
            }
            if let Some(ref repo) = self.repo {
                repo.stop_watcher();
            }
            for _ in 0..20 {
                if !self.path.exists() || std::fs::remove_dir_all(&self.path).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    // Create repo outside `std::env::temp_dir()` so the real OS watcher is active
    // (`watcher_active == true`) and `diff_cache` is armed.
    let workspace_target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .join("target");
    let base_dir = workspace_target.join(format!(
        "agy-analyze-stale-ram-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(base_dir.join("src")).expect("create watched test dir");
    let mut guard = WatchedRepoGuard {
        path: base_dir.clone(),
        hook_key: None,
        repo: None,
    };

    let calc_path = base_dir.join("src/calc.rs");
    std::fs::write(
        &calc_path,
        "pub fn compute_fee(a: i32) -> i32 {\n    a + 1\n}\n",
    )
    .expect("write v1");
    run_git_sync(&base_dir, &["init", "-q"]);
    run_git_sync(&base_dir, &["add", "."]);
    run_git_sync(&base_dir, &["commit", "-qm", "init"]);

    // Working-tree v2 cached into WorkspaceEngine RAM under an active OS watcher.
    let v2 = "pub fn compute_fee(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
    std::fs::write(&calc_path, v2).expect("write v2");

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let repo = engine.get_or_create_repo(&base_dir);
    let repo_root_key = repo.root().to_path_buf();
    guard.hook_key = Some(repo_root_key.clone());
    guard.repo = Some(Arc::clone(&repo));

    repo.sync_if_needed(true);
    std::thread::sleep(Duration::from_millis(50));
    repo.sync_if_needed(true);
    {
        let st = repo.read_state();
        assert!(
            st.watcher_active,
            "real OS watcher must be active outside std::env::temp_dir()"
        );
        let &idx = st.path_to_idx.get("src/calc.rs").expect("calc.rs indexed");
        assert_eq!(st.files[idx].text.as_deref(), Some(v2));
    }

    let analyzer: Arc<dyn agyrs_core::AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

    // 1) Simulate watcher lag: overwrite src/calc.rs directly on disk (bypassing write-through)
    //    right after `sync_if_needed(false)` and `diff_cache_key` capture, shifting both line span
    //    and function signature to v3 while RAM still holds v2.
    let v3 = "// header 1\n// header 2\npub fn compute_fee(a: i32, b: i32, c: i32) -> i32 {\n    a + b + c\n}\n";
    let calc_for_v3 = calc_path.clone();
    let key1_slot = crate::diff_impact::register_post_sync_hook(repo_root_key.clone(), move || {
        std::fs::write(&calc_for_v3, v3).expect("write bypassing write-through");
    });

    let out1 = run_diff_impact(
        json!({ "with_callers": false }),
        &base_dir,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out1.is_error, "run1 error: {}", out1.text);
    let key1 = key1_slot
        .get()
        .expect("diff_cache_key must be armed when watcher_active == true");
    assert!(
        out1.text.contains("fn compute_fee [SIG CHANGED] (L3-L5)")
            && out1
                .text
                .contains("after:  pub fn compute_fee(a: i32, b: i32, c: i32) -> i32"),
        "run1 must reflect disk v3 instead of stale RAM v2:\n{}",
        out1.text
    );
    assert!(
        !out1
            .text
            .contains("after:  pub fn compute_fee(a: i32, b: i32) -> i32"),
        "run1 leaked stale RAM v2 signature:\n{}",
        out1.text
    );
    assert!(
        engine.get_diff_cache(key1).is_none(),
        "stale RAM detection must skip put_diff_cache for old (cgen, wgen) key"
    );

    // 2) Immediately run diff_impact again with another direct disk update (v4): even if
    //    (cgen, wgen) has not advanced yet, run2 must NOT hit a torn cached entry from run1.
    let v4 = "// header 1\n// header 2\n// header 3\n// header 4\npub fn compute_fee(a: i32, b: i32, c: i32, d: i32) -> i32 {\n    a + b + c + d\n}\n";
    let calc_for_v4 = calc_path.clone();
    let key2_slot = crate::diff_impact::register_post_sync_hook(repo_root_key.clone(), move || {
        std::fs::write(&calc_for_v4, v4).expect("write bypassing write-through");
    });

    let out2 = run_diff_impact(
        json!({ "with_callers": false }),
        &base_dir,
        cfg,
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out2.is_error, "run2 error: {}", out2.text);
    let key2 = key2_slot
        .get()
        .expect("diff_cache_key must be armed on run2");
    assert!(
        out2.text.contains("fn compute_fee [SIG CHANGED] (L5-L7)")
            && out2
                .text
                .contains("after:  pub fn compute_fee(a: i32, b: i32, c: i32, d: i32) -> i32"),
        "run2 must reflect disk v4 without hitting torn cache:\n{}",
        out2.text
    );
    assert!(
        !out2
            .text
            .contains("after:  pub fn compute_fee(a: i32, b: i32, c: i32) -> i32"),
        "run2 returned stale v3 result:\n{}",
        out2.text
    );
    assert!(
        engine.get_diff_cache(key2).is_none(),
        "run2 with stale RAM must also skip put_diff_cache"
    );

    // 3) Once RAM is freshly synchronized with disk v4, a clean run populates diff_cache normally.
    engine.invalidate_paths(std::slice::from_ref(&calc_path));
    repo.sync_if_needed(true);
    let key3_slot = crate::diff_impact::register_post_sync_hook(repo_root_key, || {});
    let out3 = run_diff_impact(json!({ "with_callers": false }), &base_dir, cfg, analyzer).await;
    assert!(!out3.is_error, "run3 error: {}", out3.text);
    let key3 = key3_slot
        .get()
        .expect("diff_cache_key must be armed on clean run3");
    assert!(
        out3.text.contains("fn compute_fee [SIG CHANGED] (L5-L7)")
            && out3
                .text
                .contains("after:  pub fn compute_fee(a: i32, b: i32, c: i32, d: i32) -> i32"),
        "clean run3 mismatch:\n{}",
        out3.text
    );
    assert_eq!(
        engine.get_diff_cache(key3).as_deref(),
        Some(out3.text.as_str()),
        "clean run3 with matching disk fingerprint must populate diff_cache"
    );
}
