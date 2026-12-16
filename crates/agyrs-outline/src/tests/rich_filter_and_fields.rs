//! Unit tests for B5 E2E, B6 signatures, B7 trailing newlines, U4 UX, F3 qualified filter, and F4 fields.

use super::{TempWorkspace, block_on};
use crate::run_quick_outline;
use agyrs_core::ToolRuntimeConfig;
use serde_json::json;

#[test]
fn b5_exported_only_e2e_hides_private_impl_keeps_pub_ancestors() {
    let ws = TempWorkspace::new("b5_e2e");
    ws.write(
        "lib.rs",
        "\
pub trait Store {
    type Item;
    fn load(&self) -> Option<Self::Item>;
}

pub struct Cache;

impl Cache {
    pub fn open() -> Self {
        let marker_open = 1;
        let _ = marker_open;
        Self
    }
    fn private_clear(&mut self) {
        let marker_private_clear = 2;
        let _ = marker_private_clear;
    }
}

impl PrivateOnly {
    fn hidden_method(&self) {}
}

#[macro_export]
macro_rules! exported_mac {
    () => {};
}

macro_rules! local_mac {
    () => {};
}
",
    );
    let cfg = ToolRuntimeConfig::default();

    let out = block_on(run_quick_outline(
        json!({ "paths": ["lib.rs"], "exported_only": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(out.text.contains("[trait] Store"));
    assert!(out.text.contains("[type] Item"));
    assert!(out.text.contains("[fn] load"));
    assert!(
        out.text.contains("[impl] Cache"),
        "must retain Cache container for pub fn open:\n{}",
        out.text
    );
    assert!(out.text.contains("[fn] open"));
    assert!(!out.text.contains("private_clear"));
    assert!(
        !out.text.contains("PrivateOnly"),
        "private-only impl must be hidden:\n{}",
        out.text
    );
    assert!(!out.text.contains("hidden_method"));
    assert!(out.text.contains("[macro] exported_mac"));
    assert!(!out.text.contains("local_mac"));
}

#[test]
fn rust_reexport_signatures_keep_grouped_paths_through_the_semicolon() {
    let ws = TempWorkspace::new("rust-use-tree");
    ws.write(
        "lib.rs",
        "pub use foo::{A, B}; // trailing comment\n\
         pub(crate) use crate::api::{\n    Client as C, nested::{X, Y},\n};\n\
         pub fn call() { private_body(); }\n",
    );
    let out = block_on(run_quick_outline(
        json!({"paths":["lib.rs"], "signatures":true}),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("pub use foo::{A, B};"), "{}", out.text);
    assert!(
        out.text.contains("pub(crate) use crate::api::{"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Client as C, nested::{X, Y},"),
        "{}",
        out.text
    );
    assert!(
        out.text.lines().any(|line| line.trim() == "};"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("trailing comment"), "{}", out.text);
    assert!(out.text.contains("pub fn call()"), "{}", out.text);
    assert!(!out.text.contains("private_body"), "{}", out.text);
}
#[test]
fn b6_signatures_handle_inline_braces_long_params_truncation_and_long_docs() {
    let ws = TempWorkspace::new("b6_sigs");
    ws.write(
        "types.ts",
        "\
/**
 * Authenticates a caller session and refreshes sliding JWT tokens.
 * Supports multi-tenant claims and hardware device binding.
 *
 * @param tenantId - Tenant identifier
 * @param userId - User identifier
 * @param token - Bearer token
 * @param deviceId - Optional device fingerprint
 * @param strict - Reject expired grace windows
 * @returns Session payload or null when revoked
 */
export async function pickUser<T extends { id: string }>(
  item: T,
  flags: { strict: boolean },
): Promise<{ id: string; name: string }> {
  const hidden_ts_body = item.id;
  return { id: hidden_ts_body, name: 'ok' };
}

export function inlineReturn(x: number): {
  ok: boolean;
  value: number;
} {
  const hidden_inline_body = x + 1;
  return { ok: true, value: hidden_inline_body };
}

export const makePoint = (x: number): { x: number } => {
  const hidden_arrow_body = x;
  return { x: hidden_arrow_body };
};
",
    );
    ws.write(
        "chan.go",
        "\
package netutil

func DoneChan() <-chan struct{} {
    hidden_go_body := make(chan struct{})
    return hidden_go_body
}

func BuildSet() map[string]struct{} {
    return map[string]struct{}{}
}

func AnyVal() interface{} {
    return nil
}
",
    );
    ws.write(
        "params.rs",
        "\
/// Multi-line Rust doc summary line 1.
/// Multi-line Rust doc summary line 2.
/// Multi-line Rust doc summary line 3.
/// Detail line 4.
/// Detail line 5.
/// Detail line 6.
/// Detail line 7.
/// Returns: computed checksum value.
pub fn twelve_params(
    p1: i32,
    p2: i32,
    p3: i32,
    p4: i32,
    p5: i32,
    p6: i32,
    p7: i32,
    p8: i32,
    p9: i32,
    p10: i32,
    p11: i32,
    p12: i32,
) -> Result<i32, String> {
    Ok(p1 + p2 + p3 + p4 + p5 + p6 + p7 + p8 + p9 + p10 + p11 + p12)
}

pub fn thirty_params(
    a01: i32,
    a02: i32,
    a03: i32,
    a04: i32,
    a05: i32,
    a06: i32,
    a07: i32,
    a08: i32,
    a09: i32,
    a10: i32,
    a11: i32,
    a12: i32,
    a13: i32,
    a14: i32,
    a15: i32,
    a16: i32,
    a17: i32,
    a18: i32,
    a19: i32,
    a20: i32,
    a21: i32,
    a22: i32,
    a23: i32,
    a24: i32,
    a25: i32,
    a26: i32,
    a27: i32,
    a28: i32,
    a29: i32,
    a30: i32,
) -> i32 {
    a01 + a30
}
",
    );

    let cfg = ToolRuntimeConfig::default();
    let res = block_on(run_quick_outline(
        json!({ "paths": ["types.ts", "chan.go", "params.rs"], "signatures": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!res.is_error, "unexpected error: {}", res.text);

    // TS inline braces & long JSDoc summary
    assert!(
        res.text.contains("Authenticates a caller session"),
        "long JSDoc head dropped:\n{}",
        res.text
    );
    assert!(
        res.text.contains(" * ..."),
        "long JSDoc must emit ellipsis:\n{}",
        res.text
    );
    assert!(
        res.text.contains("@returns Session payload"),
        "long JSDoc @returns dropped:\n{}",
        res.text
    );
    assert!(res.text.contains("pickUser<T extends { id: string }>("));
    assert!(
        res.text
            .contains("): Promise<{ id: string; name: string }>")
    );
    assert!(
        res.text
            .contains("export function inlineReturn(x: number): {")
    );
    assert!(res.text.contains("value: number;"));
    assert!(
        res.text
            .contains("export const makePoint = (x: number): { x: number } =>")
    );
    assert!(!res.text.contains("hidden_ts_body"));
    assert!(!res.text.contains("hidden_inline_body"));
    assert!(!res.text.contains("hidden_arrow_body"));

    // Go inline struct{} / interface{}
    assert!(
        res.text.contains("func DoneChan() <-chan struct{}"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("func BuildSet() map[string]struct{}"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("func AnyVal() interface{}"),
        "{}",
        res.text
    );
    assert!(!res.text.contains("hidden_go_body"));

    // Rust 12-param return type preserved + 30-param marked truncated + long /// doc summarized
    assert!(res.text.contains("Multi-line Rust doc summary line 1."));
    assert!(res.text.contains("/// ..."));
    assert!(res.text.contains("Returns: computed checksum value."));
    assert!(
        res.text.contains(") -> Result<i32, String>"),
        "12-param return type dropped:\n{}",
        res.text
    );
    assert!(
        res.text.contains("a23: i32, ..."),
        "30-param truncated signature must end with '...':\n{}",
        res.text
    );
}

#[test]
fn b7_trailing_newline_does_not_inflate_symbol_end_line() {
    let ws = TempWorkspace::new("b7_trailing");
    ws.write("README.md", "# Title\nIntro line\n## Details\nBody line\n");
    ws.write("items.csv", "id,name\n1,alpha\n2,beta\n");

    let cfg = ToolRuntimeConfig::default();

    let md_out = block_on(run_quick_outline(
        json!({ "paths": ["README.md"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!md_out.is_error, "{}", md_out.text);
    assert!(
        md_out.text.contains("## Outline: README.md (4 lines)"),
        "{}",
        md_out.text
    );
    assert!(md_out.text.contains("L1-L4 [h1] Title"), "{}", md_out.text);
    assert!(
        md_out.text.contains("L3-L4 [h2] Details"),
        "{}",
        md_out.text
    );
    assert!(
        !md_out.text.contains("L5"),
        "must not have phantom L5:\n{}",
        md_out.text
    );

    let csv_out = block_on(run_quick_outline(
        json!({ "paths": ["items.csv"] }),
        &ws.dir,
        cfg,
    ));
    assert!(!csv_out.is_error, "{}", csv_out.text);
    assert!(
        csv_out.text.contains("## Outline: items.csv (3 lines)"),
        "{}",
        csv_out.text
    );
    assert!(csv_out.text.contains("L1-L3 [csv]"), "{}", csv_out.text);
    assert!(
        !csv_out.text.contains("L4"),
        "must not have phantom L4:\n{}",
        csv_out.text
    );
}

#[test]
fn u4_and_f3_preserve_ancestors_match_qualified_paths() {
    let ws = TempWorkspace::new("u4_f3");
    ws.write(
        "auth.ts",
        "\
export class AuthService {
  public validate(token: string): boolean {
    const auth_validate_marker = token.length > 0;
    return auth_validate_marker;
  }
  public validateToken(token: string): boolean {
    const auth_validate_token_marker = token.startsWith('ok');
    return auth_validate_token_marker;
  }
  public hugeUnrelatedMethod(): number {
    const huge_unrelated_marker = 999;
    return huge_unrelated_marker;
  }
}

export class ExtendedAuthService {
  public validate(token: string): boolean {
    const extended_validate_marker = token.length > 5;
    return extended_validate_marker;
  }
}

export class BillingService {
  public validate(amount: number): boolean {
    const billing_validate_marker = amount > 0;
    return billing_validate_marker;
  }
}
",
    );
    ws.write(
        "parser.rs",
        "\
pub struct Parser;
impl Parser {
    pub fn parse(&self, src: &str) -> usize {
        let parser_parse_marker = src.len();
        parser_parse_marker
    }
    fn helper(&self) {
        let parser_helper_marker = 0;
        let _ = parser_helper_marker;
    }
}

pub struct Lexer;
impl Lexer {
    pub fn parse(&self, src: &str) -> usize {
        let lexer_parse_marker = src.len() + 1;
        lexer_parse_marker
    }
}
",
    );
    ws.write(
        "nested.cs",
        "\
namespace Outer {
    public class Inner {
        public void Run() {
            var nested_run_marker = 1;
        }
        public void Other() {
            var nested_other_marker = 2;
        }
    }
}
",
    );
    let cfg = ToolRuntimeConfig::default();

    // U4-1: plain filter keeps ancestor container `impl Parser`
    let plain_filter = block_on(run_quick_outline(
        json!({ "paths": ["parser.rs"], "filter": "helper" }),
        &ws.dir,
        cfg,
    ));
    assert!(!plain_filter.is_error, "{}", plain_filter.text);
    assert!(
        plain_filter.text.contains("[impl] Parser"),
        "missing ancestor container:\n{}",
        plain_filter.text
    );
    assert!(
        plain_filter.text.contains("  L7-L10 [fn] helper"),
        "{}",
        plain_filter.text
    );

    // F3 exact Parent.member avoids collision with validateToken / ExtendedAuthService / BillingService
    let auth_outline = block_on(run_quick_outline(
        json!({ "paths": ["auth.ts"], "filter": "AuthService.validate" }),
        &ws.dir,
        cfg,
    ));
    assert!(!auth_outline.is_error, "{}", auth_outline.text);
    assert!(auth_outline.text.contains("[class] AuthService"));
    assert!(auth_outline.text.contains("[method] validate"));
    assert!(
        !auth_outline.text.contains("validateToken"),
        "{}",
        auth_outline.text
    );
    assert!(
        !auth_outline.text.contains("ExtendedAuthService"),
        "{}",
        auth_outline.text
    );
    assert!(
        !auth_outline.text.contains("BillingService"),
        "{}",
        auth_outline.text
    );

    // Multi-level qualified path.
    let cs_outline = block_on(run_quick_outline(
        json!({ "paths": ["nested.cs"], "filter": "Outer::Inner::run" }),
        &ws.dir,
        cfg,
    ));
    #[cfg(feature = "full")]
    {
        assert!(!cs_outline.is_error, "{}", cs_outline.text);
        assert!(cs_outline.text.contains("[namespace] Outer"));
        assert!(cs_outline.text.contains("[class] Inner"));
        assert!(cs_outline.text.contains("[method] Run"));
        assert!(!cs_outline.text.contains("Other"));
    }
    #[cfg(not(feature = "full"))]
    assert!(
        cs_outline.is_error && cs_outline.text.contains("c-sharp"),
        "{}",
        cs_outline.text
    );

    // U4-3 dedup: impl Parser without extra generics/fields must not repeat `impl Parser` line
    let parser_sigs = block_on(run_quick_outline(
        json!({ "paths": ["parser.rs"], "signatures": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!parser_sigs.is_error, "{}", parser_sigs.text);
    assert!(
        !parser_sigs.text.contains("\n  impl Parser\n"),
        "redundant impl Parser signature line should be skipped:\n{}",
        parser_sigs.text
    );
}

#[test]
fn f4_compact_field_previews_cover_languages_fold_overflow_and_degrade_before_fn_sigs() {
    let ws = TempWorkspace::new("f4_fields");
    ws.write(
        "schema.ts",
        "\
export interface User {
  id: string;
  name: string;
  email: string;
  role: string;
  team: string;
  org: string;
  active: boolean;
  createdAt: number;
  updatedAt: number;
}

export enum Status {
  Active = 'active',
  Pending = 'pending',
  Closed = 'closed',
}

export type ServerConfig = {
  host: string;
  port: number;
  tls?: boolean;
};
",
    );
    ws.write(
        "models.rs",
        "\
pub struct Engine {
    pub host: String,
    pub port: u16,
}

pub enum State {
    Idle,
    Running(usize),
    Failed { code: u32, msg: String },
}
",
    );
    ws.write(
        "types.go",
        "\
package cfg

type Options struct {
    Host string `json:\"host\"`
    Port int    `json:\"port\"`
}

type Runner interface {
    Run() error
    Close() error
}
",
    );
    ws.write(
        "models.py",
        "\
from dataclasses import dataclass

@dataclass
class Account:
    \"\"\"User account.\"\"\"
    id: int
    name: str
    active: bool = True

    def label(self) -> str:
        local_tmp: int = 1
        return f'{self.name}:{local_tmp}'
",
    );
    ws.write(
        "geo.h",
        "\
#ifndef GEO_H
#define GEO_H
struct Vec2 {
    double x;
    double y;
};
enum Axis {
    AXIS_X = 0,
    AXIS_Y = 1
};
#endif
",
    );

    let cfg = ToolRuntimeConfig::default();
    let res = block_on(run_quick_outline(
        json!({
            "paths": ["schema.ts", "models.rs", "types.go", "models.py", "geo.h"],
            "signatures": true
        }),
        &ws.dir,
        cfg,
    ));
    assert!(!res.is_error, "{}", res.text);

    // TS interface folds >6 fields with +3, enum lists variants, object type shows fields
    assert!(
        res.text.contains("export interface User { id: string, name: string, email: string, role: string, team: string, org: string, ... +3 }"),
        "missing TS interface 6-field fold:\n{}",
        res.text
    );
    assert!(
        res.text
            .contains("export enum Status { Active, Pending, Closed }"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("export type ServerConfig = { host: string, port: number, tls?: boolean }"),
        "{}",
        res.text
    );

    // Rust struct + enum
    assert!(
        res.text
            .contains("pub struct Engine { pub host: String, pub port: u16 }"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("pub enum State { Idle, Running(usize), Failed { ... } }"),
        "{}",
        res.text
    );

    // Go struct (tag stripped) + interface
    assert!(
        res.text
            .contains("type Options struct { Host string, Port int }"),
        "{}",
        res.text
    );
    assert!(
        res.text
            .contains("type Runner interface { Run() error, Close() error }"),
        "{}",
        res.text
    );

    // Python @dataclass (without leaking method-local annotations)
    assert!(
        res.text
            .contains("class Account: { id: int, name: str, active: bool }"),
        "{}",
        res.text
    );
    assert!(
        !res.text.contains("local_tmp"),
        "leaked method local into dataclass fields:\n{}",
        res.text
    );

    // C header struct + enum inside #ifndef
    assert!(
        res.text.contains("struct Vec2 { double x, double y }"),
        "{}",
        res.text
    );
    assert!(
        res.text.contains("enum Axis { AXIS_X, AXIS_Y }"),
        "{}",
        res.text
    );

    // Budget ladder test: F4 fields drop FIRST before function doc comments & signatures,
    // and bare outline degradation emits explicit `[signatures omitted due to budget]`.
    ws.write(
        "ladder.ts",
        "\
export interface BigModelA {
  alphaField: string;
  betaField: string;
  gammaField: string;
  deltaField: string;
  epsilonField: string;
  zetaField: string;
}

export interface BigModelB {
  fieldOne: string;
  fieldTwo: string;
  fieldThree: string;
  fieldFour: string;
  fieldFive: string;
  fieldSix: string;
}

/** Important public entry point. */
export function runPipeline(
  input: string,
  retries: number,
): Promise<boolean> {
  return Promise.resolve(input.length > retries);
}
",
    );

    let full = block_on(run_quick_outline(
        json!({ "paths": ["ladder.ts"], "signatures": true }),
        &ws.dir,
        cfg,
    ));
    assert!(!full.is_error);
    assert!(full.text.contains("alphaField: string"));
    assert!(full.text.contains("Important public entry point."));
    assert!(full.text.contains("): Promise<boolean>"));

    // Mid budget: smaller than full (with F4 fields) but large enough for docs + fn signature without F4 fields
    let mid_cap = full.text.len().saturating_sub(80);
    let mid = block_on(run_quick_outline(
        json!({ "paths": ["ladder.ts"], "signatures": true, "max_chars": mid_cap }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(mid_cap),
    ));
    assert!(!mid.is_error, "{}", mid.text);
    assert!(mid.text.len() <= mid_cap);
    assert!(
        !mid.text.contains("alphaField"),
        "F4 fields should fold first under tight budget:\n{}",
        mid.text
    );
    assert!(
        mid.text.contains("Important public entry point.")
            && mid.text.contains("): Promise<boolean>"),
        "fn doc & multiline signature should remain intact when F4 fields fold:\n{}",
        mid.text
    );
    assert!(
        !mid.text.contains("[signatures omitted due to budget]"),
        "{}",
        mid.text
    );

    // Very tight budget: drops all the way to bare outline and MUST emit explicit notice
    let bare_cap = 220usize;
    let bare = block_on(run_quick_outline(
        json!({ "paths": ["ladder.ts"], "signatures": true, "max_chars": bare_cap }),
        &ws.dir,
        ToolRuntimeConfig::with_inline_max_bytes(bare_cap),
    ));
    assert!(!bare.is_error, "{}", bare.text);
    assert!(
        bare.text.len() <= bare_cap,
        "exceeded bare_cap: {} > {bare_cap}",
        bare.text.len()
    );
    assert!(
        bare.text.contains("[signatures omitted due to budget]"),
        "expected explicit bare-outline degradation notice:\n{}",
        bare.text
    );
    assert!(bare.text.contains("[interface] BigModelA"));
    assert!(bare.text.contains("[function] runPipeline"));
}

#[test]
fn python_multiline_decorators_preserve_fn_signature_and_class_fields() {
    let ws = TempWorkspace::new("py-multiline-decorator-sig-fields");
    ws.write(
        "service.py",
        "\
@app.get(
    fn=lambda x: x + 1,
    opts={\"mode\": \"fast\"},
)
def handle_req(req: str, limit: int = 10) -> bool:
    return True

@dataclass(
    frozen=True,
    slots=True,
)
class Account:
    id: int
    email: str
",
    );

    let out = block_on(run_quick_outline(
        json!({ "paths": ["service.py"], "signatures": true }),
        &ws.dir,
        ToolRuntimeConfig::default(),
    ));
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .contains("def handle_req(req: str, limit: int = 10) -> bool:"),
        "multiline decorator lambda colon truncated fn signature:\n{}",
        out.text
    );
    assert!(
        out.text.contains("id: int") && out.text.contains("email: str"),
        "multiline decorator broke Python class F4 field preview:\n{}",
        out.text
    );
}
