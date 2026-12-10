use agyrs_lsp::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticSeverity, LspError, LspLanguage, LspLocation,
    LspManager, LspRenamePlan, LspServerState, LspServerStatusSnapshot, LspStatusSnapshot,
    LspWorkspaceFileOp, is_lsp_disabled, resolve_language_server,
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

#[tokio::test]
async fn real_typescript_lsp_smoke_when_installed_in_isolated_temp_dir() {
    let root = temp_dir("real-ts");
    let detected: Result<LspDetectedServer, LspError> =
        resolve_language_server(LspLanguage::TypeScript, &root);
    let Ok(srv) = detected else {
        let _ = fs::remove_dir_all(&root);
        return;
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
    let Ok(srv) = resolve_language_server(LspLanguage::Python, &root) else {
        let _ = fs::remove_dir_all(&root);
        return;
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
