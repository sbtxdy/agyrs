use agyrs_lsp::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticSeverity, LspError, LspLanguage, LspLocation,
    LspManager, LspRenamePlan, LspServerState, LspServerStatusSnapshot, LspStatusSnapshot,
    LspWorkspaceFileOp, find_project_root, is_lsp_disabled, resolve_language_server,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "agyrs-lsp-int-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_mock_lsp_script(dir: &Path, pull_mode: bool) -> PathBuf {
    let script = dir.join("mock_lsp.mjs");
    let mode_flag = if pull_mode { "true" } else { "false" };
    let body = format!(
        r#"
import fs from "node:fs";
import path from "node:path";

const PULL_MODE = {mode_flag};
const pidFile = process.env.MOCK_LSP_PID_LOG || "";
if (pidFile) {{
  fs.appendFileSync(pidFile, String(process.pid) + "\n");
}}

let buffer = Buffer.alloc(0);
const docs = new Map();
let refAttempts = 0;

function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}

function computeDiagnostics(uri, text) {{
  const lines = text.split(/\r?\n/);
  const diags = [];
  for (let i = 0; i < lines.length; i++) {{
    const idx = lines[i].indexOf("TYPE_ERR");
    if (idx !== -1) {{
      diags.push({{
        range: {{
          start: {{ line: i, character: idx }},
          end: {{ line: i, character: idx + 8 }},
        }},
        severity: 1,
        code: "TS999",
        source: "mock-ts",
        message: "Mock type error at TYPE_ERR",
      }});
    }}
  }}
  return diags;
}}

let srvReqId = 9000;
function handleMsg(msg) {{
  if (msg.method === "initialize") {{
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        capabilities: {{
          positionEncoding: "utf-16",
          textDocumentSync: 1,
          diagnosticProvider: PULL_MODE ? {{ interFileDependencies: false, workspaceDiagnostics: false }} : undefined,
          referencesProvider: true,
          renameProvider: {{ prepareProvider: true }},
        }},
        serverInfo: {{ name: "mock-lsp", version: "1.0" }},
      }},
    }});
    return;
  }}
  if (msg.method === "initialized") {{
    send({{ jsonrpc: "2.0", id: srvReqId++, method: "window/workDoneProgress/create", params: {{ token: "idx-1" }} }});
    send({{ jsonrpc: "2.0", id: srvReqId++, method: "workspace/configuration", params: {{ items: [{{ section: "ts" }}, {{ section: "fmt" }}] }} }});
    send({{ jsonrpc: "2.0", method: "$/progress", params: {{ token: "idx-1", value: {{ kind: "begin", title: "indexing" }} }} }});
    send({{ jsonrpc: "2.0", method: "$/progress", params: {{ token: "idx-1", value: {{ kind: "end" }} }} }});
    return;
  }}
  if (msg.method === "textDocument/didOpen") {{
    const td = msg.params.textDocument;
    docs.set(td.uri, {{ version: td.version, text: td.text }});
    if (!PULL_MODE) {{
      send({{
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {{ uri: td.uri, version: td.version, diagnostics: computeDiagnostics(td.uri, td.text) }},
      }});
    }}
    return;
  }}
  if (msg.method === "textDocument/didChange") {{
    const td = msg.params.textDocument;
    const text = msg.params.contentChanges[0].text;
    docs.set(td.uri, {{ version: td.version, text }});
    if (!PULL_MODE) {{
      send({{
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {{ uri: td.uri, version: td.version, diagnostics: computeDiagnostics(td.uri, text) }},
      }});
    }}
    return;
  }}
  if (msg.method === "textDocument/diagnostic") {{
    const uri = msg.params.textDocument.uri;
    const doc = docs.get(uri);
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{ kind: "full", items: doc ? computeDiagnostics(uri, doc.text) : [] }},
    }});
    return;
  }}
  if (msg.method === "textDocument/references") {{
    refAttempts += 1;
    if (refAttempts === 1) {{
      send({{ jsonrpc: "2.0", id: msg.id, error: {{ code: -32801, message: "content modified" }} }});
      return;
    }}
    const uri = msg.params.textDocument.uri;
    const pos = msg.params.position;
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: [
        {{
          uri,
          range: {{
            start: {{ line: pos.line, character: pos.character }},
            end: {{ line: pos.line, character: pos.character + 6 }},
          }},
        }},
      ],
    }});
    return;
  }}
  if (msg.method === "textDocument/prepareRename") {{
    const doc = docs.get(msg.params.textDocument.uri);
    const lines = (doc?.text || "").split(/\r?\n/);
    const lineText = lines[msg.params.position.line] || "";
    if (lineText.includes("NO_RENAME")) {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
      return;
    }}
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        range: {{
          start: {{ line: msg.params.position.line, character: msg.params.position.character }},
          end: {{ line: msg.params.position.line, character: msg.params.position.character + 5 }},
        }},
        placeholder: "oldFn",
      }},
    }});
    return;
  }}
  if (msg.method === "textDocument/rename") {{
    const uri = msg.params.textDocument.uri;
    const newName = msg.params.newName;
    if (newName === "ESCAPE_OUTSIDE") {{
      send({{
        jsonrpc: "2.0",
        id: msg.id,
        result: {{
          changes: {{
            "file:///C:/Windows/System32/drivers/etc/hosts": [
              {{ range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 1 }} }}, newText: "x" }}
            ]
          }}
        }}
      }});
      return;
    }}
    const doc = docs.get(uri);
    const lines = (doc?.text || "").split(/\r?\n/);
    const edits = [];
    for (let i = 0; i < lines.length; i++) {{
      const col = lines[i].indexOf("oldFn");
      if (col !== -1) {{
        edits.push({{
          range: {{ start: {{ line: i, character: col }}, end: {{ line: i, character: col + 5 }} }},
          newText: newName,
        }});
      }}
    }}
    const baseDirUri = uri.substring(0, uri.lastIndexOf("/"));
    const createdUri = baseDirUri + "/created_note.ts";
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        documentChanges: [
          {{ textDocument: {{ uri, version: doc?.version ?? null }}, edits }},
          {{ kind: "create", uri: createdUri, options: {{ overwrite: true }} }},
          {{ textDocument: {{ uri: createdUri, version: null }}, edits: [{{ range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 0 }} }}, newText: "// created for " + newName + "\n" }}] }},
        ],
      }},
    }});
    return;
  }}
  if (msg.method === "shutdown") {{
    send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    return;
  }}
  if (msg.method === "exit") {{
    process.exit(0);
  }}
}}

process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  while (true) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const header = buffer.slice(0, sep).toString("utf8");
    const m = /Content-Length:\s*(\d+)/i.exec(header);
    if (!m) break;
    const len = Number(m[1]);
    const total = sep + 4 + len;
    if (buffer.length < total) break;
    const body = buffer.slice(sep + 4, total).toString("utf8");
    buffer = buffer.slice(total);
    handleMsg(JSON.parse(body));
  }}
}});
"#
    );
    fs::write(&script, body).expect("write mock lsp script");
    script
}

#[tokio::test]
async fn mock_lsp_covers_push_pull_utf16_retry_rename_and_singleflight() {
    let root = temp_dir("full");
    let script_push = write_mock_lsp_script(&root, false);
    let ts_file = root.join("src").join("app.ts");
    fs::create_dir_all(ts_file.parent().expect("parent")).expect("mkdir src");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    fs::write(
        &ts_file,
        "const icon = \"🦀中文\"; const oldFn = 1;\nconst bad = TYPE_ERR;\n// NO_RENAME\n",
    )
    .expect("write app.ts");

    let mut overrides = HashMap::new();
    overrides.insert(LspLanguage::TypeScript, script_push);
    let mgr = Arc::new(LspManager::with_overrides(
        2,
        Duration::from_secs(60),
        false,
        overrides,
    ));

    // Concurrent singleflight startup check + push diagnostics
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let m = Arc::clone(&mgr);
        let f = ts_file.clone();
        let r = root.clone();
        tasks.push(tokio::spawn(async move {
            m.diagnostics_for_file(&f, &r, Some(Duration::from_secs(5)))
                .await
        }));
    }
    let mut diag_results = Vec::new();
    for t in tasks {
        diag_results.push(t.await.expect("join").expect("diag ok"));
    }
    assert_eq!(diag_results[0].0, "mock_lsp");
    let diags: &[LspDiagnostic] = &diag_results[0].1;
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].severity, LspDiagnosticSeverity::Error);
    assert_eq!(diags[0].line, 2);

    // Status snapshot check
    let snap: LspStatusSnapshot = mgr.status_snapshot(std::slice::from_ref(&root));
    assert!(!snap.disabled);
    let ts_srv: &LspServerStatusSnapshot = snap
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::TypeScript)
        .expect("ts snapshot");
    assert_eq!(ts_srv.state, LspServerState::Ready);
    assert!(ts_srv.pid.is_some());

    // Update file on disk -> notify_paths_changed -> updated diagnostics disappears
    fs::write(
        &ts_file,
        "const icon = \"🦀中文\"; const oldFn = 1;\nconst ok = 2;\n// NO_RENAME\n",
    )
    .expect("rewrite app.ts");
    mgr.notify_paths_changed(std::slice::from_ref(&ts_file))
        .await;
    let (_, clean_diags) = mgr
        .diagnostics_for_file(&ts_file, &root, Some(Duration::from_secs(5)))
        .await
        .expect("clean diags");
    assert!(
        clean_diags.is_empty(),
        "expected clean diags: {clean_diags:?}"
    );

    // Semantic references (-32801 retry + UTF-16 byte offset alignment after "🦀中文")
    // Byte offset of "oldFn" in `const icon = "🦀中文"; const oldFn = 1;`:
    let line0 = "const icon = \"🦀中文\"; const oldFn = 1;";
    let col0_utf8 = line0.find("oldFn").expect("oldFn offset") as u32;
    let (_, locs): (String, Vec<LspLocation>) = mgr
        .references_at(
            &ts_file,
            (0, col0_utf8),
            true,
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("refs after retry");
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].line, 1);
    assert_eq!(locs[0].column, col0_utf8 + 1);

    // prepareRename rejects NO_RENAME line
    let prep_err = mgr
        .prepare_and_rename(
            &ts_file,
            (2, 3),
            "newFn",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("should reject NO_RENAME");
    assert!(
        matches!(prep_err, LspError::CannotRename(_)),
        "got {prep_err:?}"
    );

    // Rejects out-of-workspace edit
    let escape_err = mgr
        .prepare_and_rename(
            &ts_file,
            (0, col0_utf8),
            "ESCAPE_OUTSIDE",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("must reject out-of-workspace edit");
    assert!(
        matches!(escape_err, LspError::OutOfWorkspace(_)),
        "got {escape_err:?}"
    );

    // Valid cross-file rename produces Modify (with 12-hex expected_rev + patch) and Create
    let plan: LspRenamePlan = mgr
        .prepare_and_rename(
            &ts_file,
            (0, col0_utf8),
            "newFn",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("rename plan");
    assert_eq!(plan.file_count, 2);
    assert!(plan.ops.iter().any(|op| matches!(
        op,
        LspWorkspaceFileOp::Modify { expected_rev, patch, .. }
        if expected_rev.len() == 12 && patch.contains("-const icon") && patch.contains("newFn")
    )));
    assert!(plan.ops.iter().any(|op| matches!(
        op,
        LspWorkspaceFileOp::Create { content, .. } if content.contains("created for newFn")
    )));

    // Warmup / restart / stop / shutdown_all
    let restarted = mgr
        .restart(&root, LspLanguage::TypeScript)
        .await
        .expect("restart");
    assert_eq!(restarted.state, LspServerState::Ready);
    assert!(mgr.stop(&root, LspLanguage::TypeScript).await);
    mgr.shutdown_all().await;

    // Pull diagnostics mode check
    let pull_dir = temp_dir("pull");
    let script_pull = write_mock_lsp_script(&pull_dir, true);
    let pull_file = pull_dir.join("main.ts");
    fs::write(&pull_file, "const e = TYPE_ERR;\n").expect("write pull file");
    let mut pull_ov = HashMap::new();
    pull_ov.insert(LspLanguage::TypeScript, script_pull);
    let pull_mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, pull_ov);
    let (_, pull_diags) = pull_mgr
        .diagnostics_for_file(&pull_file, &pull_dir, Some(Duration::from_secs(5)))
        .await
        .expect("pull diags");
    assert_eq!(pull_diags.len(), 1);
    pull_mgr.shutdown_all().await;

    // Disabled manager & global helper check
    let _ = is_lsp_disabled();
    let disabled_mgr = LspManager::with_overrides(1, Duration::from_secs(10), true, HashMap::new());
    let disabled_err = disabled_mgr
        .diagnostics_for_file(&pull_file, &pull_dir, None)
        .await
        .expect_err("disabled must err");
    assert!(matches!(disabled_err, LspError::Disabled));

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&pull_dir);
}

fn skip_or_require_real_lsp(test_name: &str, language: &str, err: &LspError) {
    let msg = format!(
        "[SKIP] {test_name}: real {language} LSP unavailable ({err}); set AGYRS_REQUIRE_REAL_LSP_TESTS=1 to fail instead of skipping"
    );
    if agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_REAL_LSP_TESTS") {
        panic!("{msg}");
    }
    eprintln!("{msg}");
}

#[cfg(windows)]
async fn assert_pid_exits(pid: u32, context: &str) {
    let mut exited = false;
    for _ in 0..40 {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.contains(&pid.to_string()) {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(exited, "child pid {pid} leaked after {context}");
}

#[tokio::test]
async fn real_typescript_lsp_smoke_when_installed_in_isolated_temp_dir() {
    let root = temp_dir("real-ts");
    let detected: Result<LspDetectedServer, LspError> =
        resolve_language_server(LspLanguage::TypeScript, &root);
    let srv = match detected {
        Ok(srv) => srv,
        Err(err) => {
            let _ = fs::remove_dir_all(&root);
            skip_or_require_real_lsp(
                "real_typescript_lsp_smoke_when_installed_in_isolated_temp_dir",
                "TypeScript",
                &err,
            );
            return;
        }
    };
    assert!(srv.program.is_file());

    fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"CommonJS"}}"#,
    )
    .expect("tsconfig");
    let helper = root.join("helper.ts");
    let main_ts = root.join("main.ts");
    fs::write(
        &helper,
        "export function greetUser(name: string): string { return name; }\n",
    )
    .expect("helper.ts");
    fs::write(
        &main_ts,
        "import { greetUser } from './helper';\nexport const out: string = greetUser('ok');\nexport const broken: number = 'not-a-number';\n",
    )
    .expect("main.ts");

    let mgr = LspManager::new_ephemeral();
    let (srv_name, diags) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(15)))
        .await
        .expect("real tsserver diagnostics");
    assert!(
        matches!(
            srv_name.as_str(),
            "typescript-language-server" | "typescript-native-lsp" | "tsgo"
        ),
        "unexpected ts server: {srv_name}"
    );
    assert!(
        !diags.is_empty(),
        "expected real TS diagnostic for broken number = string"
    );

    let (_, refs) = mgr
        .references_at(&helper, (0, 16), true, &root, Some(Duration::from_secs(15)))
        .await
        .expect("real tsserver references");
    assert!(
        refs.len() >= 2,
        "expected cross-file refs across helper.ts and main.ts, got {refs:?}"
    );

    let plan = mgr
        .prepare_and_rename(
            &helper,
            (0, 16),
            "welcomeUser",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(15)),
        )
        .await
        .expect("real tsserver rename plan");
    assert_eq!(
        plan.file_count, 2,
        "expected 2 files in rename plan: {plan:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn real_python_cmd_shim_lsp_smoke_when_installed_in_isolated_temp_dir() {
    let root = temp_dir("real-py");
    let srv = match resolve_language_server(LspLanguage::Python, &root) {
        Ok(srv) => srv,
        Err(err) => {
            let _ = fs::remove_dir_all(&root);
            skip_or_require_real_lsp(
                "real_python_cmd_shim_lsp_smoke_when_installed_in_isolated_temp_dir",
                "Python",
                &err,
            );
            return;
        }
    };
    assert!(srv.program.is_file());

    fs::write(
        root.join("pyrightconfig.json"),
        r#"{"typeCheckingMode":"standard"}"#,
    )
    .expect("pyrightconfig");
    let helper = root.join("helper.py");
    let main_py = root.join("main.py");
    fs::write(
        &helper,
        "def greet_user(name: str) -> str:\n    return name\n",
    )
    .expect("helper.py");
    fs::write(
        &main_py,
        "from helper import greet_user\nout: str = greet_user(\"ok\")\nbroken: int = \"not-an-int\"\n",
    )
    .expect("main.py");

    let mgr = LspManager::new_ephemeral();
    let (srv_name, diags) = mgr
        .diagnostics_for_file(&main_py, &root, Some(Duration::from_secs(15)))
        .await
        .expect("real python lsp diagnostics");
    assert!(
        matches!(
            srv_name.as_str(),
            "basedpyright-langserver" | "pyright-langserver"
        ),
        "unexpected python server: {srv_name}"
    );
    assert!(
        !diags.is_empty(),
        "expected real python diagnostic for broken int = str"
    );

    let (_, refs) = mgr
        .references_at(&helper, (0, 4), true, &root, Some(Duration::from_secs(15)))
        .await
        .expect("real python references");
    assert!(
        refs.len() >= 2,
        "expected cross-file python refs, got {refs:?}"
    );

    let plan = mgr
        .prepare_and_rename(
            &helper,
            (0, 4),
            "welcome_user",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(15)),
        )
        .await
        .expect("real python rename plan");
    assert_eq!(
        plan.file_count, 2,
        "expected 2 files in python rename plan: {plan:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shutdown_all_races_concurrent_startup_without_leaking_child() {
    check_interrupted_startup(false).await;
}

#[tokio::test]
async fn cancelled_startup_reaps_child_before_manager_shutdown() {
    check_interrupted_startup(true).await;
}

async fn check_interrupted_startup(cancel: bool) {
    let root = temp_dir(if cancel {
        "cancel-start"
    } else {
        "race-shutdown"
    });
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let pid_file = root.join("mock_init.pid");
    let script = root.join("slow_init_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";
fs.writeFileSync({pid_path:?}, String(process.pid), "utf8");
let buffer = Buffer.alloc(0);
function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}
process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {{
      setTimeout(() => send({{ jsonrpc: "2.0", id: msg.id, result: {{ capabilities: {{ textDocumentSync: 1 }} }} }}), 300);
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        pid_path = pid_file.to_string_lossy().into_owned()
    );
    fs::write(&script, script_body).expect("write slow_init_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = Arc::new(LspManager::with_overrides(
        2,
        Duration::from_secs(60),
        false,
        ov,
    ));

    let mgr_bg = Arc::clone(&mgr);
    let root_bg = root.clone();
    let warm = tokio::spawn(async move { mgr_bg.warmup(&root_bg, LspLanguage::TypeScript).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !pid_file.is_file() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pid_file.is_file(), "mock child should have started");
    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("read pid")
        .trim()
        .parse()
        .expect("parse pid");

    if cancel {
        warm.abort();
        assert!(warm.await.expect_err("cancelled startup").is_cancelled());
    } else {
        mgr.shutdown_all().await;
        assert!(warm.await.expect("join warmup").is_err());
    }
    let snap = mgr.status_snapshot(std::slice::from_ref(&root));
    assert!(
        snap.servers.iter().all(|s| s.pid.is_none()
            && s.state != LspServerState::Ready
            && s.state != LspServerState::Starting),
        "expected no live server after shutdown_all: {snap:?}"
    );

    #[cfg(windows)]
    {
        let mut exited = false;
        for _ in 0..30 {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .expect("tasklist");
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains(&pid.to_string()) {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(exited, "child pid {pid} leaked after shutdown_all");
    }

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn diagnostics_timeout_rejects_stale_published_version() {
    let root = temp_dir("stale-diag");
    let main_ts = root.join("main.ts");
    fs::write(&main_ts, "const x = TYPE_ERR;\n").expect("write v1");
    let script = root.join("stale_v1_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({ jsonrpc: "2.0", id: msg.id, result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1 } } });
    } else if (msg.method === "textDocument/didOpen") {
      const td = msg.params.textDocument;
      if (td.uri.endsWith("/silent.ts")) continue;
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {
          uri: td.uri,
          version: td.uri.endsWith("/unversioned.ts") ? undefined : td.version,
          diagnostics: [{ range: { start: { line: 0, character: 0 }, end: { line: 0, character: 5 } }, severity: 1, code: "STALE_V1", source: "mock", message: "v1 err" }]
        }
      });
    } else if (msg.method === "textDocument/didChange") {
      // Deliberately drop diagnostics for version >= 2 to simulate slow/silent server.
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write stale_v1_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);

    let (_, v1_diags) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("v1 diagnostics");
    assert_eq!(v1_diags.len(), 1);
    assert_eq!(v1_diags[0].code.as_deref(), Some("STALE_V1"));

    fs::write(&main_ts, "const ok: number = 1;\n").expect("write v2");
    let v2_err = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_millis(600)))
        .await
        .expect_err("must reject stale v1 diagnostics when v2 times out");
    assert!(
        matches!(v2_err, LspError::Timeout { .. }),
        "expected timeout on stale diagnostics, got {v2_err:?}"
    );

    let unversioned = root.join("unversioned.ts");
    fs::write(&unversioned, "const bad = TYPE_ERR;").unwrap();
    let (_, old) = mgr
        .diagnostics_for_file(&unversioned, &root, None)
        .await
        .unwrap();
    assert_eq!(old.len(), 1);
    fs::write(&unversioned, "const ok = 1;").unwrap();
    mgr.notify_paths_changed(std::slice::from_ref(&unversioned))
        .await;
    let silent = root.join("silent.ts");
    fs::write(&silent, "const bad = TYPE_ERR;").unwrap();
    for path in [unversioned, silent] {
        let err = mgr
            .diagnostics_for_file(&path, &root, Some(Duration::from_millis(150)))
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::Timeout { .. }), "{err:?}");
    }
    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn workspace_folders_and_progress_indexing_wait_before_serving_queries() {
    let root = temp_dir("progress-folders");
    let sub = root.join("pkg");
    let src = sub.join("src");
    fs::create_dir_all(&src).expect("create src");
    fs::write(sub.join("tsconfig.json"), "{}").expect("tsconfig");
    let a_ts = src.join("a.ts");
    let b_ts = src.join("b.ts");
    fs::write(
        &a_ts,
        "export function oldSym() {}\nconst err = TYPE_ERR;\n",
    )
    .expect("write a.ts");
    fs::write(
        &b_ts,
        "import { oldSym } from './a';\nconst v = oldSym();\n",
    )
    .expect("write b.ts");

    assert_eq!(
        find_project_root(&a_ts, LspLanguage::TypeScript, &root),
        agyrs_core::paths::canonicalize_best_effort(&sub)
    );

    let folders_log = root.join("workspace_folders_reply.json");
    let script = root.join("progress_folders_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";
import path from "node:path";
import {{ fileURLToPath, pathToFileURL }} from "node:url";

const foldersLog = {folders_path:?};
let buffer = Buffer.alloc(0);
let ready = false;
const docs = new Map();

function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}

function handleMsg(msg) {{
  if (msg.id === 9001 && !msg.method) {{
    fs.writeFileSync(foldersLog, JSON.stringify(msg.result), "utf8");
    return;
  }}
  if (msg.method === "initialize") {{
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        capabilities: {{
          positionEncoding: "utf-16",
          textDocumentSync: 1,
          diagnosticProvider: {{ interFileDependencies: false, workspaceDiagnostics: false }},
          referencesProvider: true,
          renameProvider: {{ prepareProvider: true }},
        }},
      }},
    }});
    return;
  }}
  if (msg.method === "initialized") {{
    send({{ jsonrpc: "2.0", id: 9001, method: "workspace/workspaceFolders", params: null }});
    send({{ jsonrpc: "2.0", id: 9002, method: "window/workDoneProgress/create", params: {{ token: "idx-cold" }} }});
    send({{ jsonrpc: "2.0", method: "$/progress", params: {{ token: "idx-cold", value: {{ kind: "begin", title: "indexing" }} }} }});
    setTimeout(() => {{
      ready = true;
      send({{ jsonrpc: "2.0", method: "$/progress", params: {{ token: "idx-cold", value: {{ kind: "end" }} }} }});
    }}, 160);
    return;
  }}
  if (msg.method === "textDocument/didOpen") {{
    const td = msg.params.textDocument;
    docs.set(td.uri, {{ version: td.version, text: td.text }});
    return;
  }}
  if (msg.method === "textDocument/diagnostic") {{
    const items = ready
      ? [{{
          range: {{ start: {{ line: 1, character: 12 }}, end: {{ line: 1, character: 20 }} }},
          severity: 1,
          code: "IDX_READY",
          source: "mock-ts",
          message: "Indexed type error",
        }}]
      : [];
    send({{ jsonrpc: "2.0", id: msg.id, result: {{ kind: "full", items }} }});
    return;
  }}
  if (msg.method === "textDocument/references") {{
    if (!ready) {{
      send({{ jsonrpc: "2.0", id: msg.id, result: [] }});
      return;
    }}
    const aUri = msg.params.textDocument.uri;
    const bUri = pathToFileURL(path.join(path.dirname(fileURLToPath(aUri)), "b.ts")).href;
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: [
        {{ uri: aUri, range: {{ start: {{ line: 0, character: 16 }}, end: {{ line: 0, character: 22 }} }} }},
        {{ uri: bUri, range: {{ start: {{ line: 1, character: 10 }}, end: {{ line: 1, character: 16 }} }} }},
      ],
    }});
    return;
  }}
  if (msg.method === "textDocument/prepareRename") {{
    if (!ready) {{
      send({{ jsonrpc: "2.0", id: msg.id, error: {{ code: -32602, message: "indexing" }} }});
      return;
    }}
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        range: {{ start: {{ line: 0, character: 16 }}, end: {{ line: 0, character: 22 }} }},
        placeholder: "oldSym",
      }},
    }});
    return;
  }}
  if (msg.method === "textDocument/rename") {{
    if (!ready) {{
      send({{ jsonrpc: "2.0", id: msg.id, error: {{ code: -32602, message: "indexing" }} }});
      return;
    }}
    const aUri = msg.params.textDocument.uri;
    const bUri = pathToFileURL(path.join(path.dirname(fileURLToPath(aUri)), "b.ts")).href;
    const newName = msg.params.newName;
    send({{
      jsonrpc: "2.0",
      id: msg.id,
      result: {{
        changes: {{
          [aUri]: [{{ range: {{ start: {{ line: 0, character: 16 }}, end: {{ line: 0, character: 22 }} }}, newText: newName }}],
          [bUri]: [{{ range: {{ start: {{ line: 1, character: 10 }}, end: {{ line: 1, character: 16 }} }}, newText: newName }}],
        }},
      }},
    }});
    return;
  }}
  if (msg.method === "shutdown") {{
    send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    return;
  }}
  if (msg.method === "exit") {{
    process.exit(0);
  }}
}}

process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    handleMsg(JSON.parse(body));
  }}
}});
"#,
        folders_path = folders_log.to_string_lossy().into_owned()
    );
    fs::write(&script, script_body).expect("write progress_folders_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script.clone());

    let mgr_diag = LspManager::with_overrides(1, Duration::from_secs(60), false, ov.clone());
    let (_, diags) = mgr_diag
        .diagnostics_for_file(&a_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("diagnostics after indexing");
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code.as_deref(), Some("IDX_READY"));

    let folders_raw = fs::read_to_string(&folders_log).expect("folders reply written");
    let folders_json: serde_json::Value =
        serde_json::from_str(&folders_raw).expect("parse workspaceFolders reply");
    let arr = folders_json
        .as_array()
        .expect("workspaceFolders must be an array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"].as_str(), Some("pkg"));
    let uri = arr[0]["uri"].as_str().expect("folder uri");
    assert!(uri.starts_with("file:///"), "unexpected uri: {uri}");
    assert!(
        uri.to_ascii_lowercase().ends_with("/pkg"),
        "uri should target pkg subproject: {uri}"
    );
    assert!(
        mgr_diag
            .stop_at(&a_ts, &root, LspLanguage::TypeScript)
            .await
    );
    mgr_diag.shutdown_all().await;

    let mgr_refs = LspManager::with_overrides(1, Duration::from_secs(60), false, ov.clone());
    let (_, locs) = mgr_refs
        .references_at(&a_ts, (0, 16), true, &root, Some(Duration::from_secs(5)))
        .await
        .expect("references after indexing");
    assert_eq!(locs.len(), 2);
    mgr_refs.shutdown_all().await;

    let mgr_ren = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);
    let plan = mgr_ren
        .prepare_and_rename(
            &a_ts,
            (0, 16),
            "newSym",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("rename after indexing");
    assert_eq!(plan.file_count, 2);
    mgr_ren.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn never_ending_progress_returns_timeout_within_budget() {
    let root = temp_dir("stuck-progress");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let a_ts = root.join("a.ts");
    fs::write(&a_ts, "export function oldSym() {}\n").expect("write a.ts");

    let script = root.join("stuck_progress_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          capabilities: {
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            diagnosticProvider: { interFileDependencies: false, workspaceDiagnostics: false },
            referencesProvider: true,
            renameProvider: { prepareProvider: true },
          },
        },
      });
    } else if (msg.method === "initialized") {
      send({ jsonrpc: "2.0", id: 1, method: "window/workDoneProgress/create", params: { token: "stuck" } });
      send({ jsonrpc: "2.0", method: "$/progress", params: { token: "stuck", value: { kind: "begin", title: "stuck" } } });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write stuck_progress_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);
    let budget = Duration::from_millis(300);

    let diag_err = mgr
        .diagnostics_for_file(&a_ts, &root, Some(budget))
        .await
        .expect_err("stuck progress diagnostics must timeout");
    assert!(
        matches!(diag_err, LspError::Timeout { .. }),
        "expected Timeout, got {diag_err:?}"
    );

    let refs_start = std::time::Instant::now();
    let refs_err = mgr
        .references_at(&a_ts, (0, 16), true, &root, Some(budget))
        .await
        .expect_err("stuck progress references must timeout");
    assert!(
        matches!(refs_err, LspError::Timeout { .. }),
        "expected Timeout, got {refs_err:?}"
    );
    assert!(
        refs_start.elapsed() < Duration::from_millis(1200),
        "references exceeded shared budget: {:?}",
        refs_start.elapsed()
    );

    let ren_start = std::time::Instant::now();
    let ren_err = mgr
        .prepare_and_rename(
            &a_ts,
            (0, 16),
            "newSym",
            std::slice::from_ref(&root),
            &root,
            Some(budget),
        )
        .await
        .expect_err("stuck progress rename must timeout");
    assert!(
        matches!(ren_err, LspError::Timeout { .. }),
        "expected Timeout, got {ren_err:?}"
    );
    assert!(
        ren_start.elapsed() < Duration::from_millis(1200),
        "rename exceeded shared budget: {:?}",
        ren_start.elapsed()
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cold_empty_refs_and_invalid_params_retry_after_settle() {
    let root = temp_dir("cold-retry");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let a_ts = root.join("a.ts");
    fs::write(&a_ts, "export function oldSym() {}\n").expect("write a.ts");

    let script = root.join("cold_retry_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);
let refCalls = 0;
let prepCalls = 0;
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          capabilities: {
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            referencesProvider: true,
            renameProvider: { prepareProvider: true },
          },
        },
      });
    } else if (msg.method === "textDocument/references") {
      refCalls += 1;
      if (refCalls === 1) {
        send({ jsonrpc: "2.0", id: msg.id, result: [] });
      } else {
        send({
          jsonrpc: "2.0",
          id: msg.id,
          result: [{ uri: msg.params.textDocument.uri, range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } } }],
        });
      }
    } else if (msg.method === "textDocument/prepareRename") {
      prepCalls += 1;
      if (prepCalls === 1) {
        send({ jsonrpc: "2.0", id: msg.id, error: { code: -32602, message: "cold" } });
      } else {
        send({
          jsonrpc: "2.0",
          id: msg.id,
          result: { range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } }, placeholder: "oldSym" },
        });
      }
    } else if (msg.method === "textDocument/rename") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          changes: {
            [msg.params.textDocument.uri]: [{ range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } }, newText: msg.params.newName }],
          },
        },
      });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write cold_retry_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    let (_, locs) = mgr
        .references_at(&a_ts, (0, 16), true, &root, Some(Duration::from_secs(5)))
        .await
        .expect("references should retry empty cold response");
    assert_eq!(locs.len(), 1);

    let plan = mgr
        .prepare_and_rename(
            &a_ts,
            (0, 16),
            "newSym",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("prepareRename should retry cold -32602");
    assert_eq!(plan.file_count, 1);

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn prepare_and_rename_resyncs_modified_open_sibling_and_catches_concurrent_race() {
    let root = temp_dir("sibling-resync");
    let src = root.join("src");
    fs::create_dir_all(&src).expect("create src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");
    let a_rs = src.join("a.rs");
    let b_rs = src.join("b.rs");
    let c_rs = src.join("c.rs");
    fs::write(&a_rs, "pub fn old_sym() {}\n").expect("write a.rs");
    fs::write(&b_rs, "pub fn caller() { crate::old_sym(); }\n").expect("write b.rs");
    fs::write(&c_rs, "pub fn stale_removed() {}\n").expect("write c.rs");

    let script = root.join("rust_sibling_lsp.mjs");
    fs::write(
        &script,
        r#"
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

let buffer = Buffer.alloc(0);
const docs = new Map();

function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}

function findDocEntry(targetUri) {
  if (docs.has(targetUri)) return [targetUri, docs.get(targetUri)];
  const low = targetUri.toLowerCase();
  for (const [k, v] of docs.entries()) {
    if (k.toLowerCase() === low) return [k, v];
  }
  return [targetUri, undefined];
}

function findSymEdit(docText, newName) {
  const lines = docText.split(/\r?\n/);
  const edits = [];
  for (let i = 0; i < lines.length; i++) {
    const idx = lines[i].indexOf("old_sym");
    if (idx !== -1) {
      edits.push({
        range: { start: { line: i, character: idx }, end: { line: i, character: idx + 7 } },
        newText: newName,
      });
    }
  }
  return edits;
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);

    if (msg.method === "initialize") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          capabilities: {
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            renameProvider: { prepareProvider: true },
          },
        },
      });
    } else if (msg.method === "textDocument/didOpen") {
      const td = msg.params.textDocument;
      docs.set(td.uri, { version: td.version, text: td.text });
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: { uri: td.uri, version: td.version, diagnostics: [] },
      });
    } else if (msg.method === "textDocument/didChange") {
      const td = msg.params.textDocument;
      const text = msg.params.contentChanges[0].text;
      docs.set(td.uri, { version: td.version, text });
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: { uri: td.uri, version: td.version, diagnostics: [] },
      });
    } else if (msg.method === "textDocument/didClose") {
      docs.delete(msg.params.textDocument.uri);
    } else if (msg.method === "textDocument/prepareRename") {
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          range: { start: { line: msg.params.position.line, character: msg.params.position.character }, end: { line: msg.params.position.line, character: msg.params.position.character + 7 } },
          placeholder: "old_sym",
        },
      });
    } else if (msg.method === "textDocument/rename") {
      const aUri = msg.params.textDocument.uri;
      const bPath = path.join(path.dirname(fileURLToPath(aUri)), "b.rs");
      const [bUri, bDoc] = findDocEntry(pathToFileURL(bPath).href);
      const aDoc = docs.get(aUri);
      const newName = msg.params.newName;
      const docChanges = [
        { textDocument: { uri: aUri, version: aDoc.version }, edits: findSymEdit(aDoc.text, newName) },
        { textDocument: { uri: bUri, version: bDoc.version }, edits: findSymEdit(bDoc.text, newName) },
      ];
      if (newName === "race_sibling") {
        fs.writeFileSync(bPath, bDoc.text.replaceAll("old_sym", "raced_sym"), "utf8");
      }
      send({ jsonrpc: "2.0", id: msg.id, result: { documentChanges: docChanges } });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write rust_sibling_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::Rust, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    // Pre-open b.rs and c.rs in open_docs.
    mgr.diagnostics_for_file(&b_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("open b.rs");
    mgr.diagnostics_for_file(&c_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("open c.rs");

    // Mutate b.rs (shifting lines) and delete c.rs externally without notify_paths_changed.
    fs::write(
        &b_rs,
        "// external line 1\n// external line 2\npub fn caller() { crate::old_sym(); }\n",
    )
    .expect("externally mutate b.rs");
    fs::remove_file(&c_rs).expect("delete c.rs");

    let plan = mgr
        .prepare_and_rename(
            &a_rs,
            (0, 7),
            "new_sym",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("prepare_and_rename should resync pre-opened b.rs and close deleted c.rs");
    assert_eq!(plan.file_count, 2);
    assert!(plan.ops.iter().any(|op| matches!(
        op,
        LspWorkspaceFileOp::Modify { path, patch, .. }
        if path.ends_with("b.rs") && patch.contains("+pub fn caller() { crate::new_sym(); }")
    )));

    let snap = mgr.status_snapshot(std::slice::from_ref(&root));
    let rust_srv = snap
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::Rust)
        .expect("rust snapshot");
    assert_eq!(rust_srv.open_documents, 2);

    // Concurrent modification of b.rs DURING textDocument/rename must still fail.
    let race_err = mgr
        .prepare_and_rename(
            &a_rs,
            (0, 7),
            "race_sibling",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("concurrent edit during rename must fail");
    assert!(
        matches!(race_err, LspError::CannotRename(ref msg) if msg.contains("changed during rename")),
        "expected CannotRename(changed during rename), got {race_err:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn tight_budget_without_progress_preserves_empty_references_and_rpc_invalid_params() {
    let root = temp_dir("idle_tight_budget");
    let a_rs = root.join("src").join("a.rs");
    fs::create_dir_all(a_rs.parent().unwrap()).expect("mkdir src");
    fs::write(&a_rs, "pub fn a() {}\n").expect("write a.rs");

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");

    // Slow initialize (~180ms) consumes most of a 250ms request timeout with zero $/progress.
    let script = root.join("idle_slow_init_lsp.mjs");
    fs::write(
        &script,
        r#"
let buf = Buffer.alloc(0);
function send(msg) {
  const body = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, body]));
}
function feed(chunk) {
  buf = Buffer.concat([buf, chunk]);
  while (true) {
    const idx = buf.indexOf("\r\n\r\n");
    if (idx === -1) break;
    const hdr = buf.slice(0, idx).toString("ascii");
    const m = /Content-Length:\s*(\d+)/i.exec(hdr);
    const len = m ? parseInt(m[1], 10) : 0;
    const total = idx + 4 + len;
    if (buf.length < total) break;
    const msg = JSON.parse(buf.slice(idx + 4, total).toString("utf8"));
    buf = buf.slice(total);
    if (msg.method === "initialize") {
      setTimeout(() => {
        send({
          jsonrpc: "2.0",
          id: msg.id,
          result: {
            capabilities: {
              positionEncoding: "utf-16",
              textDocumentSync: 1,
              referencesProvider: true,
              renameProvider: { prepareProvider: true }
            }
          }
        });
      }, 180);
    } else if (msg.method === "textDocument/references") {
      send({ jsonrpc: "2.0", id: msg.id, result: [] });
    } else if (msg.method === "textDocument/prepareRename") {
      send({ jsonrpc: "2.0", id: msg.id, error: { code: -32602, message: "not a symbol" } });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
}
process.stdin.on("data", feed);
"#,
    )
    .expect("write idle_slow_init_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::Rust, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    // 250ms budget: initialize (~180ms) + request leaves <300ms for idle probe with 0 progress.
    let (_, refs) = mgr
        .references_at(&a_rs, (0, 7), true, &root, Some(Duration::from_millis(250)))
        .await
        .expect("idle tight-deadline empty references must not turn into indexing timeout");
    assert!(refs.is_empty(), "expected genuine empty refs, got {refs:?}");

    // Warm server with 120ms budget (<300ms idle probe) still preserves genuine -32602.
    let err = mgr
        .prepare_and_rename(
            &a_rs,
            (0, 7),
            "b",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_millis(120)),
        )
        .await
        .expect_err("genuine -32602 must be preserved");
    assert!(
        matches!(err, LspError::Rpc { code: -32602, ref message } if message.contains("not a symbol")),
        "expected Rpc(-32602) not a symbol, got {err:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn gb18030_file_supports_semantic_refs_column_alignment_and_rename_plan() {
    let root = temp_dir("gb18030-lsp");
    let script = write_mock_lsp_script(&root, false);
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");

    let gb_file = src_dir.join("cn.ts");
    let line0 = "const label = \"中文前缀\"; const oldFn = 1;";
    let content = format!("{line0}\nexport const v = oldFn;\n");
    let gb_bytes = agyrs_core::encoding::encode_text_buffer(
        &content,
        agyrs_core::encoding::DetectedEncoding::Gb18030,
        false,
    );
    assert!(
        std::str::from_utf8(&gb_bytes).is_err(),
        "test fixture must be non-UTF-8 GB18030"
    );
    fs::write(&gb_file, &gb_bytes).expect("write gb18030 file");

    let mut overrides = HashMap::new();
    overrides.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, overrides);

    let col0_utf8 = line0.find("oldFn").expect("oldFn utf8 offset") as u32;
    let (_, locs) = mgr
        .references_at(
            &gb_file,
            (0, col0_utf8),
            true,
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("gb18030 semantic_refs");
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].line, 1);
    assert_eq!(
        locs[0].column,
        col0_utf8 + 1,
        "GB18030 reference column must align to UTF-8 byte offset"
    );

    let plan = mgr
        .prepare_and_rename(
            &gb_file,
            (0, col0_utf8),
            "newFn",
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("gb18030 rename plan");
    assert!(
        plan.ops.iter().any(|op| matches!(
            op,
            LspWorkspaceFileOp::Modify { path, patch, .. }
            if path.ends_with("cn.ts")
                && patch.contains("+const label = \"中文前缀\"; const newFn = 1;")
        )),
        "expected GB18030 rename Modify patch, got {plan:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancelled_large_did_open_and_did_change_preserves_jsonrpc_framing() {
    let root = temp_dir("cancel-large-frame");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let corrupt_log = root.join("corrupt.log");
    let script = root.join("large_frame_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";

const corruptLog = {corrupt_path:?};
let buffer = Buffer.alloc(0);
const docs = new Map();

function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}

function computeDiagnostics(text) {{
  const lines = text.split(/\r?\n/);
  const diags = [];
  for (let i = 0; i < lines.length; i++) {{
    const idx = lines[i].indexOf("TYPE_ERR");
    if (idx !== -1) {{
      diags.push({{
        range: {{ start: {{ line: i, character: idx }}, end: {{ line: i, character: idx + 8 }} }},
        severity: 1,
        code: "BIG_ERR",
        source: "mock",
        message: "err",
      }});
    }}
  }}
  return diags;
}}

process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const header = buffer.slice(0, sep).toString("utf8");
    const m = /Content-Length:\s*(\d+)/i.exec(header);
    if (!m) {{
      fs.writeFileSync(corruptLog, "bad header: " + header, "utf8");
      process.exit(2);
    }}
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    let msg;
    try {{
      msg = JSON.parse(body);
    }} catch (err) {{
      fs.writeFileSync(corruptLog, "bad json: " + String(err), "utf8");
      process.exit(2);
    }}
    if (msg.method === "initialize") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: {{ capabilities: {{ positionEncoding: "utf-16", textDocumentSync: 1 }} }} }});
    }} else if (msg.method === "textDocument/didOpen") {{
      const td = msg.params.textDocument;
      docs.set(td.uri, {{ version: td.version, text: td.text }});
      const delay = td.uri.includes("big_") ? 40 : 0;
      setTimeout(() => {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{ uri: td.uri, version: td.version, diagnostics: computeDiagnostics(td.text) }},
        }});
      }}, delay);
    }} else if (msg.method === "textDocument/didChange") {{
      const td = msg.params.textDocument;
      const text = msg.params.contentChanges[0].text;
      docs.set(td.uri, {{ version: td.version, text }});
      const delay = td.uri.includes("big_") ? 40 : 0;
      setTimeout(() => {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{ uri: td.uri, version: td.version, diagnostics: computeDiagnostics(text) }},
        }});
      }}, delay);
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        corrupt_path = corrupt_log.to_string_lossy().into_owned()
    );
    fs::write(&script, script_body).expect("write large_frame_lsp");

    let probe = root.join("probe.ts");
    fs::write(&probe, "const ok = 1;\n").expect("write probe");

    let mut overrides = HashMap::new();
    overrides.insert(LspLanguage::TypeScript, script);
    let mgr = Arc::new(LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        overrides,
    ));

    let (_, init_diags) = mgr
        .diagnostics_for_file(&probe, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial probe");
    assert!(init_diags.is_empty());

    let orig_pid = mgr
        .status_snapshot(std::slice::from_ref(&root))
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::TypeScript)
        .and_then(|s| s.pid)
        .expect("live pid");

    // Large payload (> 256 KiB, well above 16 KiB) cancelled mid-flight during didOpen.
    let large_padding = format!("const pad = \"{}\";\n", "x".repeat(260_000));
    for (idx, delay_ms) in [0u64, 1, 4].into_iter().enumerate() {
        let big_open = root.join(format!("big_open_{idx}.ts"));
        fs::write(&big_open, format!("{large_padding}const ok_{idx} = 1;\n"))
            .expect("write big_open");
        let m = Arc::clone(&mgr);
        let r = root.clone();
        let h = tokio::spawn(async move {
            let _ = m
                .diagnostics_for_file(&big_open, &r, Some(Duration::from_secs(5)))
                .await;
        });
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        h.abort();
        let _ = h.await;
    }

    // Large payload (> 256 KiB) cancelled mid-flight during didChange.
    let big_change = root.join("big_change.ts");
    fs::write(&big_change, "const v1 = 1;\n").expect("write big_change v1");
    let _ = mgr
        .diagnostics_for_file(&big_change, &root, Some(Duration::from_secs(5)))
        .await
        .expect("open big_change v1");
    fs::write(
        &big_change,
        format!("{large_padding}const bad = TYPE_ERR;\n"),
    )
    .expect("write big_change v2");
    let m = Arc::clone(&mgr);
    let r = root.clone();
    let f = big_change.clone();
    let h = tokio::spawn(async move {
        let _ = m
            .diagnostics_for_file(&f, &r, Some(Duration::from_secs(5)))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(2)).await;
    h.abort();
    let _ = h.await;

    // Reusing the exact same client must still produce valid framed responses.
    let cur_pid = mgr
        .status_snapshot(std::slice::from_ref(&root))
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::TypeScript)
        .and_then(|s| s.pid);
    assert_eq!(cur_pid, Some(orig_pid), "client must stay alive and reused");

    fs::write(&probe, "const broken = TYPE_ERR;\n").expect("mutate probe");
    let (_, probe_diags) = mgr
        .diagnostics_for_file(&probe, &root, Some(Duration::from_secs(5)))
        .await
        .expect("probe diagnostics after cancelled large frames");
    assert_eq!(probe_diags.len(), 1);
    assert_eq!(probe_diags[0].code.as_deref(), Some("BIG_ERR"));

    let (_, big_diags) = mgr
        .diagnostics_for_file(&big_change, &root, Some(Duration::from_secs(5)))
        .await
        .expect("big_change diagnostics after cancelled didChange");
    assert_eq!(big_diags.len(), 1);
    assert!(
        !corrupt_log.exists(),
        "server observed corrupted JSON-RPC frame: {:?}",
        fs::read_to_string(&corrupt_log).ok()
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shutdown_all_force_kills_unresponsive_process_after_timeout() {
    let root = temp_dir("hang-shutdown");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let main_ts = root.join("main.ts");
    fs::write(&main_ts, "const ok = 1;\n").expect("write main.ts");

    let script = root.join("hang_shutdown_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);
function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}
setInterval(() => {}, 60000);
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {
      send({ jsonrpc: "2.0", id: msg.id, result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1 } } });
    } else if (msg.method === "textDocument/didOpen") {
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: { uri: msg.params.textDocument.uri, version: msg.params.textDocument.version, diagnostics: [] },
      });
    } else if (msg.method === "shutdown") {
      // Deliberately stop reading stdin and never exit.
      process.stdin.pause();
    }
  }
});
"#,
    )
    .expect("write hang_shutdown_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    let (_, diags) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial diagnostics");
    assert!(diags.is_empty());

    let pid = mgr
        .status_snapshot(std::slice::from_ref(&root))
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::TypeScript)
        .and_then(|s| s.pid)
        .expect("running pid");

    mgr.shutdown_all().await;

    #[cfg(windows)]
    assert_pid_exits(pid, "shutdown_all on unresponsive process").await;

    let snap = mgr.status_snapshot(std::slice::from_ref(&root));
    assert!(
        snap.servers.iter().all(|s| s.pid.is_none()),
        "expected no live pid after shutdown_all: {snap:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hanging_initialize_is_promptly_cancelled_by_stop_and_shutdown_all() {
    let root = temp_dir("hang-init-cancel");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let pid_file = root.join("hang_init.pid");
    let script = root.join("hang_init_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";
fs.writeFileSync({pid_path:?}, String(process.pid), "utf8");
setInterval(() => {{}}, 60000);
process.stdin.resume();
"#,
        pid_path = pid_file.to_string_lossy().into_owned()
    );
    fs::write(&script, script_body).expect("write hang_init_lsp");

    // Case A: stop() cancels hanging cold start without waiting 20s.
    let mut ov1 = HashMap::new();
    ov1.insert(LspLanguage::TypeScript, script.clone());
    let mgr1 = Arc::new(LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        ov1,
    ));
    let mgr1_bg = Arc::clone(&mgr1);
    let root_bg = root.clone();
    let warm1 =
        tokio::spawn(async move { mgr1_bg.warmup(&root_bg, LspLanguage::TypeScript).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !pid_file.is_file() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pid_file.is_file(), "hanging init child should have spawned");
    let pid1: u32 = fs::read_to_string(&pid_file)
        .expect("read pid1")
        .trim()
        .parse()
        .expect("parse pid1");

    let stop_started = std::time::Instant::now();
    let stopped = mgr1.stop(&root, LspLanguage::TypeScript).await;
    assert!(
        stopped,
        "stop() must report cancelling an active cold start"
    );
    assert!(
        stop_started.elapsed() < Duration::from_secs(3),
        "stop() blocked instead of cancelling hanging initialize: {:?}",
        stop_started.elapsed()
    );
    assert!(warm1.await.expect("join warm1").is_err());
    #[cfg(windows)]
    assert_pid_exits(pid1, "stop() during hanging initialize").await;

    // Case B: shutdown_all() cancels hanging cold start without waiting 20s.
    let _ = fs::remove_file(&pid_file);
    let mut ov2 = HashMap::new();
    ov2.insert(LspLanguage::TypeScript, script);
    let mgr2 = Arc::new(LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        ov2,
    ));
    let mgr2_bg = Arc::clone(&mgr2);
    let root_bg2 = root.clone();
    let warm2 =
        tokio::spawn(async move { mgr2_bg.warmup(&root_bg2, LspLanguage::TypeScript).await });

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while !pid_file.is_file() && tokio::time::Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        pid_file.is_file(),
        "second hanging init child should have spawned"
    );
    let pid2: u32 = fs::read_to_string(&pid_file)
        .expect("read pid2")
        .trim()
        .parse()
        .expect("parse pid2");

    let shutdown_started = std::time::Instant::now();
    mgr2.shutdown_all().await;
    assert!(
        shutdown_started.elapsed() < Duration::from_secs(3),
        "shutdown_all() blocked instead of cancelling hanging initialize: {:?}",
        shutdown_started.elapsed()
    );
    assert!(warm2.await.expect("join warm2").is_err());
    let snap2 = mgr2.status_snapshot(std::slice::from_ref(&root));
    assert!(
        snap2.servers.iter().all(|s| s.pid.is_none()
            && s.state != LspServerState::Ready
            && s.state != LspServerState::Starting),
        "unexpected live/starting state after shutdown_all: {snap2:?}"
    );
    #[cfg(windows)]
    assert_pid_exits(pid2, "shutdown_all() during hanging initialize").await;

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cross_file_change_refreshes_diagnostics_and_concurrent_version_bump_does_not_timeout() {
    let root = temp_dir("cross-file-diag");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let helper_ts = root.join("helper.ts");
    let main_ts = root.join("main.ts");
    let race_ts = root.join("race.ts");
    fs::write(&helper_ts, "export const x: string = 'bad';\n").expect("write helper");
    fs::write(
        &main_ts,
        "import { x } from './helper';\nexport const n: number = x;\n",
    )
    .expect("write main");
    fs::write(&race_ts, "const a = 1;\n").expect("write race");

    let script = root.join("cross_file_lsp.mjs");
    fs::write(
        &script,
        r#"
import fs from "node:fs";
import { fileURLToPath } from "node:url";

let buffer = Buffer.alloc(0);
let mainUri = null;
let helperPath = null;

function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}

function makeDiag(code, message) {
  return [{
    range: { start: { line: 1, character: 0 }, end: { line: 1, character: 6 } },
    severity: 1,
    code,
    source: "mock-cross",
    message,
  }];
}

function scheduleCrossFileRecheck() {
  if (!mainUri || !helperPath) return;
  const text = fs.existsSync(helperPath) ? fs.readFileSync(helperPath, "utf8") : "";
  setTimeout(() => {
    send({ jsonrpc: "2.0", method: "$/progress", params: { token: "recheck", value: { kind: "begin", title: "recheck" } } });
    setTimeout(() => {
      let diags;
      if (text.includes("RESYNC_CLEAN")) {
        diags = [];
      } else if (text.includes("FIXED_HELPER")) {
        diags = makeDiag("CROSS_FIXED", "updated after helper change");
      } else {
        diags = makeDiag("CROSS_OLD", "initial cross-file error");
      }
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: { uri: mainUri, version: 1, diagnostics: diags },
      });
      send({ jsonrpc: "2.0", method: "$/progress", params: { token: "recheck", value: { kind: "end" } } });
    }, 90);
  }, 50);
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);

    if (msg.method === "initialize") {
      send({ jsonrpc: "2.0", id: msg.id, result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1 } } });
    } else if (msg.method === "textDocument/didOpen") {
      const td = msg.params.textDocument;
      if (td.uri.toLowerCase().endsWith("/main.ts")) {
        mainUri = td.uri;
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version, diagnostics: makeDiag("CROSS_OLD", "initial") },
        });
      } else if (td.uri.toLowerCase().endsWith("/helper.ts")) {
        helperPath = fileURLToPath(td.uri);
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version, diagnostics: [] },
        });
      } else if (td.uri.toLowerCase().endsWith("/race.ts")) {
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version, diagnostics: makeDiag("RACE_V1", "v1") },
        });
      }
    } else if (msg.method === "textDocument/didChange") {
      const td = msg.params.textDocument;
      if (td.uri.toLowerCase().endsWith("/helper.ts")) {
        helperPath = fileURLToPath(td.uri);
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version, diagnostics: [] },
        });
        scheduleCrossFileRecheck();
      } else if (td.uri.toLowerCase().endsWith("/race.ts")) {
        // Simulate concurrent bump: client sent v2, server publishes coalesced v3.
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version + 1, diagnostics: makeDiag("RACE_V3", "v3") },
        });
      }
    } else if (msg.method === "workspace/didChangeWatchedFiles") {
      for (const ch of msg.params.changes || []) {
        if (String(ch.uri).toLowerCase().endsWith("/helper.ts")) {
          helperPath = fileURLToPath(ch.uri);
          scheduleCrossFileRecheck();
        }
      }
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write cross_file_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    let (_, d1) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial main diagnostics");
    assert_eq!(d1.len(), 1);
    assert_eq!(d1[0].code.as_deref(), Some("CROSS_OLD"));

    // Mutate helper.ts and notify_paths_changed; main.ts itself is unchanged.
    fs::write(&helper_ts, "export const x: number = 1; // FIXED_HELPER\n").expect("update helper");
    mgr.notify_paths_changed(std::slice::from_ref(&helper_ts))
        .await;
    let (_, d2) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("refreshed cross-file diagnostics");
    assert_eq!(d2.len(), 1);
    assert_eq!(
        d2[0].code.as_deref(),
        Some("CROSS_FIXED"),
        "must not return stale cached CROSS_OLD after cross-file change"
    );

    // Open helper.ts, then modify it externally without notify_paths_changed;
    // diagnostics(main.ts) must resync open helper.ts and observe RESYNC_CLEAN.
    let _ = mgr
        .diagnostics_for_file(&helper_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("open helper");
    fs::write(&helper_ts, "export const x: number = 2; // RESYNC_CLEAN\n").expect("mutate helper");
    let (_, d3) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("diagnostics after open-doc resync");
    assert!(
        d3.is_empty(),
        "expected empty diagnostics after resyncing modified open helper.ts, got {d3:?}"
    );

    // Concurrent version bump (v2 -> server publishes v3) must succeed without false timeout.
    let (_, r1) = mgr
        .diagnostics_for_file(&race_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("race v1");
    assert_eq!(r1[0].code.as_deref(), Some("RACE_V1"));
    fs::write(&race_ts, "const a = 2;\n").expect("write race v2");
    let (_, r2) = mgr
        .diagnostics_for_file(&race_ts, &root, Some(Duration::from_secs(2)))
        .await
        .expect("published version v3 >= v2 must not timeout");
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0].code.as_deref(), Some("RACE_V3"));

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[cfg(windows)]
#[tokio::test]
async fn open_docs_case_only_rename_closes_old_uri() {
    let root = temp_dir("case-close");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let upper = root.join("Foo.ts");
    let lower = root.join("foo.ts");
    fs::write(&upper, "export const Foo = 1;\n").expect("write Foo.ts");

    let closed_log = root.join("closed_uris.log");
    let script = root.join("case_close_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";
const closedLog = {closed_path:?};
let buffer = Buffer.alloc(0);
function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}
process.stdin.on("data", (chunk) => {{
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {{
    const sep = buffer.indexOf("\r\n\r\n");
    if (sep === -1) break;
    const m = /Content-Length:\s*(\d+)/i.exec(buffer.slice(0, sep).toString("utf8"));
    if (!m) break;
    const len = Number(m[1]);
    if (buffer.length < sep + 4 + len) break;
    const body = buffer.slice(sep + 4, sep + 4 + len).toString("utf8");
    buffer = buffer.slice(sep + 4 + len);
    const msg = JSON.parse(body);
    if (msg.method === "initialize") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: {{ capabilities: {{ positionEncoding: "utf-16", textDocumentSync: 1 }} }} }});
    }} else if (msg.method === "textDocument/didOpen") {{
      const u = msg.params.textDocument.uri;
      const isLower = u.endsWith("/foo.ts");
      setTimeout(() => {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{
            uri: u,
            version: msg.params.textDocument.version,
            diagnostics: isLower
              ? [{{ range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 6 }} }}, severity: 1, message: "real error in foo.ts" }}]
              : [],
          }},
        }});
      }}, isLower ? 60 : 5);
    }} else if (msg.method === "textDocument/didClose") {{
      const u = msg.params.textDocument.uri;
      fs.appendFileSync(closedLog, u + "\n", "utf8");
      setTimeout(() => {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{ uri: u, diagnostics: [] }},
        }});
      }}, 20);
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        closed_path = closed_log.to_string_lossy().into_owned()
    );
    fs::write(&script, script_body).expect("write case_close_lsp");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    let (_, d1) = mgr
        .diagnostics_for_file(&upper, &root, Some(Duration::from_secs(5)))
        .await
        .expect("open Foo.ts");
    assert!(d1.is_empty());

    fs::rename(&upper, &lower).expect("case-only rename Foo.ts -> foo.ts");
    mgr.notify_paths_changed(&[upper.clone(), lower.clone()])
        .await;

    let (_, d2) = mgr
        .diagnostics_for_file(&lower, &root, Some(Duration::from_secs(5)))
        .await
        .expect("diagnostics on foo.ts");
    assert_eq!(
        d2.len(),
        1,
        "didClose(Foo.ts) empty diagnostics must not mask real foo.ts diagnostics: {d2:?}"
    );
    assert!(d2[0].message.contains("real error in foo.ts"));

    let closed = fs::read_to_string(&closed_log).unwrap_or_default();
    assert!(
        closed.lines().any(|line| line.ends_with("/Foo.ts")),
        "expected didClose for old Foo.ts URI, got: {closed:?}"
    );
    let snap = mgr.status_snapshot(std::slice::from_ref(&root));
    let ts_srv = snap
        .servers
        .iter()
        .find(|s| s.language == LspLanguage::TypeScript)
        .expect("ts snapshot");
    assert_eq!(ts_srv.open_documents, 1);

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[cfg(windows)]
#[tokio::test]
async fn non_npm_cmd_in_spaced_directory_launches_successfully() {
    let root = temp_dir("cmd-space-launch");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");
    let main_ts = root.join("main.ts");
    fs::write(&main_ts, "const e = TYPE_ERR;\n").expect("write main.ts");

    let spaced_dir = root.join("my lsp tools");
    fs::create_dir_all(&spaced_dir).expect("mkdir spaced");
    let mock_js = write_mock_lsp_script(&spaced_dir, false);
    let stem = mock_js
        .file_stem()
        .and_then(|s| s.to_str())
        .expect("mock_lsp stem");
    let cmd_wrapper = spaced_dir.join("run mock lsp.cmd");
    // Indirection through a variable keeps unwrap_npm_cmd_shim() returning None so this tests
    // the real `cmd.exe /d /e:on /v:off /s /c` launch path with spaces in the batch path.
    let cmd_body = format!("@ECHO off\r\nSET \"MOD=%~dp0{stem}\"\r\nnode \"%MOD%.mjs\" %*\r\n");
    fs::write(&cmd_wrapper, cmd_body).expect("write spaced cmd wrapper");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, cmd_wrapper);
    let mgr = LspManager::with_overrides(1, Duration::from_secs(60), false, ov);

    let (_, diags) = mgr
        .diagnostics_for_file(&main_ts, &root, Some(Duration::from_secs(8)))
        .await
        .expect("spaced non-npm .cmd LSP must launch and return diagnostics");
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].code.as_deref(), Some("TS999"));

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}
