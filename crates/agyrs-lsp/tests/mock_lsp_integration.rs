#[path = "mock_lsp_integration/lifecycle.rs"]
mod lifecycle;

use agyrs_lsp::{
    LspDetectedServer, LspDiagnostic, LspDiagnosticRelated, LspDiagnosticSeverity, LspError,
    LspLanguage, LspLocation, LspManager, LspRenamePlan, LspServerState, LspServerStatusSnapshot,
    LspStatusSnapshot, LspWorkspaceFileOp, find_project_root, is_lsp_disabled,
    resolve_language_server,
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
        message: lines[i].includes("TYPE_ERR_NEW") ? "New type error" : "Mock type error at TYPE_ERR",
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
          inlayHintProvider: true,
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
  if (msg.method === "textDocument/definition" || msg.method === "textDocument/implementation") {{
    const uri = msg.params.textDocument.uri;
    const range = {{ start: msg.params.position, end: msg.params.position }};
    const result = msg.method === "textDocument/definition"
      ? {{ uri, range }}
      : [{{ targetUri: uri, targetRange: range, targetSelectionRange: range }}];
    send({{ jsonrpc: "2.0", id: msg.id, result }});
    return;
  }}
  if (msg.method === "textDocument/hover") {{
    send({{ jsonrpc: "2.0", id: msg.id, result: {{ contents: {{ kind: "markdown", value: "oldFn: number" }} }} }});
    return;
  }}
  if (msg.method === "textDocument/inlayHint") {{
    const position = msg.params.range.start;
    setTimeout(() => send({{ jsonrpc: "2.0", id: msg.id, result: [{{ kind: 1, position, label: ": number" }}] }}), 220);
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
  if (msg.method === "textDocument/codeAction") {{
    const uri = msg.params.textDocument.uri;
    const missing = msg.params.context.diagnostics.find(diagnostic => diagnostic.code === "TS999");
    const origin = {{ line: 0, character: 0 }};
    const importEdit = {{ range: {{ start: origin, end: origin }}, newText: "import {{ TYPE_ERR }} from './types';\n" }};
    const edit = {{ documentChanges: [{{ textDocument: {{ uri, version: docs.get(uri).version }}, edits: [importEdit] }}] }};
    send({{ jsonrpc: "2.0", id: msg.id, result: missing ? [
      {{ title: "Untrusted command", kind: "quickfix", edit, command: {{ command: "no" }} }},
      {{ title: "Import TYPE_ERR", kind: "quickfix", edit }},
    ] : [] }});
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
async fn cancelled_change_resends_restored_text_at_a_new_version() {
    let root = temp_dir("cancelled-did-change");
    let script = write_mock_lsp_script(&root, true);
    let versions = root.join("versions.log");
    let body = fs::read_to_string(&script).unwrap().replace(
        "if (msg.method === \"textDocument/didChange\") {",
        &format!(
            r#"if (msg.method === "textDocument/didChange") {{
                fs.appendFileSync({versions:?}, String(msg.params.textDocument.version) + "\n");"#
        ),
    );
    fs::write(&script, body).unwrap();
    let mgr = LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        HashMap::from([(LspLanguage::TypeScript, script)]),
    );
    let file = root.join("main.ts");
    let initial = "const value = 1;\n";
    let query = || mgr.diagnostics_for_file(&file, &root, Some(Duration::from_secs(5)));
    fs::write(&file, initial).unwrap();
    assert!(query().await.unwrap().1.is_empty());

    // On the current-thread runtime the first poll queues didChange, but the
    // writer cannot acknowledge it until control returns to the executor.
    fs::write(&file, "const value = TYPE_ERR;\n").unwrap();
    tokio::select! {
        biased;
        result = query() => panic!("unexpected synchronous response: {result:?}"),
        () = std::future::ready(()) => {}
    }
    fs::write(&file, initial).unwrap();
    let result = query().await;
    mgr.shutdown_all().await;
    let versions = fs::read_to_string(versions).unwrap();
    fs::remove_dir_all(root).unwrap();
    assert_eq!(versions, "2\n3\n");
    assert!(result.unwrap().1.is_empty());
}

#[tokio::test]
async fn semantic_requests_reject_disk_changes_even_before_watcher_delivery() {
    let root = temp_dir("stale-source");
    let script = write_mock_lsp_script(&root, true);
    let body = fs::read_to_string(&script)
        .unwrap()
        .replace("referencesProvider: true,", "referencesProvider: true, callHierarchyProvider: true,")
        .replace("function handleMsg(msg) {", r#"
function handleMsg(msg) {
  const target = msg.params?.textDocument?.uri ?? msg.params?.item?.uri;
  const method = msg.method?.split('/').at(-1);
  if (target?.endsWith('/' + method + '.ts')) {
    fs.writeFileSync(new URL(target), 'const newFn = 2;\n');
  }
  if (method === 'prepareCallHierarchy') {
    return send({jsonrpc: '2.0', id: msg.id, result: [{uri: target, selectionRange: {start: msg.params.position}}]});
  }
  if (method === 'incomingCalls') return send({jsonrpc: '2.0', id: msg.id, result: []});
  if (method === 'references' && target?.endsWith('/references.ts')) {
    send({jsonrpc: '2.0', method: '$/progress', params: {token: 'busy', value: {kind: 'begin', title: 'busy'}}});
    return send({jsonrpc: '2.0', id: msg.id, result: []});
  }
"#);
    fs::write(&script, body).unwrap();
    let mgr = LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        HashMap::from([(LspLanguage::TypeScript, script)]),
    );
    let timeout = Duration::from_secs(5);
    let source = "const oldFn = 1;\n";
    let rev = agyrs_core::rev::content_rev(source);
    let cursor = ((0, 6), rev.as_str());
    let file = |name: &str| {
        let path = root.join(format!("{name}.ts"));
        fs::write(&path, source).unwrap();
        path
    };
    let results = [
        mgr.inspect_at(&file("hover"), cursor, &root, Some(timeout))
            .await
            .map(drop),
        mgr.call_hierarchy_at(&file("incomingCalls"), cursor, &root, true, timeout)
            .await
            .map(drop),
        mgr.code_actions(
            &file("codeAction"),
            cursor,
            std::slice::from_ref(&root),
            &root,
            Some(timeout),
        )
        .await
        .map(drop),
        mgr.diagnostics_for_file(&file("diagnostic"), &root, Some(timeout))
            .await
            .map(drop),
        // A stale empty response must not enter the progress wait.
        mgr.references_at_checked(
            &file("references"),
            ((0, 6), Some(&rev)),
            true,
            &root,
            Some(timeout),
        )
        .await
        .map(drop),
    ];
    mgr.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
    for result in &results {
        assert!(
            matches!(result, Err(LspError::Protocol { message, .. }) if message.contains("source changed")),
            "{results:?}"
        );
    }
}

#[tokio::test]
async fn invalidation_can_finish_during_hover_and_rejects_the_old_reply() {
    for change in [
        HoverChange::Rewrite,
        HoverChange::Oversized,
        HoverChange::Reopen,
    ] {
        Box::pin(check_invalidation_during_hover(change)).await;
    }
}

enum HoverChange {
    Rewrite,
    Oversized,
    Reopen,
}

async fn check_invalidation_during_hover(change: HoverChange) {
    let root = temp_dir("invalidate-during-hover");
    let script = write_mock_lsp_script(&root, false);
    let marker = root.join("hover.pending");
    let body = fs::read_to_string(&script)
        .expect("read mock server")
        .replace(
            "if (msg.method === \"textDocument/hover\") {",
            &format!(
                r#"if (msg.method === "textDocument/hover") {{
            globalThis.hoverId = msg.id;
            fs.writeFileSync({marker:?}, 'pending');
            return;
        }}
        if (msg.method === "workspace/didChangeWatchedFiles" && msg.params.changes[0].type !== 3) {{
            msg.id = globalThis.hoverId;"#
            ),
        );
    fs::write(&script, body).expect("install delayed hover handler");
    let path = root.join("src.ts");
    let source = "const oldFn = 1;\n";
    let rev = agyrs_core::rev::content_rev(source);
    fs::write(&path, source).expect("write initial source");
    let mgr = LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        HashMap::from([(LspLanguage::TypeScript, script)]),
    );
    mgr.warmup_at(&path, &root, LspLanguage::TypeScript)
        .await
        .expect("start mock TypeScript server");
    let inspect = mgr.inspect_with_options(
        &path,
        ((0, 6), &rev),
        &root,
        Some(Duration::from_secs(8)),
        true,
        None,
    );
    let change = async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        match change {
            HoverChange::Rewrite => fs::write(&path, "const oldFn = 2;\n").expect("rewrite target"),
            HoverChange::Oversized => fs::File::create(&path)
                .expect("replace source")
                .set_len(16 * 1024 * 1024 + 1)
                .expect("grow source beyond the sync limit"),
            HoverChange::Reopen => {
                fs::remove_file(&path).expect("remove target to close the original document");
                mgr.notify_paths_changed(std::slice::from_ref(&path)).await;
                fs::write(&path, source).expect("restore original source before reopening");
                Box::pin(mgr.diagnostics_for_file(&path, &root, None))
                    .await
                    .expect("reopen the same text at version one");
            }
        }
        mgr.notify_paths_changed(std::slice::from_ref(&path)).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(Box::pin(inspect), change)
    })
    .await
    .expect("invalidation must finish before the hover timeout");
    let error = result.expect_err("the old hover reply must be rejected");
    assert!(error.to_string().contains("source changed"), "{error}");
    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn warm_inspection_holds_lease_until_reply_then_reaps_without_another_request() {
    let root = temp_dir("warm-idle");
    let script = write_mock_lsp_script(&root, false);
    let path = root.join("src.ts");
    let source = "const oldFn = 1;\n";
    let rev = agyrs_core::rev::content_rev(source);
    fs::write(&path, source).unwrap();
    let mgr = LspManager::with_overrides(
        1,
        Duration::from_millis(100),
        false,
        HashMap::from([(LspLanguage::TypeScript, script)]),
    );
    let inspect = || {
        mgr.inspect_with_options(
            &path,
            ((0, 6), &rev),
            &root,
            Some(Duration::from_secs(5)),
            true,
            Some((1, 1)),
        )
    };
    assert!(inspect().await.is_err());
    assert!(mgr.status_snapshot(&[]).servers.is_empty());
    let warm = mgr
        .warmup_at(&path, &root, LspLanguage::TypeScript)
        .await
        .unwrap();
    let info = inspect().await.unwrap();
    let hints = info.type_hints.unwrap().unwrap();
    assert_eq!(hints[0].label, ": number");
    assert_eq!(mgr.status_snapshot(&[]).servers[0].pid, warm.pid);
    assert_pid_exits(warm.pid.unwrap(), "idle timer").await;
    assert_eq!(
        mgr.status_snapshot(&[]).servers[0].state,
        LspServerState::Stopped
    );
    assert!(inspect().await.is_err());
    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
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

    let initial = fs::read_to_string(&ts_file).unwrap();
    let revision = agyrs_core::rev::content_rev(&initial);
    let actions = mgr
        .code_actions(
            &ts_file,
            ((1, 13), &revision),
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("preview code actions");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].title, "Import TYPE_ERR");
    assert!(
        matches!(&actions[0].plan.ops[..], [LspWorkspaceFileOp::Modify {expected_rev,patch,..}] if expected_rev == &revision && patch.contains("+import { TYPE_ERR }"))
    );
    assert_eq!(fs::read_to_string(&ts_file).unwrap(), initial);
    assert!(
        mgr.code_actions(
            &ts_file,
            ((1, 13), "000000000000"),
            std::slice::from_ref(&root),
            &root,
            None,
        )
        .await
        .is_err()
    );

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

    let revision = agyrs_core::rev::content_rev(&fs::read_to_string(&ts_file).expect("read ts"));
    let info = mgr
        .inspect_at(&ts_file, ((0, col0_utf8), &revision), &root, None)
        .await
        .expect("inspect");
    assert_eq!(info.hover.unwrap().as_deref(), Some("oldFn: number"));
    for section in [info.definitions, info.implementations, info.references] {
        let sites = section
            .expect("valid locations")
            .expect("non-null locations");
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].byte_column0(line0), col0_utf8 as usize);
    }
    let stale = mgr
        .inspect_at(&ts_file, ((0, col0_utf8), "stale"), &root, None)
        .await
        .expect_err("source changed");
    assert!(stale.to_string().contains("changed"));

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
    assert!(
        pull_mgr
            .diagnostics_if_warm(&pull_file, &pull_dir, Duration::from_millis(400))
            .await
            .is_none()
    );
    assert!(pull_mgr.status_snapshot(&[]).servers.is_empty());
    let (_, pull_diags) = pull_mgr
        .diagnostics_for_file(&pull_file, &pull_dir, Some(Duration::from_secs(5)))
        .await
        .expect("pull diags");
    assert_eq!(pull_diags.len(), 1);
    assert_eq!(
        pull_mgr
            .diagnostics_if_warm(&pull_file, &pull_dir, Duration::from_millis(400))
            .await
            .unwrap(),
        pull_diags
    );
    // A same-text refresh must preserve the baseline used to rank new diagnostics.
    pull_mgr
        .notify_paths_changed(std::slice::from_ref(&pull_file))
        .await;
    let old = agyrs_core::rev::content_rev("const e = TYPE_ERR;\n");
    let changed = "const e = TYPE_ERR;\nconst f = TYPE_ERR_NEW;\n";
    fs::write(&pull_file, changed).unwrap();
    let warm_diagnostics = |rev| {
        pull_mgr.diagnostics_for_revision_if_warm(
            &pull_file,
            &pull_dir,
            rev,
            Some(&old),
            Duration::from_millis(400),
        )
    };
    assert!(warm_diagnostics(&old).await.is_none());
    let current = agyrs_core::rev::content_rev(changed);
    let diagnostics = warm_diagnostics(&current).await.unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0].message, "New type error");
    pull_mgr.shutdown_all().await;

    // Disabled manager & global helper check
    let _ = is_lsp_disabled();
    let disabled_mgr = LspManager::with_overrides(1, Duration::from_secs(10), true, HashMap::new());
    assert!(
        disabled_mgr
            .diagnostics_if_warm(&pull_file, &pull_dir, Duration::from_millis(400))
            .await
            .is_none()
    );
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
async fn cpp_discovers_clangd_and_routes_to_nearest_project() {
    let root = temp_dir("cpp-config");
    let project = root.join("nested");
    let source_dir = project.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(project.join("compile_flags.txt"), "-std=c++17\n").unwrap();
    let file = source_dir.join("probe.cpp");
    let source =
        "int increment(int input) { return input + 1; }\nint caller() { return increment(4); }\n";
    fs::write(&file, source).unwrap();
    let lang = LspLanguage::from_path(&file).unwrap();
    assert_eq!(lang, LspLanguage::Cpp);
    assert_eq!(lang.language_id_for_path(Path::new("source.c")), "c");
    assert_eq!(lang.language_id_for_path(&file), "cpp");
    let boundary = find_project_root(&file, lang, &root);
    assert_eq!(
        boundary,
        agyrs_core::paths::canonicalize_best_effort(&project)
    );
    let detected = resolve_language_server(lang, &boundary);
    if matches!(detected, Err(LspError::ServerNotInstalled { .. }))
        && std::env::var_os(lang.env_override_var()).is_none_or(|value| value.is_empty())
    {
        assert!(!project.join(".cache").exists());
    } else {
        let detected = detected.expect("discover configured or installed clangd");
        assert!(detected.program.is_absolute());
        assert!(
            detected
                .args
                .iter()
                .any(|arg| arg == "--enable-config=false")
        );
        assert!(
            detected
                .args
                .iter()
                .any(|arg| arg == "--background-index=false")
        );
        let manager = LspManager::new_ephemeral();
        let rev = agyrs_core::rev::content_rev(source);
        let data = manager
            .inspect_at(&file, ((1, 22), &rev), &root, None)
            .await;
        manager.shutdown_all().await;
        let info = data.expect("inspect C++ call site");
        assert!(info.hover.unwrap().unwrap().contains("increment"));
        assert_eq!(info.definitions.unwrap().unwrap()[0].line, 1);
        assert!(
            info.references
                .unwrap()
                .unwrap()
                .iter()
                .any(|site| site.line == 2)
        );
        assert!(!project.join(".cache").exists());
    }
    let _ = fs::remove_dir_all(&root);
}

async fn wait_for_external_diagnostics(
    manager: &LspManager,
    source: &Path,
    workspace: &Path,
    changed: &Path,
    timeout: Duration,
    expected: impl Fn(&[LspDiagnostic]) -> bool,
) {
    tokio::time::timeout(timeout, async {
        loop {
            let mut reports = manager
                .diagnostics_for_files(&[(source, workspace)], timeout, timeout)
                .await;
            match reports.remove(0) {
                Ok((_, items)) if expected(&items) => break,
                Ok(_) => {}
                Err(LspError::Protocol { message, .. })
                    if message.contains("source changed")
                        || message.contains("restart the language server") => {}
                Err(err) => panic!(
                    "diagnostics failed after editing {}: {err}",
                    changed.display()
                ),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stale diagnostics after editing {}", changed.display()));
}

#[tokio::test]
async fn real_clangd_refreshes_unchanged_sources_after_workspace_writes() {
    let root = temp_dir("clangd-refresh");
    if let Err(err) = resolve_language_server(LspLanguage::Cpp, &root) {
        fs::remove_dir_all(&root).unwrap();
        skip_or_require_real_lsp(
            "real_clangd_refreshes_unchanged_sources_after_workspace_writes",
            "C++",
            &err,
        );
        return;
    }
    let main = root.join("main.cpp");
    let header = root.join("lib.h");
    let sibling = root.join("other.cpp");
    fs::write(root.join("compile_flags.txt"), "-std=c++17\n").unwrap();
    let source = "#include \"lib.h\"\nint x = VALUE;\n";
    let include = root.join("value.inc");
    let first = root.join("first.cpp");
    let last = root.join("last.cpp");
    for file in [&main, &first, &last] {
        fs::write(file, source).unwrap();
    }
    fs::write(&header, "#include \"value.inc\"\n").unwrap();
    fs::write(&include, "#define VALUE \"bad\"\n").unwrap();
    fs::write(&sibling, "int y = 0;\n").unwrap();
    let manager = LspManager::new_ephemeral();
    let timeout = Duration::from_secs(5);
    let query = || manager.diagnostics_for_file(&main, &root, Some(timeout));
    let assignment_error =
        |d: &LspDiagnostic| d.severity == LspDiagnosticSeverity::Error && d.line == 2;
    let (_, initial) = query().await.unwrap();
    assert!(initial.iter().any(assignment_error));

    fs::write(&sibling, "int y = 2;\n").unwrap();
    manager
        .notify_paths_changed(std::slice::from_ref(&sibling))
        .await;
    let mut batch = manager
        .diagnostics_for_files(&[(&main, &root)], timeout, timeout)
        .await;
    assert_eq!(batch.remove(0).unwrap().1, initial);
    assert_eq!(query().await.unwrap().1, initial);

    // The batch itself discovers a write to an already-open sibling. Recheck
    // both warm and newly opened targets, in either synchronization order.
    manager
        .diagnostics_for_file(&sibling, &root, Some(timeout))
        .await
        .unwrap();
    for (target, changed_first, value) in [
        (&main, false, 333),
        (&main, true, 4),
        (&first, false, 555),
        (&last, true, 6),
    ] {
        fs::write(&sibling, format!("int y = {value};\n")).unwrap();
        let mut paths = [(target.as_path(), root.as_path()), (&sibling, &root)];
        if changed_first {
            paths.reverse();
        }
        let mut reports = manager
            .diagnostics_for_files(&paths, timeout, timeout)
            .await;
        let (_, errors) = reports.remove(usize::from(changed_first)).unwrap();
        assert!(errors.iter().any(assignment_error));
        assert!(reports.remove(0).unwrap().1.is_empty());
    }

    // Reusing the stale error would pass the sibling cases, but fail this one.
    fs::write(&header, "#define VALUE 5\n").unwrap();
    manager
        .notify_paths_changed(std::slice::from_ref(&header))
        .await;
    assert!(query().await.unwrap().1.is_empty());
    manager.shutdown_all().await;

    // The resident file watcher also covers include fragments that cannot be
    // queried as standalone translation units.
    let inline = root.join("value.inl");
    let template = root.join("value.ipp");
    fs::write(
        &header,
        "#include \"value.inc\"\n#include \"value.inl\"\n#include \"value.ipp\"\n",
    )
    .unwrap();
    fs::write(&inline, "").unwrap();
    fs::write(&template, "").unwrap();
    manager.enable_external_changes();
    assert_eq!(query().await.unwrap().1, initial);
    for (path, value, expect_error) in [
        (&include, "5", false),
        (&inline, "\"bad\"", true),
        (&template, "7", false),
    ] {
        fs::write(path, format!("#undef VALUE\n#define VALUE {value}\n")).unwrap();
        wait_for_external_diagnostics(&manager, &main, &root, path, timeout, |items| {
            if expect_error {
                items.iter().any(assignment_error)
            } else {
                items.is_empty()
            }
        })
        .await;
    }

    let compile_flags = root.join("compile_flags.txt");
    let config_source = root.join("config.cpp");
    fs::write(&compile_flags, "-std=c++17\n-DVALUE=7\n").unwrap();
    fs::write(&config_source, "int configured = VALUE;\n").unwrap();
    let (_, configured) = manager
        .diagnostics_for_file(&config_source, &root, Some(timeout))
        .await
        .unwrap();
    assert!(configured.is_empty());

    // A cached translation unit can look clean under the old compile flags.
    // Removing the define must retire that clangd session before it answers.
    fs::write(&compile_flags, "-std=c++17\n").unwrap();
    wait_for_external_diagnostics(
        &manager,
        &config_source,
        &root,
        &compile_flags,
        timeout,
        |items| {
            items
                .iter()
                .any(|item| item.severity == LspDiagnosticSeverity::Error && item.line == 1)
        },
    )
    .await;
    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn real_clangd_restarts_after_notified_cpp_configuration_change() {
    let root = temp_dir("clangd-config-notification");
    if let Err(err) = resolve_language_server(LspLanguage::Cpp, &root) {
        fs::remove_dir_all(&root).unwrap();
        skip_or_require_real_lsp(
            "real_clangd_restarts_after_notified_cpp_configuration_change",
            "C++",
            &err,
        );
        return;
    }

    let compile_flags = root.join("compile_flags.txt");
    let source = root.join("configured.cpp");
    fs::write(&compile_flags, "-std=c++17\n-DVALUE=7\n").unwrap();
    fs::write(&source, "int configured = VALUE;\n").unwrap();
    let manager = LspManager::new_ephemeral();
    let timeout = Duration::from_secs(5);
    let (_, initial) = manager
        .diagnostics_for_file(&source, &root, Some(timeout))
        .await
        .unwrap();
    assert!(initial.is_empty());

    fs::write(&compile_flags, "-std=c++17\n").unwrap();
    manager
        .notify_paths_changed(std::slice::from_ref(&compile_flags))
        .await;
    let status = manager.status_snapshot(std::slice::from_ref(&root));
    assert_eq!(
        status
            .servers
            .iter()
            .find(|server| server.language == LspLanguage::Cpp)
            .map(|server| server.state),
        Some(LspServerState::Starting)
    );
    let (_, updated) = manager
        .diagnostics_for_file(&source, &root, Some(timeout))
        .await
        .unwrap();
    assert!(
        updated
            .iter()
            .any(|item| item.severity == LspDiagnosticSeverity::Error && item.line == 1)
    );

    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn real_python_refreshes_an_externally_edited_extended_config() {
    let root = temp_dir("python-extends");
    if let Err(err) = resolve_language_server(LspLanguage::Python, &root) {
        fs::remove_dir_all(&root).unwrap();
        skip_or_require_real_lsp(
            "real_python_refreshes_an_externally_edited_extended_config",
            "Python",
            &err,
        );
        return;
    }
    let project = root.join("package");
    let shared_dir = root.join("shared");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&shared_dir).unwrap();
    let main = project.join("main.py");
    let config = project.join("pyrightconfig.json");
    let base = project.join("base.json");
    let custom = project.join("custom.rules");
    let shared = shared_dir.join("base.json");
    let disabled = r#"{"typeCheckingMode":"standard","reportAssignmentType":"none"}"#;
    let enabled = r#"{"typeCheckingMode":"standard","reportAssignmentType":"error"}"#;
    fs::write(&main, "x: int = 'bad'\n").unwrap();
    fs::write(&config, r#"{"extends":"../shared/base.json"}"#).unwrap();
    fs::write(&base, enabled).unwrap();
    fs::write(&custom, disabled).unwrap();
    fs::write(&shared, disabled).unwrap();
    let manager = LspManager::new_ephemeral();
    manager.enable_external_changes();
    let timeout = Duration::from_secs(10);
    let has_error = |items: &[LspDiagnostic]| {
        items
            .iter()
            .any(|d| d.severity == LspDiagnosticSeverity::Error)
    };
    let (_, initial) = manager
        .diagnostics_for_file(&main, &root, Some(timeout))
        .await
        .unwrap();
    assert!(!has_error(&initial));

    // No edit notifications. Exercise the sibling first, then change the chain
    // itself and edit the newly inherited file without touching the old one.
    for (path, text, expect_error) in [
        (&shared, enabled, true),
        (&shared, disabled, false),
        (&config, r#"{"extends":"./base.json"}"#, true),
        (&base, disabled, false),
        (&base, enabled, true),
        (&base, r#"{"extends":"./custom.rules"}"#, false),
        (&custom, enabled, true),
        (&custom, r#"{"extends":"../shared/base.json"}"#, false),
        (&shared, enabled, true),
        (&shared, disabled, false),
    ] {
        fs::write(path, text).unwrap();
        wait_for_external_diagnostics(&manager, &main, &root, path, timeout, |items| {
            if expect_error {
                items.iter().any(|d| {
                    d.severity == LspDiagnosticSeverity::Error
                        && d.code.as_deref() == Some("reportAssignmentType")
                })
            } else {
                !has_error(items)
            }
        })
        .await;
    }
    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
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
    let sibling = root.join("sibling.py");
    fs::write(&sibling, "v = 1\n").unwrap();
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

    // Neither the config nor the dependency has ever been opened as a document.
    // A query immediately after either write must wait for the new main.py result.
    let config = root.join("pyrightconfig.json");
    fs::write(
        &config,
        r#"{"typeCheckingMode":"standard","reportAssignmentType":"none"}"#,
    )
    .expect("disable assignment check");
    mgr.notify_paths_changed(&[config]).await;
    let (_, clean) = mgr
        .diagnostics_for_file(&main_py, &root, Some(Duration::from_secs(15)))
        .await
        .expect("diagnostics after config reload");
    assert!(
        clean
            .iter()
            .all(|diag| diag.severity != LspDiagnosticSeverity::Error),
        "stale error after changing Python configuration: {clean:?}"
    );
    fs::write(
        &helper,
        "def greet_user(name: int) -> str:\n    return str(name)\n",
    )
    .expect("update unopened helper.py");
    mgr.notify_paths_changed(std::slice::from_ref(&helper))
        .await;
    let (_, changed) = mgr
        .diagnostics_for_file(&main_py, &root, Some(Duration::from_secs(15)))
        .await
        .expect("diagnostics after unopened dependency change");
    assert!(
        changed
            .iter()
            .any(|diag| diag.severity == LspDiagnosticSeverity::Error && diag.line == 2),
        "missing argument type error after changing helper.py: {changed:?}"
    );

    // Pyright does not normally republish main.py for an unrelated edit.
    fs::write(&sibling, "v = 2\n").unwrap();
    mgr.notify_paths_changed(&[sibling]).await;
    let (_, repeated) = mgr
        .diagnostics_for_file(&main_py, &root, Some(Duration::from_secs(5)))
        .await
        .expect("unrelated edits must not permanently disable warm diagnostics");
    assert!(
        repeated
            .iter()
            .any(|diag| diag.severity == LspDiagnosticSeverity::Error && diag.line == 2),
        "lost error after changing unrelated sibling.py: {repeated:?}"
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

    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            mgr.stop(&root, LspLanguage::TypeScript)
        )
        .await
        .is_err()
    );
    assert_pid_exits(pid, "cancelled stop on unresponsive process").await;

    let restarted = mgr
        .warmup_at(&main_ts, &root, LspLanguage::TypeScript)
        .await
        .unwrap();
    mgr.shutdown_all().await;

    assert_pid_exits(
        restarted.pid.unwrap(),
        "shutdown_all on unresponsive process",
    )
    .await;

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
    let err = warm1
        .await
        .expect("join warm1")
        .expect_err("startup interrupted");
    assert!(
        matches!(&err, LspError::Io(e) if e.kind() == std::io::ErrorKind::Interrupted),
        "{err}"
    );
    assert!(err.to_string().contains("startup cancelled"), "{err}");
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
    let err = warm2
        .await
        .expect("join warm2")
        .expect_err("startup interrupted");
    assert!(
        matches!(&err, LspError::Io(e) if e.kind() == std::io::ErrorKind::Interrupted),
        "{err}"
    );
    assert!(err.to_string().contains("startup cancelled"), "{err}");
    let snap2 = mgr2.status_snapshot(std::slice::from_ref(&root));
    assert!(
        snap2.servers.iter().all(|s| s.pid.is_none()
            && s.state != LspServerState::Ready
            && s.state != LspServerState::Starting),
        "unexpected live/starting state after shutdown_all: {snap2:?}"
    );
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

#[tokio::test]
async fn pull_empty_merges_fresh_push_flycheck_and_parses_related_information() {
    let root = temp_dir("pull-push-related");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    let main_rs = src_dir.join("main.rs");
    let helper_rs = src_dir.join("helper.rs");
    let dup_rs = src_dir.join("dup.rs");
    fs::write(&main_rs, "let 🦀 = 1;\nlet r = &data;\ndata.push(1);\n").expect("write main.rs");
    fs::write(&helper_rs, "pub fn 中(x: &str) {}\n").expect("write helper.rs");
    fs::write(&dup_rs, "fn dup() {}\n").expect("write dup.rs");

    let cap_log = root.join("init_caps.txt");
    let script = root.join("pull_push_related_lsp.mjs");
    let helper_uri = agyrs_core::paths::path_to_file_uri(
        &agyrs_core::paths::canonicalize_best_effort(&helper_rs),
    )
    .expect("helper uri");
    let script_body = format!(
        r#"
import fs from "node:fs";
const CAP_LOG = {cap_log_json};
const HELPER_URI = {helper_uri_json};
let buffer = Buffer.alloc(0);
function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}
function lowerDriveUri(u) {{
  return u.replace(/^file:\/\/\/([A-Z]):\//, (_, d) => `file:///${{d.toLowerCase()}}:/`);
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
      const relCap = Boolean(msg.params?.capabilities?.textDocument?.publishDiagnostics?.relatedInformation);
      fs.writeFileSync(CAP_LOG, String(relCap), "utf8");
      send({{
        jsonrpc: "2.0",
        id: msg.id,
        result: {{
          capabilities: {{
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            diagnosticProvider: {{ interFileDependencies: false, workspaceDiagnostics: false }},
          }},
        }},
      }});
    }} else if (msg.method === "textDocument/didOpen") {{
      const td = msg.params.textDocument;
      const pushUri = lowerDriveUri(td.uri);
      if (td.uri.endsWith("/main.rs")) {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{
            uri: pushUri,
            version: td.version,
            diagnostics: [
              {{
                range: {{ start: {{ line: 2, character: 0 }}, end: {{ line: 2, character: 4 }} }},
                severity: 1,
                code: "E0502",
                source: "rustc",
                message: "cannot borrow `data` as mutable\nmutable borrow occurs here",
                relatedInformation: [
                  {{
                    location: {{ uri: "invalid://ignored", range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 1 }} }} }},
                    message: "bad uri"
                  }},
                  {{
                    location: {{ uri: pushUri, range: {{ start: {{ line: 0, character: 6 }}, end: {{ line: 0, character: 7 }} }} }},
                    message: "   "
                  }},
                  {{
                    location: {{ uri: pushUri, range: {{ start: {{ line: 0, character: 6 }}, end: {{ line: 0, character: 7 }} }} }},
                    message: "immutable borrow occurs here"
                  }},
                  {{
                    location: {{ uri: lowerDriveUri(HELPER_URI), range: {{ start: {{ line: 0, character: 8 }}, end: {{ line: 0, character: 9 }} }} }},
                    message: "helper borrow signature here"
                  }}
                ]
              }},
              {{
                range: {{ start: {{ line: 1, character: 0 }}, end: {{ line: 1, character: 3 }} }},
                severity: 2,
                code: "clippy::needless_return",
                source: "clippy",
                message: "unneeded `return` statement"
              }}
            ]
          }}
        }});
      }} else if (td.uri.endsWith("/dup.rs")) {{
        send({{
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {{
            uri: pushUri,
            version: td.version,
            diagnostics: [
              {{
                range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 2 }} }},
                severity: 1,
                code: "E0502",
                source: "rustc",
                message: "duplicate borrow error",
                relatedInformation: [
                  {{
                    location: {{ uri: pushUri, range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 2 }} }} }},
                    message: "rich note from push"
                  }}
                ]
              }}
            ]
          }}
        }});
      }}
    }} else if (msg.method === "textDocument/diagnostic") {{
      const uri = msg.params.textDocument.uri;
      if (uri.endsWith("/dup.rs")) {{
        send({{
          jsonrpc: "2.0",
          id: msg.id,
          result: {{
            kind: "full",
            items: [
              {{
                range: {{ start: {{ line: 0, character: 0 }}, end: {{ line: 0, character: 2 }} }},
                severity: 1,
                code: "E0502",
                message: "duplicate  borrow\nerror"
              }}
            ]
          }}
        }});
      }} else {{
        send({{ jsonrpc: "2.0", id: msg.id, result: {{ kind: "full", items: [] }} }});
      }}
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        cap_log_json =
            serde_json::to_string(&cap_log.to_string_lossy().into_owned()).expect("json"),
        helper_uri_json = serde_json::to_string(&helper_uri).expect("json"),
    );
    fs::write(&script, script_body).expect("write script");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::Rust, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);

    let (_, diags) = mgr
        .diagnostics_for_file(&main_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("pull+push merged diagnostics");
    assert_eq!(
        fs::read_to_string(&cap_log).unwrap_or_default(),
        "true",
        "initialize must advertise publishDiagnostics.relatedInformation = true"
    );
    assert_eq!(
        diags.len(),
        2,
        "expected merged rustc + clippy diagnostics: {diags:?}"
    );
    assert_eq!(diags[0].severity, LspDiagnosticSeverity::Error);
    assert_eq!(diags[0].code.as_deref(), Some("E0502"));
    assert_eq!(diags[0].source.as_deref(), Some("rustc"));
    let expected_related = vec![
        LspDiagnosticRelated {
            path: agyrs_core::paths::canonicalize_best_effort(&main_rs),
            line: 1,
            column: 9,
            message: "immutable borrow occurs here".to_string(),
        },
        LspDiagnosticRelated {
            path: agyrs_core::paths::canonicalize_best_effort(&helper_rs),
            line: 1,
            column: 11,
            message: "helper borrow signature here".to_string(),
        },
    ];
    assert_eq!(diags[0].related, expected_related);
    assert_eq!(diags[1].severity, LspDiagnosticSeverity::Warning);
    assert_eq!(diags[1].code.as_deref(), Some("clippy::needless_return"));

    let (_, dup_diags) = mgr
        .diagnostics_for_file(&dup_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("pull+push dedup diagnostics");
    assert_eq!(
        dup_diags.len(),
        1,
        "overlapping pull+push must dedup: {dup_diags:?}"
    );
    assert_eq!(dup_diags[0].source.as_deref(), Some("rustc"));
    assert_eq!(dup_diags[0].related.len(), 1);
    assert_eq!(dup_diags[0].related[0].message, "rich note from push");

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pull_diagnostics_rejects_stale_versioned_and_unversioned_push_diagnostics() {
    let root = temp_dir("pull-stale-guard");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"stale\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    let ver_rs = src_dir.join("versioned.rs");
    let unver_rs = src_dir.join("unversioned.rs");
    fs::write(&ver_rs, "fn broken_v1() {}\n").expect("write versioned v1");
    fs::write(&unver_rs, "fn broken_v1() {}\n").expect("write unversioned v1");

    let script = root.join("stale_pull_push_lsp.mjs");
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
          },
        },
      });
    } else if (msg.method === "textDocument/didOpen") {
      const td = msg.params.textDocument;
      const isUnver = td.uri.endsWith("/unversioned.rs");
      send({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {
          uri: td.uri,
          version: isUnver ? undefined : td.version,
          diagnostics: [{
            range: { start: { line: 0, character: 0 }, end: { line: 0, character: 2 } },
            severity: 1,
            code: isUnver ? "STALE_UNVER" : "STALE_V1",
            source: "rustc",
            message: "v1 push error"
          }]
        }
      });
    } else if (msg.method === "textDocument/didChange") {
      const td = msg.params.textDocument;
      const text = msg.params.contentChanges[0].text;
      // Only push fresh unversioned diagnostics on explicit FRESH_V3 marker; stay silent otherwise.
      if (td.uri.endsWith("/unversioned.rs") && text.includes("FRESH_V3")) {
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {
            uri: td.uri,
            diagnostics: [{
              range: { start: { line: 0, character: 0 }, end: { line: 0, character: 2 } },
              severity: 1,
              code: "FRESH_V3",
              source: "rustc",
              message: "fresh v3 unversioned error"
            }]
          }
        });
      }
    } else if (msg.method === "textDocument/diagnostic") {
      send({ jsonrpc: "2.0", id: msg.id, result: { kind: "full", items: [] } });
    } else if (msg.method === "shutdown") {
      send({ jsonrpc: "2.0", id: msg.id, result: null });
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
"#,
    )
    .expect("write script");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::Rust, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);

    // 1. Versioned push: v1 present, v2 must NOT inherit stale v1 push.
    let (_, v1) = mgr
        .diagnostics_for_file(&ver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("versioned v1");
    assert_eq!(v1.len(), 1);
    assert_eq!(v1[0].code.as_deref(), Some("STALE_V1"));

    fs::write(&ver_rs, "fn fixed_v2() {}\n").expect("write versioned v2");
    let (_, v2) = mgr
        .diagnostics_for_file(&ver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("versioned v2");
    assert!(
        v2.is_empty(),
        "stale v1 versioned push must never poison v2 pull: {v2:?}"
    );

    // 2. Unversioned push: v1 present, v2 silent must NOT inherit stale v1 push.
    let (_, u1) = mgr
        .diagnostics_for_file(&unver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("unversioned v1");
    assert_eq!(u1.len(), 1);
    assert_eq!(u1[0].code.as_deref(), Some("STALE_UNVER"));

    fs::write(&unver_rs, "fn fixed_v2() {}\n").expect("write unversioned v2");
    let (_, u2) = mgr
        .diagnostics_for_file(&unver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("unversioned v2");
    assert!(
        u2.is_empty(),
        "stale unversioned push must never poison v2 pull: {u2:?}"
    );

    // 3. Fresh unversioned push on v3 is merged; then notify_paths_changed to v4 must not keep v3.
    fs::write(&unver_rs, "fn FRESH_V3() {}\n").expect("write unversioned v3");
    let (_, u3) = mgr
        .diagnostics_for_file(&unver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("unversioned v3");
    assert_eq!(u3.len(), 1);
    assert_eq!(u3[0].code.as_deref(), Some("FRESH_V3"));

    fs::write(&unver_rs, "fn fixed_v4() {}\n").expect("write unversioned v4");
    mgr.notify_paths_changed(std::slice::from_ref(&unver_rs))
        .await;
    let (_, u4) = mgr
        .diagnostics_for_file(&unver_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("unversioned v4");
    assert!(
        u4.is_empty(),
        "stale unversioned push after notify_paths_changed must never poison v4 pull: {u4:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn diagnostics_for_files_batches_sync_without_quadratic_resync_and_preserves_order() {
    let root = temp_dir("batch-no-quadratic");
    fs::write(root.join("tsconfig.json"), "{}").expect("write tsconfig");
    let other_ts = root.join("other.ts");
    let f1 = root.join("f1.ts");
    let f2 = root.join("f2.ts");
    let f3 = root.join("f3.ts");
    let f4 = root.join("f4.ts");
    let notes_txt = root.join("notes.txt");
    fs::write(&other_ts, "const other = 1;\n").expect("write other");
    fs::write(&f1, "const a = ERR_1;\n").expect("write f1");
    fs::write(&f2, "const b = ERR_2;\n").expect("write f2");
    fs::write(&f3, "const c = ERR_3;\n").expect("write f3");
    fs::write(&f4, "const d = ERR_4;\n").expect("write f4");
    fs::write(&notes_txt, "plain text\n").expect("write notes");

    let log_file = root.join("events.log");
    let script = root.join("batch_log_lsp.mjs");
    let script_body = format!(
        r#"
import fs from "node:fs";
const LOG_FILE = {log_file_json};
const docs = new Map();
let buffer = Buffer.alloc(0);
function log(line) {{
  fs.appendFileSync(LOG_FILE, line + "\n", "utf8");
}}
function leaf(uri) {{
  const idx = uri.lastIndexOf("/");
  return idx >= 0 ? uri.slice(idx + 1) : uri;
}}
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
      send({{
        jsonrpc: "2.0",
        id: msg.id,
        result: {{
          capabilities: {{
            positionEncoding: "utf-16",
            textDocumentSync: 1,
            diagnosticProvider: {{ interFileDependencies: false, workspaceDiagnostics: false }},
          }},
        }},
      }});
    }} else if (msg.method === "textDocument/didOpen") {{
      const td = msg.params.textDocument;
      docs.set(td.uri, td.text);
      log(`didOpen:${{leaf(td.uri)}}`);
    }} else if (msg.method === "textDocument/didChange") {{
      const td = msg.params.textDocument;
      docs.set(td.uri, msg.params.contentChanges[0].text);
      log(`didChange:${{leaf(td.uri)}}`);
    }} else if (msg.method === "textDocument/diagnostic") {{
      const uri = msg.params.textDocument.uri;
      const text = docs.get(uri) || "";
      const match = /ERR_\d+/.exec(text);
      const items = match ? [{{
        range: {{ start: {{ line: 0, character: match.index }}, end: {{ line: 0, character: match.index + match[0].length }} }},
        severity: 1,
        code: match[0],
        source: "mock-ts",
        message: `found ${{match[0]}}`,
      }}] : [];
      send({{ jsonrpc: "2.0", id: msg.id, result: {{ kind: "full", items }} }});
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        log_file_json =
            serde_json::to_string(&log_file.to_string_lossy().into_owned()).expect("json"),
    );
    fs::write(&script, script_body).expect("write script");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);

    // Pre-open other.ts, then modify it on disk before calling diagnostics_for_files.
    let (_, init_other) = mgr
        .diagnostics_for_file(&other_ts, &root, Some(Duration::from_secs(5)))
        .await
        .expect("pre-open other.ts");
    assert!(init_other.is_empty());
    fs::write(&other_ts, "const other = 2;\n").expect("modify other.ts");

    let targets = [
        (f3.as_path(), root.as_path()),
        (notes_txt.as_path(), root.as_path()),
        (f1.as_path(), root.as_path()),
        (f4.as_path(), root.as_path()),
        (f2.as_path(), root.as_path()),
    ];
    let batch = mgr
        .diagnostics_for_files(&targets, Duration::from_secs(5), Duration::from_secs(15))
        .await;
    assert_eq!(batch.len(), 5);
    assert_eq!(
        batch[0].as_ref().expect("f3").1[0].code.as_deref(),
        Some("ERR_3")
    );
    assert!(matches!(batch[1], Err(LspError::UnsupportedLanguage(_))));
    assert_eq!(
        batch[2].as_ref().expect("f1").1[0].code.as_deref(),
        Some("ERR_1")
    );
    assert_eq!(
        batch[3].as_ref().expect("f4").1[0].code.as_deref(),
        Some("ERR_4")
    );
    assert_eq!(
        batch[4].as_ref().expect("f2").1[0].code.as_deref(),
        Some("ERR_2")
    );

    let events: Vec<String> = fs::read_to_string(&log_file)
        .expect("read events.log")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    let other_changes: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| (e == "didChange:other.ts").then_some(i))
        .collect();
    assert_eq!(
        other_changes.len(),
        1,
        "other.ts must be resynced once per batch, not once per file: {events:?}"
    );
    for name in ["f1.ts", "f2.ts", "f3.ts", "f4.ts"] {
        let opens = events
            .iter()
            .filter(|e| e.as_str() == format!("didOpen:{name}"))
            .count();
        let changes = events
            .iter()
            .filter(|e| e.as_str() == format!("didChange:{name}"))
            .count();
        assert_eq!(
            opens, 1,
            "expected exactly 1 didOpen for {name}: {events:?}"
        );
        assert_eq!(changes, 0, "expected 0 didChange for {name}: {events:?}");
    }
    let first_batch_open = events
        .iter()
        .position(|e| e == "didOpen:f3.ts")
        .expect("didOpen:f3.ts");
    assert!(
        other_changes[0] < first_batch_open,
        "non-batch open doc resync must run once before opening batch files: {events:?}"
    );

    // Second batch after modifying other.ts again: still only 1 additional didChange for other.ts.
    fs::write(&other_ts, "const other = 3;\n").expect("modify other.ts again");
    let batch2 = mgr
        .diagnostics_for_files(
            &[
                (f3.as_path(), root.as_path()),
                (f1.as_path(), root.as_path()),
                (f4.as_path(), root.as_path()),
                (f2.as_path(), root.as_path()),
            ],
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
        .await;
    assert_eq!(batch2.len(), 4);
    assert_eq!(
        batch2[0].as_ref().expect("f3 again").1[0].code.as_deref(),
        Some("ERR_3")
    );
    let events_after: Vec<String> = fs::read_to_string(&log_file)
        .expect("read events.log after")
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        events_after
            .iter()
            .filter(|e| e.as_str() == "didChange:other.ts")
            .count(),
        2,
        "second batch must trigger only 1 additional didChange for other.ts: {events_after:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pull_push_cross_file_change_discards_stale_push_merges_fresh_and_skips_wait_when_clean() {
    let root = temp_dir("pull-push-cross-file");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"crosspull\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    let stale_a_rs = src_dir.join("stale_a.rs");
    let fresh_a_rs = src_dir.join("fresh_a.rs");
    let clean_a_rs = src_dir.join("clean_a.rs");
    let empty_push_a_rs = src_dir.join("empty_push_a.rs");
    let b_rs = src_dir.join("b.rs");
    fs::write(&stale_a_rs, "pub fn stale_a() {}\n").expect("write stale_a.rs");
    fs::write(&fresh_a_rs, "pub fn fresh_a() {}\n").expect("write fresh_a.rs");
    fs::write(&clean_a_rs, "pub fn clean_a() {}\n").expect("write clean_a.rs");
    fs::write(&empty_push_a_rs, "pub fn empty_push_a() {}\n").expect("write empty_push_a.rs");
    fs::write(&b_rs, "pub fn b() {}\n").expect("write b.rs");

    let script = root.join("pull_push_cross_file_lsp.mjs");
    fs::write(
        &script,
        r#"
import fs from "node:fs";
import { fileURLToPath } from "node:url";

let buffer = Buffer.alloc(0);
let freshUri = null;

function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}

function makeDiag(code, message) {
  return [{
    range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } },
    severity: 1,
    code,
    source: "rustc",
    message,
  }];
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
          },
        },
      });
    } else if (msg.method === "textDocument/didOpen") {
      const td = msg.params.textDocument;
      const lowerUri = td.uri.toLowerCase();
      if (lowerUri.endsWith("/stale_a.rs")) {
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {
            uri: td.uri,
            version: td.version,
            diagnostics: makeDiag("OLD_PUSH_STALE", "stale push error before b.rs fix"),
          },
        });
      } else if (lowerUri.endsWith("/fresh_a.rs")) {
        freshUri = td.uri;
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: {
            uri: td.uri,
            version: td.version,
            diagnostics: makeDiag("OLD_PUSH_FRESH", "stale push error before b.rs refresh"),
          },
        });
      } else if (lowerUri.endsWith("/empty_push_a.rs")) {
        send({
          jsonrpc: "2.0",
          method: "textDocument/publishDiagnostics",
          params: { uri: td.uri, version: td.version, diagnostics: [] },
        });
      }
      // clean_a.rs intentionally receives no publishDiagnostics at all.
    } else if (msg.method === "textDocument/diagnostic") {
      send({ jsonrpc: "2.0", id: msg.id, result: { kind: "full", items: [] } });
    } else if (msg.method === "workspace/didChangeWatchedFiles") {
      for (const ch of msg.params.changes || []) {
        if (String(ch.uri).toLowerCase().endsWith("/b.rs")) {
          const bPath = fileURLToPath(ch.uri);
          const text = fs.existsSync(bPath) ? fs.readFileSync(bPath, "utf8") : "";
          if (text.includes("REFRESH_PUSH") && freshUri) {
            const targetUri = freshUri;
            setTimeout(() => {
              send({
                jsonrpc: "2.0",
                method: "textDocument/publishDiagnostics",
                params: {
                  uri: targetUri,
                  version: 1,
                  diagnostics: makeDiag("NEW_PUSH_AFTER_B", "fresh push error after b.rs change"),
                },
              });
            }, 70);
          }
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
    .expect("write pull_push_cross_file_lsp.mjs");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::Rust, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, ov);

    // Prime all four files before any cross-file mutation.
    let (_, stale_v1) = mgr
        .diagnostics_for_file(&stale_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial stale_a");
    assert_eq!(stale_v1.len(), 1);
    assert_eq!(stale_v1[0].code.as_deref(), Some("OLD_PUSH_STALE"));

    let (_, fresh_v1) = mgr
        .diagnostics_for_file(&fresh_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial fresh_a");
    assert_eq!(fresh_v1.len(), 1);
    assert_eq!(fresh_v1[0].code.as_deref(), Some("OLD_PUSH_FRESH"));

    let (_, clean_v1) = mgr
        .diagnostics_for_file(&clean_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial clean_a");
    assert!(clean_v1.is_empty());

    let (_, empty_push_v1) = mgr
        .diagnostics_for_file(&empty_push_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("initial empty_push_a");
    assert!(empty_push_v1.is_empty());

    // Scenario 1: cross-file change in b.rs without a new push within grace -> discard stale push.
    fs::write(&b_rs, "pub fn b() {} // SILENT_FIX\n").expect("update b.rs silent");
    mgr.notify_paths_changed(std::slice::from_ref(&b_rs)).await;
    let (_, stale_after) = mgr
        .diagnostics_for_file(&stale_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("stale_a after cross-file fix");
    assert!(
        stale_after.is_empty(),
        "stale push must be discarded after grace timeout instead of resurrecting: {stale_after:?}"
    );
    // Repeated query must remain empty (and fast) because stale cache was evicted.
    let repeat_start = std::time::Instant::now();
    let (_, stale_repeat) = mgr
        .diagnostics_for_file(&stale_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("stale_a repeated query");
    let repeat_elapsed = repeat_start.elapsed();
    assert!(stale_repeat.is_empty());
    assert!(
        repeat_elapsed < Duration::from_millis(250),
        "evicted stale cache must not re-wait grace period: {repeat_elapsed:?}"
    );

    // Scenario 2: fresh push arrives within grace window after b.rs change -> merged cleanly.
    fs::write(&b_rs, "pub fn b() {} // REFRESH_PUSH\n").expect("update b.rs refresh");
    mgr.notify_paths_changed(std::slice::from_ref(&b_rs)).await;
    let (_, fresh_after) = mgr
        .diagnostics_for_file(&fresh_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("fresh_a after cross-file refresh");
    assert_eq!(
        fresh_after.len(),
        1,
        "expected fresh push merged after b.rs change: {fresh_after:?}"
    );
    assert_eq!(fresh_after[0].code.as_deref(), Some("NEW_PUSH_AFTER_B"));

    // Scenario 3: clean files (no push cache / empty push cache) must return promptly without
    // blindly waiting CROSS_FILE_GRACE (350ms).
    fs::write(&b_rs, "pub fn b() {} // CLEAN_CHECK\n").expect("update b.rs clean");
    mgr.notify_paths_changed(std::slice::from_ref(&b_rs)).await;
    let clean_start = std::time::Instant::now();
    let (_, clean_after) = mgr
        .diagnostics_for_file(&clean_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("clean_a after cross-file change");
    let (_, empty_push_after) = mgr
        .diagnostics_for_file(&empty_push_a_rs, &root, Some(Duration::from_secs(5)))
        .await
        .expect("empty_push_a after cross-file change");
    let clean_elapsed = clean_start.elapsed();
    assert!(clean_after.is_empty());
    assert!(empty_push_after.is_empty());
    assert!(
        clean_elapsed < Duration::from_millis(250),
        "clean/empty-push files must skip CROSS_FILE_GRACE wait, took {clean_elapsed:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn diagnostics_for_files_runs_multi_language_and_subproject_groups_concurrently() {
    let root = temp_dir("concurrent-groups");
    let log_dir = root.join("timing_logs");
    fs::create_dir_all(&log_dir).expect("mkdir timing_logs");

    let sub_a = root.join("sub_a");
    let sub_b = root.join("sub_b");
    let py_pkg = root.join("py_pkg");
    let rs_pkg = root.join("rs_pkg");
    fs::create_dir_all(&sub_a).expect("mkdir sub_a");
    fs::create_dir_all(&sub_b).expect("mkdir sub_b");
    fs::create_dir_all(&py_pkg).expect("mkdir py_pkg");
    fs::create_dir_all(rs_pkg.join("src")).expect("mkdir rs_pkg/src");

    fs::write(sub_a.join("tsconfig.json"), "{}").expect("write sub_a tsconfig");
    fs::write(sub_b.join("tsconfig.json"), "{}").expect("write sub_b tsconfig");
    fs::write(py_pkg.join("pyproject.toml"), "[project]\nname = \"py\"\n")
        .expect("write pyproject");
    fs::write(
        rs_pkg.join("Cargo.toml"),
        "[package]\nname = \"rsfail\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");

    let sub_a_ts = sub_a.join("a.ts");
    let sub_b_ts = sub_b.join("b.ts");
    let py_app = py_pkg.join("app.py");
    let rs_lib = rs_pkg.join("src").join("lib.rs");
    let notes_txt = root.join("notes.txt");
    fs::write(&sub_a_ts, "const a = ERR_SUB_A;\n").expect("write a.ts");
    fs::write(&sub_b_ts, "const b = ERR_SUB_B;\n").expect("write b.ts");
    fs::write(&py_app, "x = ERR_PY\n").expect("write app.py");
    fs::write(&rs_lib, "pub fn fail() {}\n").expect("write lib.rs");
    fs::write(&notes_txt, "plain notes\n").expect("write notes.txt");

    let delayed_script = root.join("delayed_group_lsp.mjs");
    let delayed_body = format!(
        r#"
import fs from "node:fs";
import path from "node:path";

const LOG_DIR = {log_dir_json};
const docs = new Map();
let buffer = Buffer.alloc(0);
let tag = "unknown";

function send(msg) {{
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${{payload.length}}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}}

function logEvent(kind) {{
  const file = path.join(LOG_DIR, `timing_${{tag}}.log`);
  fs.appendFileSync(file, `${{kind}}:${{Date.now()}}\n`, "utf8");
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
      const rootUri = String(msg.params?.rootUri || "").toLowerCase();
      if (rootUri.endsWith("/sub_a")) tag = "sub_a";
      else if (rootUri.endsWith("/sub_b")) tag = "sub_b";
      else if (rootUri.endsWith("/py_pkg")) tag = "py_pkg";
      const id = msg.id;
      logEvent("init_start");
      setTimeout(() => {{
        logEvent("init_end");
        send({{
          jsonrpc: "2.0",
          id,
          result: {{
            capabilities: {{
              positionEncoding: "utf-16",
              textDocumentSync: 1,
              diagnosticProvider: {{ interFileDependencies: false, workspaceDiagnostics: false }},
            }},
          }},
        }});
      }}, 350);
    }} else if (msg.method === "textDocument/didOpen") {{
      const td = msg.params.textDocument;
      docs.set(td.uri, td.text);
    }} else if (msg.method === "textDocument/didChange") {{
      const td = msg.params.textDocument;
      docs.set(td.uri, msg.params.contentChanges[0].text);
    }} else if (msg.method === "textDocument/diagnostic") {{
      const id = msg.id;
      const uri = msg.params.textDocument.uri;
      const text = docs.get(uri) || "";
      const delayMs = text.includes("SLOW_900") ? 900 : 250;
      logEvent("diag_start");
      setTimeout(() => {{
        logEvent("diag_end");
        const match = /ERR_[A-Z_]+/.exec(text);
        const items = match ? [{{
          range: {{ start: {{ line: 0, character: match.index }}, end: {{ line: 0, character: match.index + match[0].length }} }},
          severity: 1,
          code: match[0],
          source: `mock-${{tag}}`,
          message: `found ${{match[0]}}`,
        }}] : [];
        send({{ jsonrpc: "2.0", id, result: {{ kind: "full", items }} }});
      }}, delayMs);
    }} else if (msg.method === "shutdown") {{
      send({{ jsonrpc: "2.0", id: msg.id, result: null }});
    }} else if (msg.method === "exit") {{
      process.exit(0);
    }}
  }}
}});
"#,
        log_dir_json =
            serde_json::to_string(&log_dir.to_string_lossy().into_owned()).expect("json"),
    );
    fs::write(&delayed_script, delayed_body).expect("write delayed_group_lsp.mjs");

    let fail_script = root.join("fail_group_lsp.mjs");
    fs::write(
        &fail_script,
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
        error: { code: -32000, message: "simulated rust server init failure" },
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
    .expect("write fail_group_lsp.mjs");

    let mut ov = HashMap::new();
    ov.insert(LspLanguage::TypeScript, delayed_script.clone());
    ov.insert(LspLanguage::Python, delayed_script);
    ov.insert(LspLanguage::Rust, fail_script);
    let mgr = LspManager::with_overrides(4, Duration::from_secs(60), false, ov);

    // Phase 1: Cold-start 3 healthy groups (2 TS subprojects + 1 Python project), 1 failing Rust
    // group, and 1 unsupported file in interleaved input order.
    let targets = [
        (sub_b_ts.as_path(), root.as_path()),
        (rs_lib.as_path(), root.as_path()),
        (py_app.as_path(), root.as_path()),
        (notes_txt.as_path(), root.as_path()),
        (sub_a_ts.as_path(), root.as_path()),
    ];
    let cold_start = std::time::Instant::now();
    let batch = mgr
        .diagnostics_for_files(&targets, Duration::from_secs(5), Duration::from_secs(15))
        .await;
    let cold_elapsed = cold_start.elapsed();

    assert_eq!(batch.len(), 5);
    assert_eq!(
        batch[0].as_ref().expect("sub_b_ts").1[0].code.as_deref(),
        Some("ERR_SUB_B")
    );
    assert!(
        matches!(batch[1], Err(LspError::Rpc { code: -32000, .. })),
        "failing Rust group must surface error without breaking healthy groups: {:?}",
        batch[1]
    );
    assert_eq!(
        batch[2].as_ref().expect("py_app").1[0].code.as_deref(),
        Some("ERR_PY")
    );
    assert!(matches!(batch[3], Err(LspError::UnsupportedLanguage(_))));
    assert_eq!(
        batch[4].as_ref().expect("sub_a_ts").1[0].code.as_deref(),
        Some("ERR_SUB_A")
    );
    // Prove concurrency from the mock servers' event timestamps instead of imposing a wall-clock
    // threshold on the host. Process creation and a busy workspace test runner can add seconds to
    // an otherwise concurrent cold start without changing the scheduling behavior under test.
    let mut cold_max_diag_start = 0u128;
    let mut cold_min_diag_end = u128::MAX;
    for tag in ["sub_a", "sub_b", "py_pkg"] {
        let raw = fs::read_to_string(log_dir.join(format!("timing_{tag}.log")))
            .expect("read cold per-group timing log");
        let mut started = None;
        let mut ended = None;
        for line in raw.lines() {
            if let Some(ts) = line.strip_prefix("diag_start:") {
                started = ts.parse::<u128>().ok();
            } else if let Some(ts) = line.strip_prefix("diag_end:") {
                ended = ts.parse::<u128>().ok();
            }
        }
        let start = started.expect("cold diag_start timestamp");
        let end = ended.expect("cold diag_end timestamp");
        cold_max_diag_start = cold_max_diag_start.max(start);
        cold_min_diag_end = cold_min_diag_end.min(end);
    }
    assert!(
        cold_max_diag_start < cold_min_diag_end,
        "cold healthy groups must overlap in flight (max_start={cold_max_diag_start}, min_end={cold_min_diag_end}; elapsed={cold_elapsed:?})"
    );

    // Phase 2: Warm concurrent batch (no process spawn jitter): 3 groups x 250ms = >= 750ms serial.
    for tag in ["sub_a", "sub_b", "py_pkg"] {
        let _ = fs::remove_file(log_dir.join(format!("timing_{tag}.log")));
    }
    let warm_targets = [
        (sub_b_ts.as_path(), root.as_path()),
        (py_app.as_path(), root.as_path()),
        (sub_a_ts.as_path(), root.as_path()),
    ];
    let warm_start = std::time::Instant::now();
    let warm_batch = mgr
        .diagnostics_for_files(
            &warm_targets,
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
        .await;
    let warm_elapsed = warm_start.elapsed();
    assert_eq!(warm_batch.len(), 3);
    assert_eq!(
        warm_batch[0].as_ref().expect("warm sub_b").1[0]
            .code
            .as_deref(),
        Some("ERR_SUB_B")
    );
    assert_eq!(
        warm_batch[1].as_ref().expect("warm py").1[0]
            .code
            .as_deref(),
        Some("ERR_PY")
    );
    assert_eq!(
        warm_batch[2].as_ref().expect("warm sub_a").1[0]
            .code
            .as_deref(),
        Some("ERR_SUB_A")
    );
    assert!(
        warm_elapsed < Duration::from_millis(650),
        "warm 3-group batch must run concurrently (< 650ms vs >= 750ms serial), took {warm_elapsed:?}"
    );

    // Verify true temporal overlap across all 3 warm groups from per-server timestamps.
    let mut max_diag_start = 0u128;
    let mut min_diag_end = u128::MAX;
    for tag in ["sub_a", "sub_b", "py_pkg"] {
        let raw = fs::read_to_string(log_dir.join(format!("timing_{tag}.log")))
            .expect("read per-group timing log");
        let mut started = None;
        let mut ended = None;
        for line in raw.lines() {
            if let Some(ts) = line.strip_prefix("diag_start:") {
                started = ts.parse::<u128>().ok();
            } else if let Some(ts) = line.strip_prefix("diag_end:") {
                ended = ts.parse::<u128>().ok();
            }
        }
        let s = started.expect("diag_start timestamp");
        let e = ended.expect("diag_end timestamp");
        max_diag_start = max_diag_start.max(s);
        min_diag_end = min_diag_end.min(e);
    }
    assert!(
        max_diag_start < min_diag_end,
        "all 3 groups must overlap in flight (max_start={max_diag_start}, min_end={min_diag_end})"
    );

    // Phase 3: Shared overall_deadline isolates a slow group timeout from a fast healthy group.
    fs::write(&py_app, "x = ERR_PY # SLOW_900\n").expect("write slow app.py");
    let budget_start = std::time::Instant::now();
    let budget_batch = mgr
        .diagnostics_for_files(
            &[
                (sub_a_ts.as_path(), root.as_path()),
                (py_app.as_path(), root.as_path()),
            ],
            Duration::from_secs(5),
            Duration::from_millis(550),
        )
        .await;
    let budget_elapsed = budget_start.elapsed();
    assert_eq!(budget_batch.len(), 2);
    assert_eq!(
        budget_batch[0]
            .as_ref()
            .expect("fast sub_a within shared deadline")
            .1[0]
            .code
            .as_deref(),
        Some("ERR_SUB_A")
    );
    assert!(
        matches!(budget_batch[1], Err(LspError::Timeout { .. })),
        "slow py_app must hit shared overall_deadline timeout: {:?}",
        budget_batch[1]
    );
    assert!(
        budget_elapsed < Duration::from_millis(850),
        "shared overall_deadline must bound total wait instead of waiting 900ms, took {budget_elapsed:?}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn call_hierarchy_accepts_vscode_encoded_windows_uri_and_rejects_mismatched_file() {
    let root = temp_dir("hierarchy-vscode-uri");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");

    let app_ts = src_dir.join("app.ts");
    let caller_ts = src_dir.join("caller.ts");
    let helper_ts = src_dir.join("helper.ts");
    let other_ts = src_dir.join("other.ts");
    let app_source = "export function targetFn() { return helperFn(); }\nexport function wrongDecl() { return 0; }\n";
    fs::write(&app_ts, app_source).expect("write app.ts");
    fs::write(
        &caller_ts,
        "import { targetFn } from './app';\nexport function run() { return targetFn(); }\n",
    )
    .expect("write caller.ts");
    fs::write(&helper_ts, "export function helperFn() { return 1; }\n").expect("write helper.ts");
    fs::write(&other_ts, "export function unrelated() {}\n").expect("write other.ts");

    let script = root.join("mock_hierarchy_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);

function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}

function toVscodeUri(uri) {
  return uri.replace(/^file:\/\/\/([A-Za-z]):\//, (_, drive) => `file:///${drive.toLowerCase()}%3A/`);
}

let srvReqId = 9000;
function handleMsg(msg) {
  if (msg.method === "initialize") {
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        capabilities: {
          positionEncoding: "utf-16",
          textDocumentSync: 1,
          callHierarchyProvider: true,
        },
        serverInfo: { name: "mock-hierarchy-lsp", version: "1.0" },
      },
    });
    return;
  }
  if (msg.method === "initialized") {
    send({ jsonrpc: "2.0", id: srvReqId++, method: "window/workDoneProgress/create", params: { token: "idx-1" } });
    send({ jsonrpc: "2.0", method: "$/progress", params: { token: "idx-1", value: { kind: "begin", title: "indexing" } } });
    send({ jsonrpc: "2.0", method: "$/progress", params: { token: "idx-1", value: { kind: "end" } } });
    return;
  }
  if (msg.method === "textDocument/prepareCallHierarchy") {
    const uri = msg.params.textDocument.uri;
    const pos = msg.params.position;
    const baseDirUri = uri.substring(0, uri.lastIndexOf("/"));
    const itemUri = pos.line === 0 ? toVscodeUri(uri) : toVscodeUri(baseDirUri + "/other.ts");
    const range = { start: pos, end: { line: pos.line, character: pos.character + 8 } };
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: [{ name: "targetFn", kind: 12, uri: itemUri, range, selectionRange: range }],
    });
    return;
  }
  if (msg.method === "callHierarchy/incomingCalls") {
    const uri = msg.params.item.uri;
    const baseDirUri = uri.substring(0, uri.lastIndexOf("/"));
    const range = { start: { line: 1, character: 16 }, end: { line: 1, character: 19 } };
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: [{
        from: { name: "run", kind: 12, uri: toVscodeUri(baseDirUri + "/caller.ts"), range, selectionRange: range },
        fromRanges: [range],
      }],
    });
    return;
  }
  if (msg.method === "callHierarchy/outgoingCalls") {
    const uri = msg.params.item.uri;
    const baseDirUri = uri.substring(0, uri.lastIndexOf("/"));
    const range = { start: { line: 0, character: 16 }, end: { line: 0, character: 24 } };
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: [{
        to: { name: "helperFn", kind: 12, uri: toVscodeUri(baseDirUri + "/helper.ts"), range, selectionRange: range },
        fromRanges: [range],
      }],
    });
    return;
  }
  if (msg.method === "shutdown") {
    send({ jsonrpc: "2.0", id: msg.id, result: null });
    return;
  }
  if (msg.method === "exit") {
    process.exit(0);
  }
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  while (true) {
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
  }
});
"#,
    )
    .expect("write mock hierarchy script");

    let mut overrides = HashMap::new();
    overrides.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, overrides);
    let app_rev = agyrs_core::rev::content_rev(app_source);

    let incoming = mgr
        .call_hierarchy_at(
            &app_ts,
            ((0, 16), &app_rev),
            &root,
            true,
            Duration::from_secs(5),
        )
        .await
        .expect("incoming call hierarchy with vscode-uri");
    assert!(!incoming.partial);
    assert_eq!(incoming.targets.len(), 1);
    assert_eq!(
        incoming.targets[0].path,
        agyrs_core::paths::canonicalize_best_effort(&caller_ts)
    );
    assert_eq!(incoming.targets[0].line, 2);
    assert_eq!(incoming.targets[0].column0, 16);

    let outgoing = mgr
        .call_hierarchy_at(
            &app_ts,
            ((0, 16), &app_rev),
            &root,
            false,
            Duration::from_secs(5),
        )
        .await
        .expect("outgoing call hierarchy with vscode-uri");
    assert!(!outgoing.partial);
    assert_eq!(outgoing.targets.len(), 1);
    assert_eq!(
        outgoing.targets[0].path,
        agyrs_core::paths::canonicalize_best_effort(&helper_ts)
    );
    assert_eq!(outgoing.targets[0].line, 1);
    assert_eq!(outgoing.targets[0].column0, 16);

    let mismatch_err = mgr
        .call_hierarchy_at(
            &app_ts,
            ((1, 16), &app_rev),
            &root,
            true,
            Duration::from_secs(5),
        )
        .await
        .expect_err("must reject different declaration file URI");
    assert!(
        mismatch_err.to_string().contains("different declaration"),
        "unexpected error: {mismatch_err}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn code_actions_allows_empty_file_text_edits_and_null_fields_rejecting_resource_ops() {
    let root = temp_dir("code-actions-empty");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::write(root.join("tsconfig.json"), "{}").expect("tsconfig");

    let empty_ts = src_dir.join("empty.ts");
    let bad_ts = src_dir.join("bad.ts");
    fs::write(&empty_ts, "").expect("write empty.ts");
    fs::write(&bad_ts, "export const x = 1;\n").expect("write bad.ts");

    let script = root.join("mock_code_actions_lsp.mjs");
    fs::write(
        &script,
        r#"
let buffer = Buffer.alloc(0);
const docs = new Map();

function send(msg) {
  const payload = Buffer.from(JSON.stringify(msg), "utf8");
  const header = Buffer.from(`Content-Length: ${payload.length}\r\n\r\n`, "utf8");
  process.stdout.write(Buffer.concat([header, payload]));
}

let srvReqId = 9000;
function handleMsg(msg) {
  if (msg.method === "initialize") {
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: {
        capabilities: {
          positionEncoding: "utf-16",
          textDocumentSync: 1,
          diagnosticProvider: { interFileDependencies: false, workspaceDiagnostics: false },
        },
        serverInfo: { name: "mock-code-actions-lsp", version: "1.0" },
      },
    });
    return;
  }
  if (msg.method === "initialized") {
    send({ jsonrpc: "2.0", id: srvReqId++, method: "window/workDoneProgress/create", params: { token: "idx-1" } });
    send({ jsonrpc: "2.0", method: "$/progress", params: { token: "idx-1", value: { kind: "begin", title: "indexing" } } });
    send({ jsonrpc: "2.0", method: "$/progress", params: { token: "idx-1", value: { kind: "end" } } });
    return;
  }
  if (msg.method === "textDocument/didOpen") {
    const td = msg.params.textDocument;
    docs.set(td.uri, { version: td.version, text: td.text });
    return;
  }
  if (msg.method === "textDocument/didChange") {
    const td = msg.params.textDocument;
    docs.set(td.uri, { version: td.version, text: msg.params.contentChanges[0].text });
    return;
  }
  if (msg.method === "textDocument/diagnostic") {
    send({ jsonrpc: "2.0", id: msg.id, result: { kind: "full", items: [] } });
    return;
  }
  if (msg.method === "textDocument/codeAction") {
    const uri = msg.params.textDocument.uri;
    const baseDirUri = uri.substring(0, uri.lastIndexOf("/"));
    const origin = { line: 0, character: 0 };
    if (uri.endsWith("/empty.ts") || uri.endsWith("/stale.ts")) {
      const doc = docs.get(uri);
      const change = { range: { start: origin, end: origin }, newText: "bad" };
      const stale = {
        title: "Stale version",
        kind: "quickfix",
        edit: { documentChanges: [{ textDocument: { uri, version: doc.version + 1 }, edits: [change] }] },
      };
      send({
        jsonrpc: "2.0",
        id: msg.id,
        result: uri.endsWith("/stale.ts") ? [stale] : [
          stale,
          {
            title: "Only touches sibling",
            kind: "quickfix",
            edit: { changes: { [baseDirUri + "/bad.ts"]: [change] } },
          },
          {
            title: "Missing sibling",
            kind: "quickfix",
            edit: { changes: { [uri]: [change], [baseDirUri + "/missing.ts"]: [change] } },
          },
          {
            title: "Non-file URI",
            kind: "quickfix",
            edit: { changes: { "untitled:invalid": [change] } },
          },
          {
            title: "Create sibling file",
            kind: "quickfix",
            edit: {
              changes: null,
              documentChanges: [{ kind: "create", uri: baseDirUri + "/created.ts" }],
            },
          },
          {
            title: "Seed empty file via changes",
            kind: "quickfix",
            edit: {
              changes: {
                [uri]: [{ range: { start: origin, end: origin }, newText: "export const seeded = 1;\n" }],
              },
              documentChanges: null,
            },
          },
          {
            title: "Import into empty file via documentChanges",
            kind: "source.addMissingImports",
            edit: {
              changes: null,
              documentChanges: [{
                textDocument: { uri, version: doc.version },
                edits: [{ range: { start: origin, end: origin }, newText: "import { helper } from './helper';\n" }],
              }],
            },
          },
        ],
      });
      return;
    }
    send({
      jsonrpc: "2.0",
      id: msg.id,
      result: [
        {
          title: "Create forbidden",
          kind: "quickfix",
          edit: { documentChanges: [{ kind: "create", uri: baseDirUri + "/created.ts" }] },
        },
        {
          title: "Delete forbidden",
          kind: "quickfix",
          edit: { documentChanges: [{ kind: "delete", uri }] },
        },
        {
          title: "Rename forbidden",
          kind: "quickfix",
          edit: { documentChanges: [{ kind: "rename", oldUri: uri, newUri: baseDirUri + "/renamed.ts" }] },
        },
      ],
    });
    return;
  }
  if (msg.method === "shutdown") {
    send({ jsonrpc: "2.0", id: msg.id, result: null });
    return;
  }
  if (msg.method === "exit") {
    process.exit(0);
  }
}

process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  while (true) {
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
  }
});
"#,
    )
    .expect("write mock code actions script");

    let mut overrides = HashMap::new();
    overrides.insert(LspLanguage::TypeScript, script);
    let mgr = LspManager::with_overrides(2, Duration::from_secs(60), false, overrides);

    let canon_empty = agyrs_core::paths::canonicalize_best_effort(&empty_ts);
    let empty_rev = agyrs_core::rev::content_rev("");
    let actions = mgr
        .code_actions(
            &empty_ts,
            ((0, 0), &empty_rev),
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("empty file text code actions");
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].title, "Seed empty file via changes");
    assert!(matches!(
        &actions[0].plan.ops[..],
        [LspWorkspaceFileOp::Create {
            path,
            content,
            overwrite: true,
            expected_rev: Some(rev),
        }] if path == &canon_empty && content == "export const seeded = 1;\n" && rev == &empty_rev
    ));
    assert_eq!(
        actions[1].title,
        "Import into empty file via documentChanges"
    );
    assert!(matches!(
        &actions[1].plan.ops[..],
        [LspWorkspaceFileOp::Create {
            path,
            content,
            overwrite: true,
            expected_rev: Some(rev),
        }] if path == &canon_empty
            && content == "import { helper } from './helper';\n"
            && rev == &empty_rev
    ));
    assert!(fs::read(&empty_ts).expect("read empty.ts").is_empty());

    let stale_ts = src_dir.join("stale.ts");
    fs::write(&stale_ts, "").expect("write stale.ts");
    let stale = mgr
        .code_actions(
            &stale_ts,
            ((0, 0), &empty_rev),
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("stale document version must reject the fix");
    assert!(
        matches!(&stale, LspError::Protocol { method, message }
        if method == "textDocument/codeAction" && message.contains("stale.ts")
            && message.contains("document version")),
        "{stale}"
    );
    assert!(!stale.to_string().contains("rename"), "{stale}");

    let bad_rev = agyrs_core::rev::content_rev("export const x = 1;\n");
    let bad_err = mgr
        .code_actions(
            &bad_ts,
            ((0, 0), &bad_rev),
            std::slice::from_ref(&root),
            &root,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("resource-only code actions must be rejected");
    assert!(
        bad_err.to_string().contains("refused"),
        "unexpected error: {bad_err}"
    );

    mgr.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}
