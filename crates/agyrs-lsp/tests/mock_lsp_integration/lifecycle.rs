use super::temp_dir;
use agyrs_lsp::{LspError, LspLanguage, LspManager};
use agyrs_win32::win32::{is_same_process_alive, process_creation_time_100ns};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TS: LspLanguage = LspLanguage::TypeScript;
const TIMEOUT: Duration = Duration::from_secs(5);
const MOCK: &str = r#"
import fs from 'node:fs';
import {spawn} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import {basename} from 'node:path';
const mode = fs.readFileSync('mode', 'utf8');
const record = entry => fs.appendFileSync('events', JSON.stringify(entry)+'\n');
const send = message => {
    const body = JSON.stringify({jsonrpc:'2.0', ...message});
    process.stdout.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
};
const docs = new Map();
const name = uri => basename(fileURLToPath(uri));
let buffer = Buffer.alloc(0);
let flycheck = false;
function sendWhenReleased(reply) {
    fs.writeFileSync('in-flight','');
    const timer = setInterval(() => {
        if (!fs.existsSync('reply')) return;
        clearInterval(timer);
        send(reply);
    }, 10);
}
function handle({id, method, params, result}) {
    if (method === 'initialize') {
        record(['initialize', process.pid, params.initializationOptions, params.capabilities.textDocument.codeAction]);
        if (mode === 'fail') return send({id, error:{code:-32603,message:'startup failed'}});
        if (mode === 'push-refresh' || mode === 'push-refresh-progress') return send({id,result:{capabilities:{textDocumentSync:1}}});
        if (mode === 'slow-start') return setTimeout(() => send({id,result:{capabilities:{}}}), 300);
        if (mode.startsWith('tree-')) {
            // The server's child spawns its own child, both inheriting the stdout pipe.
            const worker = spawn(process.execPath, ['-e', `
                const fs = require('node:fs');
                const child = require('node:child_process').spawn(process.execPath,
                    ['-e', 'setTimeout(() => {}, 30000)'], {windowsHide:true, stdio:['ignore','inherit','ignore']});
                fs.writeFileSync('tree.tmp', JSON.stringify([process.ppid, process.pid, child.pid]));
                fs.renameSync('tree.tmp', 'tree.json');
                setTimeout(() => {}, 30000);
            `], {windowsHide:true, stdio:['ignore','inherit','ignore']});
            worker.unref();
            if (mode === 'tree-cancel') return;
        }
        return send({id, result:{capabilities:{diagnosticProvider:{}, codeActionProvider:{resolveProvider:true}}}});
    }
    if (method === 'initialized') {
        send({id:990,method:'workspace/configuration',params:{items:[{section:'js/ts'}, {section:'typescript'}]}});
        if (mode === 'flycheck') {
            flycheck = true;
            send({method:'$/progress',params:{token:'rust-analyzer/flycheck/0',value:{kind:'begin',title:'cargo check'}}});
        }
    } else if (!method && id === 990) {
        record(['configuration',result]);
    } else if (method === 'textDocument/didOpen' || method === 'textDocument/didChange') {
        const {uri,version,text} = params.textDocument;
        docs.set(uri, version);
        record([method, name(uri), text ?? params.contentChanges[0].text, docs.size]);
        if ((mode === 'push-refresh' || mode === 'push-refresh-progress') && method === 'textDocument/didOpen') {
            send({method:'textDocument/publishDiagnostics',params:{uri,version,diagnostics:[]}});
        }
    } else if (method === 'textDocument/didClose') {
        docs.delete(params.textDocument.uri);
        record([method, name(params.textDocument.uri)]);
    } else if (method === 'workspace/didChangeConfiguration') {
        record(['settings',params.settings]);
        if (mode === 'push-refresh-progress') {
            const range = {start:{line:0,character:0},end:{line:0,character:5}};
            for (const [uri,version] of docs) {
                send({method:'textDocument/publishDiagnostics',
                    params:{uri,version,diagnostics:[{range,severity:1,message:'refreshed after progress'}]}});
            }
        }
    } else if (method === 'workspace/didChangeWatchedFiles') {
        for (const event of params.changes) record(['watch',name(event.uri),event.type]);
        if (mode === 'push-refresh' && params.changes.some(ch => name(ch.uri) === 'tsconfig.json')) {
            // The target's text and version stay unchanged while configuration is reloaded.
            const range = {start:{line:0,character:0},end:{line:0,character:5}};
            for (const [uri,version] of docs) {
                setTimeout(() => send({method:'textDocument/publishDiagnostics',
                    params:{uri,version,diagnostics:[{range,severity:1,message:'reloaded config'}]}}), 700);
            }
        }
        if (mode === 'push-refresh-progress' && params.changes.some(ch => name(ch.uri) === 'helper.py')) {
            setTimeout(() => send({method:'$/progress',params:{token:'pyright/check',value:{kind:'begin',title:'checking'}}}), 400);
            setTimeout(() => send({method:'$/progress',params:{token:'pyright/check',value:{kind:'end'}}}), 1300);
        }
    } else if (method === 'textDocument/references') {
        record(['request',id]);
        if (mode.startsWith('refs-')) {
            if (fs.existsSync('reply')) return send({id,result:[]});
            return sendWhenReleased(mode === 'refs-modified'
                ? {id,error:{code:-32801,message:'content modified'}} : {id,result:[]});
        }
        if (mode === 'tree-crash') process.exit(8);
    } else if (method === 'textDocument/rename') {
        const source = params.textDocument.uri;
        record(['rename', docs.get(source), docs.size]);
        if (!docs.has(source)) return send({id,error:{code:-32602,message:'rename source closed'}});
        const targets = Array.from({length:64}, (_,n) => new URL(`usage${n}.ts`, source).href);
        const documentChanges = [source, ...targets].map(uri => ({
            textDocument:{uri,version:docs.get(uri) ?? null},
            edits:[{range:{start:{line:0,character:6},end:{line:0,character:7}},newText:params.newName}]
        }));
        send({id,result:{documentChanges}});
    } else if (method === '$/cancelRequest') {
        record(['cancel',params.id]);
        send({id:params.id, error:{code:-32800,message:'cancelled'}});
    } else if (method === 'textDocument/diagnostic') {
        if (!docs.has(params.textDocument.uri)) return send({id,error:{code:-32602,message:'closed document'}});
        if (mode === 'pull-race' && !fs.existsSync('reply')) {
            return sendWhenReleased({id,result:{kind:'full',items:[]}});
        }
        if (flycheck) {
            send({method:'$/progress',params:{token:'rust-analyzer/flycheck/0',value:{kind:'end'}}});
            flycheck = false;
        }
        send({id,result:{kind:'full',items:[]}});
    } else if (method === 'textDocument/codeAction') {
        const uri = params.textDocument.uri;
        const action = title => ({title,kind:'quickfix',data:{uri}});
        send({id,result:[action('Resolve text'),action('Command'),action('Changed title'),
            {...action('Disabled'),disabled:{reason:'no'}}, {...action('Refactor'),kind:'refactor'}]});
    } else if (method === 'codeAction/resolve') {
        record(['resolve',params.title]);
        const uri = params.data.uri;
        const start = {line:0,character:0};
        const edit = {changes:{[uri]:[{range:{start,end:start},newText:'// fix\n'}]}};
        if (params.title === 'Command') params.command = {command:'forbidden'};
        if (params.title === 'Changed title') params.title = 'different';
        send({id,result:{...params,edit}});
    } else if (method === 'shutdown' && mode !== 'tree-hang') {
        send({id,result:null});
    } else if (method === 'exit' && mode !== 'tree-hang') {
        process.exit(0);
    }
}
if (mode === 'tree-hang') setTimeout(() => {}, 30000);
process.stdin.on('data', chunk => {
    buffer = Buffer.concat([buffer,chunk]);
    for (;;) {
        const sep = buffer.indexOf('\r\n\r\n');
        if (sep < 0) return;
        const size = Number(/Content-Length:\s*(\d+)/i.exec(buffer.subarray(0,sep).toString())[1]);
        const end = sep + 4 + size;
        if (buffer.length < end) return;
        handle(JSON.parse(buffer.subarray(sep+4,end).toString()));
        buffer = buffer.subarray(end);
    }
});
"#;

fn fixture(mode: &str, language: LspLanguage) -> (PathBuf, LspManager) {
    let root = temp_dir(mode);
    let script = root.join("lifecycle.mjs");
    fs::write(&script, MOCK).expect("write mock language server");
    fs::write(root.join("mode"), mode).expect("write mock mode");
    fs::write(root.join("tsconfig.json"), "{}").expect("create TypeScript project");
    fs::write(root.join("main.ts"), "const x = 1;\n").expect("write source document");
    let manager = LspManager::with_overrides(
        1,
        Duration::from_secs(60),
        false,
        HashMap::from([(language, script)]),
    );
    (root, manager)
}

#[tokio::test]
async fn restarting_a_parent_keeps_the_nested_server_until_workspace_stop() {
    let (root, _) = fixture("nested-restart", TS);
    let nested = root.join("child");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("tsconfig.json"), "{}").unwrap();
    fs::write(nested.join("mode"), "healthy").unwrap();
    let manager = LspManager::with_overrides(
        2,
        Duration::from_secs(60),
        false,
        HashMap::from([(TS, root.join("lifecycle.mjs"))]),
    );
    let parent = manager.warmup(&root, TS).await.unwrap().pid.unwrap();
    let child = manager
        .warmup_at(&nested, &root, TS)
        .await
        .unwrap()
        .pid
        .unwrap();
    let restarted = manager
        .restart_at(&root.join("main.ts"), &root, TS)
        .await
        .unwrap();
    let active = manager.status_snapshot(&[]);
    assert!(manager.stop(&root, TS).await);
    let stopped = manager.status_snapshot(&[]);
    fs::remove_dir_all(&root).unwrap();

    assert_ne!(restarted.pid, Some(parent));
    assert!(
        active
            .servers
            .iter()
            .any(|server| server.pid == Some(child))
    );
    assert!(stopped.servers.iter().all(|server| server.pid.is_none()));
}

fn events(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("events"))
        .expect("read mock event log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse a mock event"))
        .collect()
}

#[tokio::test]
async fn push_refresh_waits_for_delayed_config_reload_on_unchanged_source() {
    let (root, manager) = fixture("push-refresh", TS);
    let file = root.join("main.ts");
    let config = root.join("tsconfig.json");
    let (_, initial) = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .unwrap();
    assert!(initial.is_empty());
    fs::write(&config, r#"{"compilerOptions":{"strict":true}}"#).unwrap();
    manager.notify_paths_changed(&[config]).await;
    let (_, refreshed) = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .unwrap();
    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
    assert_eq!(
        refreshed.len(),
        1,
        "old empty result survived config reload"
    );
    assert_eq!(refreshed[0].message, "reloaded config");
}

#[tokio::test]
async fn push_refresh_cannot_resurrect_old_results_when_the_server_stays_silent() {
    let (root, manager) = fixture("push-refresh", TS);
    let file = root.join("main.ts");
    let dep = root.join("helper.ts");
    fs::write(&dep, "export const x = 1;\n").unwrap();
    let (_, initial) = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .unwrap();
    assert!(initial.is_empty());
    fs::write(&dep, "export const x = 'bad';\n").unwrap();
    manager.notify_paths_changed(&[dep]).await;
    let budget = Duration::from_millis(100);
    let immediate = manager
        .diagnostics_for_file(&file, &root, Some(budget))
        .await;
    tokio::time::sleep(Duration::from_millis(1550)).await;
    let delayed = manager
        .diagnostics_for_files(&[(&file, &root)], budget, TIMEOUT)
        .await;
    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(immediate, Err(LspError::Timeout { .. })),
        "{immediate:?}"
    );
    assert!(
        matches!(&delayed[..], [Err(LspError::Timeout { .. })]),
        "{delayed:?}"
    );
}

#[tokio::test]
async fn push_refresh_coalesces_silent_python_queries_without_changing_document_versions() {
    let (root, manager) = fixture("push-refresh", LspLanguage::Python);
    let file = root.join("main.py");
    let dep = root.join("helper.py");
    fs::write(&file, "from helper import x\n").unwrap();
    fs::write(&dep, "x = 1\n").unwrap();
    manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .unwrap();
    fs::write(&dep, "x = 'bad'\n").unwrap();
    manager.notify_paths_changed(&[dep]).await;
    let query = || manager.diagnostics_for_file(&file, &root, Some(Duration::from_millis(1800)));
    let (first, second) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(query(), query())
    })
    .await
    .expect("retry must fit the original timeout");
    manager.shutdown_all().await;
    let events = events(&root);
    fs::remove_dir_all(root).unwrap();
    for result in [first, second] {
        assert!(
            matches!(result, Err(LspError::Timeout { .. })),
            "{result:?}"
        );
    }
    assert!(
        !events
            .iter()
            .any(|entry| entry[0] == "textDocument/didChange")
    );
    let settings: Vec<_> = events.iter().filter(|e| e[0] == "settings").collect();
    assert_eq!(settings.len(), 1, "{events:?}");
    for section in ["python", "basedpyright"] {
        assert_eq!(
            settings[0][1][section]["analysis"]["diagnosticMode"],
            "openFilesOnly"
        );
    }
}

#[tokio::test]
async fn push_refresh_retries_python_configuration_after_active_progress_settles() {
    let (root, manager) = fixture("push-refresh-progress", LspLanguage::Python);
    let file = root.join("main.py");
    let dep = root.join("helper.py");
    fs::write(&file, "from helper import x\n").unwrap();
    fs::write(&dep, "x = 1\n").unwrap();
    let (_, initial) = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .unwrap();
    assert!(initial.is_empty());
    fs::write(&dep, "x = 'bad'\n").unwrap();
    manager.notify_paths_changed(&[dep]).await;
    let (_, refreshed) = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .expect("python refresh should wait for active progress to settle and retry");
    manager.shutdown_all().await;
    let events = events(&root);
    fs::remove_dir_all(root).unwrap();
    assert_eq!(refreshed.len(), 1, "{refreshed:?}");
    assert_eq!(refreshed[0].message, "refreshed after progress");
    let settings: Vec<_> = events.iter().filter(|e| e[0] == "settings").collect();
    assert_eq!(settings.len(), 1, "{events:?}");
}

#[tokio::test]
async fn pull_only_diagnostics_reject_an_in_flight_dependency_change_without_any_push() {
    let (root, manager) = fixture("pull-race", TS);
    let file = root.join("main.ts");
    let dep = root.join("helper.ts");
    fs::write(&dep, "export const n = 1;\n").unwrap();
    let change = async {
        tokio::time::timeout(TIMEOUT, async {
            while !root.join("in-flight").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the pull request must reach the server");
        fs::write(&dep, "export const n = 'bad';\n").unwrap();
        manager.notify_paths_changed(&[dep]).await;
        fs::write(root.join("reply"), "").unwrap();
    };
    let (stale, ()) = tokio::join!(
        manager.diagnostics_for_file(&file, &root, Some(TIMEOUT)),
        change
    );
    let retry = manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await;
    manager.shutdown_all().await;
    fs::remove_dir_all(root).unwrap();
    assert!(
        matches!(stale, Err(LspError::Protocol { ref message, .. }) if message.contains("changed")),
        "{stale:?}"
    );
    assert!(retry.is_ok(), "{retry:?}");
}

async fn check_replaced_reference_cursor(mode: &str) {
    let (root, manager) = fixture(mode, TS);
    let file = root.join("main.ts");
    let original = fs::read_to_string(&file).expect("read original reference target");
    let revision = agyrs_core::rev::content_rev(&original);
    let change = async {
        tokio::time::timeout(TIMEOUT, async {
            while !root.join("in-flight").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reference request must reach the server");
        fs::write(&file, "const y = 1;\n").expect("replace reference target during request");
        manager
            .notify_paths_changed(std::slice::from_ref(&file))
            .await;
        if mode == "refs-reopen" {
            fs::remove_file(&file).expect("remove target before closing document");
            manager
                .notify_paths_changed(std::slice::from_ref(&file))
                .await;
            fs::write(&file, original).expect("restore original source before reopening document");
            manager
                .diagnostics_for_file(&file, &root, Some(TIMEOUT))
                .await
                .expect("reopen the document through diagnostics");
        }
        fs::write(root.join("reply"), "").expect("release the pending reference request");
    };
    let (result, ()) = tokio::join!(
        manager.references_at_checked(&file, ((0, 6), Some(&revision)), true, &root, Some(TIMEOUT)),
        change
    );
    manager.shutdown_all().await;
    let events = events(&root);
    fs::remove_dir_all(root).expect("remove reference retry fixture");
    let count = |name: &str| events.iter().filter(|event| event[0] == name).count();
    let reopened = usize::from(mode == "refs-reopen");
    assert_eq!(count("textDocument/didChange"), 1, "{events:?}");
    assert_eq!(count("textDocument/didClose"), reopened, "{events:?}");
    assert_eq!(count("textDocument/didOpen"), 1 + reopened, "{events:?}");
    assert_eq!(count("request"), 1, "{events:?}");
    assert!(
        matches!(result, Err(LspError::Protocol { ref message, .. }) if message.contains("changed")),
        "{result:?}"
    );
}

#[tokio::test]
async fn semantic_refs_does_not_retry_changed_position_after_content_modified() {
    check_replaced_reference_cursor("refs-modified").await;
}

#[tokio::test]
async fn semantic_refs_rejects_reopened_document_with_same_version_and_text() {
    check_replaced_reference_cursor("refs-reopen").await;
}

async fn process_tree(root: &Path) -> Vec<(u32, u64)> {
    let file = root.join("tree.json");
    tokio::time::timeout(TIMEOUT, async {
        while !file.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("process tree must be ready");
    let pids: [u32; 3] = serde_json::from_slice(&fs::read(file).expect("read tree.json"))
        .expect("decode three process IDs");
    pids.into_iter()
        .map(|pid| {
            let created = process_creation_time_100ns(pid).expect("process must exist");
            assert!(is_same_process_alive(pid, created));
            (pid, created)
        })
        .collect()
}

async fn assert_tree_exited(tree: &[(u32, u64)]) {
    tokio::time::timeout(TIMEOUT, async {
        while tree
            .iter()
            .any(|&(pid, created)| is_same_process_alive(pid, created))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("LSP or one of its descendants survived tree cleanup");
}

fn assert_tree_already_exited(tree: &[(u32, u64)]) {
    for &(pid, created) in tree {
        assert!(
            !is_same_process_alive(pid, created),
            "pid {pid} still running after shutdown"
        );
    }
}

#[tokio::test]
async fn no_orphans_after_cancelled_initialize() {
    let (root, manager) = fixture("tree-cancel", TS);
    let tree = {
        let start = manager.warmup(&root, TS);
        tokio::pin!(start);
        tokio::select! {
            result = &mut start => panic!("unexpected startup result {result:?}"),
            tree = process_tree(&root) => tree,
        }
    };
    assert_tree_exited(&tree).await;
    manager.shutdown_all().await;
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn no_orphans_after_graceful_stop_forced_stop_or_crash_with_inherited_stdout() {
    for mode in ["tree-stop", "tree-hang", "tree-crash"] {
        let (root, manager) = fixture(mode, TS);
        let status = manager
            .warmup(&root, TS)
            .await
            .expect("start server and descendant tree");
        let tree = process_tree(&root).await;
        assert_eq!(status.pid, Some(tree[0].0));
        if mode == "tree-crash" {
            let result = manager
                .references_at(&root.join("main.ts"), (0, 6), false, &root, Some(TIMEOUT))
                .await;
            assert!(
                matches!(result, Err(LspError::Protocol { .. })),
                "{result:?}"
            );
            let error = manager
                .warmup(&root, TS)
                .await
                .expect_err("crashed server must enter backoff");
            assert!(error.to_string().contains("restart backoff"), "{error}");
        } else {
            assert!(manager.stop(&root, TS).await);
            assert_tree_already_exited(&tree);
        }
        assert_tree_exited(&tree).await;
        manager.shutdown_all().await;
        fs::remove_dir_all(root).expect("remove lifecycle test workspace");
    }
}

#[tokio::test]
async fn shutdown_waits_for_the_tree_of_a_dropped_in_flight_start() {
    let (root, manager) = fixture("tree-cancel", TS);
    let tree = {
        let start = manager.warmup(&root, TS);
        tokio::pin!(start);
        tokio::select! {
            result = &mut start => panic!("unexpected startup result {result:?}"),
            tree = process_tree(&root) => tree,
        }
    };
    tokio::time::timeout(TIMEOUT, manager.shutdown_all())
        .await
        .expect("shutdown must reap the dropped startup within the deadline");
    assert_tree_already_exited(&tree);
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn caller_deadline_allows_immediate_retry_but_an_initialize_error_trips_backoff() {
    let (root, manager) = fixture("slow-start", TS);
    let file = root.join("main.ts");
    let result = manager
        .diagnostics_for_files_with_status(&[(&file, &root)], TIMEOUT, Duration::from_millis(100))
        .await
        .remove(0);
    assert!(
        matches!(result, Err(LspError::Timeout { ref method, .. }) if method.contains("caller budget")),
        "{result:?}"
    );
    manager
        .warmup(&root, TS)
        .await
        .expect("a short caller budget must not open the circuit");
    assert!(manager.stop(&root, TS).await);

    fs::write(root.join("mode"), "fail").expect("switch mock to initialization failure");
    let failed = manager
        .diagnostics_for_files_with_status(&[(&file, &root)], TIMEOUT, TIMEOUT)
        .await
        .remove(0);
    assert!(
        matches!(failed, Err(LspError::Rpc { code: -32603, .. })),
        "{failed:?}"
    );
    let retry = manager
        .warmup(&root, TS)
        .await
        .expect_err("failed initialization must enter backoff");
    assert!(retry.to_string().contains("restart backoff"), "{retry}");
    manager.shutdown_all().await;
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn rename_keeps_the_original_source_version_open_across_sixty_four_other_files() {
    let (root, manager) = fixture("rename-lru", TS);
    let source = root.join("main.ts");
    manager
        .diagnostics_for_file(&source, &root, Some(TIMEOUT))
        .await
        .expect("open rename source at version one");
    fs::write(&source, "const x = 22;\n").expect("change rename source to version two");
    for n in 0..64 {
        fs::write(root.join(format!("usage{n}.ts")), "const x = 0;\n")
            .expect("write rename target");
    }
    let plan = manager
        .prepare_and_rename(
            &source,
            (0, 6),
            "renamed",
            std::slice::from_ref(&root),
            &root,
            Some(TIMEOUT),
        )
        .await
        .expect("plan rename across the LRU boundary");
    assert_eq!(plan.total_edits, 65);
    manager.shutdown_all().await;
    let events = events(&root);
    let renames: Vec<_> = events.iter().filter(|e| e[0] == "rename").collect();
    assert_eq!(renames.len(), 2);
    assert!(renames.iter().all(|e| e[1] == 2), "{renames:?}");
    assert_eq!(renames[1][2], 64);
    assert!(
        !events
            .iter()
            .any(|e| e[0] == "textDocument/didClose" && e[1] == "main.ts")
    );
    assert!(
        events
            .iter()
            .any(|e| e[0] == "textDocument/didClose" && e[1] != "main.ts")
    );
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn a_failed_start_is_single_flight_and_explicit_restart_clears_backoff() {
    let (root, manager) = fixture("fail", TS);
    let (first, second) = tokio::join!(manager.warmup(&root, TS), manager.warmup(&root, TS));
    let errors = [
        first.expect_err("first concurrent startup must fail"),
        second.expect_err("second concurrent startup must fail"),
    ];
    assert!(
        errors
            .iter()
            .any(|error| error.to_string().contains("restart backoff"))
    );
    assert_eq!(events(&root).len(), 1);
    fs::write(root.join("mode"), "healthy").expect("switch to healthy server");
    manager
        .restart(&root, TS)
        .await
        .expect("restart after initialization failure");
    manager.shutdown_all().await;
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn timeout_and_caller_cancellation_send_matching_ids_without_poisoning_the_session() {
    let (root, manager) = fixture("cancel", TS);
    let file = root.join("main.ts");
    manager
        .warmup(&root, TS)
        .await
        .expect("warm up cancellation peer");
    let short = Duration::from_millis(250);
    let result = manager
        .references_at(&file, (0, 6), false, &root, Some(short))
        .await;
    assert!(matches!(result, Err(LspError::Timeout { .. })));
    assert!(
        tokio::time::timeout(
            short,
            manager.references_at(&file, (0, 6), false, &root, Some(TIMEOUT))
        )
        .await
        .is_err()
    );
    manager
        .diagnostics_for_file(&file, &root, Some(TIMEOUT))
        .await
        .expect("query diagnostics after cancellation");
    manager.shutdown_all().await;
    let events = events(&root);
    let ids = |tag: &str| {
        events
            .iter()
            .filter(|e| e[0] == tag)
            .map(|e| e[1].as_u64().expect("numeric request ID"))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("request").len(), 2);
    assert_eq!(ids("request"), ids("cancel"));
    assert_eq!(events[0][2]["disableAutomaticTypingAcquisition"], true);
    let config = events
        .iter()
        .find(|e| e[0] == "configuration")
        .expect("mock received configuration reply");
    assert_eq!(
        config[1][0]["tsserver"]["automaticTypeAcquisition"]["enabled"],
        false
    );
    assert_eq!(config[1][1]["disableAutomaticTypeAcquisition"], true);
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn resolve_applies_existing_text_only_validation_and_preserves_data() {
    let (root, manager) = fixture("resolve", TS);
    let source = root.join("main.ts");
    let text = fs::read_to_string(&source).expect("read original source");
    let rev = agyrs_core::rev::content_rev(&text);
    let actions = manager
        .code_actions(
            &source,
            ((0, 6), &rev),
            std::slice::from_ref(&root),
            &root,
            Some(TIMEOUT),
        )
        .await
        .expect("resolve a text action");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].title, "Resolve text");
    assert_eq!(actions[0].plan.total_edits, 1);
    assert_eq!(
        fs::read_to_string(source).expect("read source after preview"),
        text
    );
    manager.shutdown_all().await;
    let events = events(&root);
    assert_eq!(events[0][3]["dataSupport"], true);
    assert_eq!(events[0][3]["resolveSupport"]["properties"][0], "edit");
    assert_eq!(events.iter().filter(|e| e[0] == "resolve").count(), 3);
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn diagnostic_batches_over_capacity_close_lru_and_keep_hot_documents() {
    let (root, manager) = fixture("lru", TS);
    let files: Vec<_> = (0..67)
        .map(|n| {
            let file = root.join(format!("file{n}.ts"));
            fs::write(&file, "const a = 0;\n").expect("create LRU test document");
            file
        })
        .collect();
    let targets: Vec<_> = files[..65]
        .iter()
        .map(|file| (file.as_path(), root.as_path()))
        .collect();
    let results = manager
        .diagnostics_for_files(&targets, TIMEOUT, Duration::from_secs(20))
        .await;
    assert_eq!(results.len(), 65);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    for index in [1, 65, 66] {
        manager
            .diagnostics_for_file(&files[index], &root, Some(TIMEOUT))
            .await
            .expect("query recently opened document");
    }
    let status = manager
        .warmup(&root, TS)
        .await
        .expect("inspect server after LRU churn");
    assert_eq!(status.open_documents, 64);
    manager.shutdown_all().await;
    let events = events(&root);
    let closed: Vec<_> = events
        .iter()
        .filter(|e| e[0] == "textDocument/didClose")
        .map(|e| e[1].as_str().expect("closed document name"))
        .collect();
    assert_eq!(closed, ["file0.ts", "file2.ts", "file3.ts"]);
    assert!(
        events
            .iter()
            .all(|e| e[3].as_u64().is_none_or(|count| count <= 64))
    );
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn unchanged_metadata_does_not_mask_replacement_or_force_an_extra_did_change() {
    let (root, manager) = fixture("stamp", TS);
    let path = root.join("main.ts");
    let original = fs::metadata(&path).expect("stat original file");
    for _ in 0..2 {
        manager
            .diagnostics_for_file(&path, &root, Some(TIMEOUT))
            .await
            .expect("synchronize unchanged document");
    }
    let replacement = root.join("replacement.ts");
    fs::write(&replacement, "const x = 2;\n").expect("write replacement document");
    fs::File::options()
        .write(true)
        .open(&replacement)
        .expect("open replacement for timestamp change")
        .set_modified(
            original
                .modified()
                .expect("read original modification time"),
        )
        .expect("preserve modification time");
    fs::rename(replacement, &path).expect("replace original file");
    let current = fs::metadata(&path).expect("stat replacement file");
    assert_eq!(original.len(), current.len());
    assert_eq!(
        original.modified().expect("original modification time"),
        current.modified().expect("replacement modification time")
    );
    manager
        .diagnostics_for_file(&path, &root, Some(TIMEOUT))
        .await
        .expect("synchronize replacement");
    manager.shutdown_all().await;
    let events = events(&root);
    let changes: Vec<_> = events
        .iter()
        .filter(|event| event[0] == "textDocument/didChange")
        .collect();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0][2], "const x = 2;\n");
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn watched_file_events_cover_create_change_delete_and_recreate() {
    let (root, manager) = fixture("watched", TS);
    let old = root.join("main.ts");
    manager
        .diagnostics_for_file(&old, &root, Some(TIMEOUT))
        .await
        .expect("open existing document before watched-file notifications");
    let new = root.join("new.ts");
    fs::write(&new, "export {};").expect("create watched file");
    manager.notify_paths_changed(&[old, new.clone()]).await;
    let paths = std::slice::from_ref(&new);
    manager.notify_paths_changed(paths).await;
    fs::remove_file(&new).expect("delete watched file");
    manager.notify_paths_changed(paths).await;
    fs::write(&new, "export {};").expect("recreate watched file");
    manager.notify_paths_changed(paths).await;
    manager.shutdown_all().await;
    let types: Vec<_> = events(&root)
        .iter()
        .filter(|e| e[0] == "watch")
        .map(|e| e[2].as_u64().expect("numeric file change type"))
        .collect();
    assert_eq!(types, [2, 1, 2, 3, 1]);
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}

#[tokio::test]
async fn rust_diagnostics_distinguish_cold_flycheck_from_completed_empty_results() {
    let (root, manager) = fixture("flycheck", LspLanguage::Rust);
    let file = root.join("lib.rs");
    fs::write(&file, "fn main() {}\n").expect("write Rust source");
    for pending in [true, false] {
        let mut results = manager
            .diagnostics_for_files_with_status(&[(&file, &root)], TIMEOUT, TIMEOUT)
            .await;
        let report = results.remove(0).expect("query Rust diagnostics");
        assert!(report.diagnostics.is_empty());
        assert_eq!(report.flycheck_pending, pending);
    }
    manager.shutdown_all().await;
    fs::remove_dir_all(root).expect("remove lifecycle test workspace");
}
