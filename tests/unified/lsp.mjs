import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  executable, options, call, text, until, pidAlive,
} from './support.mjs'

test('lazy LSP proxy CLI diagnostics/semantic-refs and atomic rename_symbol + checkpoint rollback work end-to-end', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-lsp-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-lsp-state-'))
  const mcpClient = new NativeStdioMcpClient({ name: 'lsp-e2e', version: '1' })
  t.after(async () => {
    try { await mcpClient.close() } finally {
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
  })
  mkdirSync(join(dir, 'src'), { recursive: true })
  const fileA = join(dir, 'src', 'a.ts')
  const fileB = join(dir, 'src', 'b.ts')
  writeFileSync(join(dir, 'tsconfig.json'), '{}')
  writeFileSync(fileA, 'export function oldSym(): number {\n  return 1;\n}\n')
  writeFileSync(fileB, 'import { oldSym } from "./a";\nexport const v = oldSym();\n')

  const mockLsp = writeMockServer(state)
  const lspEnv = buildIsolatedEnv(state, { AGYRS_LSP_TS_BIN: mockLsp, AGYRS_NO_IPC: '1' })
  await checkLocalClient(dir, mcpClient, fileA, fileB, lspEnv)
})

function writeMockServer(state, events) {
  const mockLsp = join(state, 'mock-ts-lsp.mjs')
  writeFileSync(mockLsp, [
    'import fs from "node:fs";',
    'import path from "node:path";',
    'import { fileURLToPath, pathToFileURL } from "node:url";',
    'let buf = Buffer.alloc(0);',
    'const docs = new Map();',
    'let previewSeen = false;',
    'const send = (msg) => {',
    '  const p = Buffer.from(JSON.stringify(msg), "utf8");',
    '  process.stdout.write(Buffer.concat([Buffer.from(`Content-Length: ${p.length}\\r\\n\\r\\n`), p]));',
    '};',
    'const uriToFs = (u) => fileURLToPath(u);',
    'const handle = (m) => {',
    ...(events ? [
      '  const log = line => fs.appendFileSync(' + JSON.stringify(events) + ', line + "\\n");',
      '  log(process.pid + " " + m.method);',
      '  if (m.method === "initialize") log("parent " + process.ppid);',
      '  if (m.method === "workspace/didChangeWatchedFiles") {',
      '    log("watched " + JSON.stringify(m.params.changes));',
      '    for (const change of m.params.changes.filter(c => c.uri.endsWith("/dep.ts"))) {',
      '      const broken = fs.readFileSync(uriToFs(change.uri), "utf8").includes("broken");',
      '      const range = { start: { line: 0, character: 0 }, end: { line: 0, character: 6 } };',
      '      const diagnostics = broken ? [{ range, severity: 1, message: "dependency mismatch" }] : [];',
      '      for (const uri of docs.keys()) send({ jsonrpc: "2.0", method: "textDocument/publishDiagnostics", params: { uri, diagnostics } });',
      '    }',
      '  }',
    ] : []),
    '  if (JSON.stringify(m.params || {}).includes("virtualOnly")) previewSeen = true;',
    '  if (previewSeen) process.exit(71);',
    '  if (m.method === "initialize") {',
    '    send({ jsonrpc: "2.0", id: m.id, result: { capabilities: { positionEncoding: "utf-16", textDocumentSync: 1, referencesProvider: true, renameProvider: { prepareProvider: true } } } });',
    '  } else if (m.method === "textDocument/didOpen") {',
    '    docs.set(m.params.textDocument.uri, m.params.textDocument.text);',
    '    send({ jsonrpc: "2.0", method: "textDocument/publishDiagnostics", params: { uri: m.params.textDocument.uri, diagnostics: [{ range: { start: { line: 0, character: 0 }, end: { line: 0, character: 6 } }, severity: 2, code: "TS001", source: "mock-ts", message: "mock warn" }] } });',
    '  } else if (m.method === "textDocument/references") {',
    '    const curUri = m.params.textDocument.uri;',
    '    const curDir = path.dirname(uriToFs(curUri));',
    '    const bUri = pathToFileURL(path.join(curDir, "b.ts")).href;',
    '    send({ jsonrpc: "2.0", id: m.id, result: [{ uri: curUri, range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } } }, { uri: bUri, range: { start: { line: 1, character: 17 }, end: { line: 1, character: 23 } } }] });',
    '  } else if (m.method === "textDocument/prepareRename") {',
    '    send({ jsonrpc: "2.0", id: m.id, result: { range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } }, placeholder: "oldSym" } });',
    '  } else if (m.method === "textDocument/rename") {',
    '    const curUri = m.params.textDocument.uri;',
    '    const curDir = path.dirname(uriToFs(curUri));',
    '    const bUri = pathToFileURL(path.join(curDir, "b.ts")).href;',
    '    const newName = m.params.newName;',
    '    if (newName === "raceSource") fs.writeFileSync(uriToFs(curUri), docs.get(curUri).replace("oldSym", "newVar"));',
    '    if (newName === "raceSibling") fs.writeFileSync(uriToFs(bUri), fs.readFileSync(uriToFs(bUri), "utf8").replaceAll("oldSym", "newVar"));',
    '    send({ jsonrpc: "2.0", id: m.id, result: { changes: {',
    '      [curUri]: [{ range: { start: { line: 0, character: 16 }, end: { line: 0, character: 22 } }, newText: newName }],',
    '      [bUri]: [{ range: { start: { line: 0, character: 9 }, end: { line: 0, character: 15 } }, newText: newName }, { range: { start: { line: 1, character: 17 }, end: { line: 1, character: 23 } }, newText: newName }]',
    '    } } });',
    '  } else if (m.method === "shutdown") {',
    '    send({ jsonrpc: "2.0", id: m.id, result: null });',
    '  } else if (m.method === "exit") { process.exit(0); }',
    '};',
    'process.stdin.on("data", (chunk) => {',
    '  buf = Buffer.concat([buf, chunk]);',
    '  for (;;) {',
    '    const sep = buf.indexOf("\\r\\n\\r\\n");',
    '    if (sep === -1) break;',
    '    const m = /Content-Length:\\s*(\\d+)/i.exec(buf.slice(0, sep).toString("utf8"));',
    '    if (!m) break;',
    '    const len = Number(m[1]);',
    '    if (buf.length < sep + 4 + len) break;',
    '    const body = buf.slice(sep + 4, sep + 4 + len).toString("utf8");',
    '    buf = buf.slice(sep + 4 + len);',
    '    handle(JSON.parse(body));',
    '  }',
    '});',
  ].join('\n'))
  return mockLsp
}

async function checkLocalClient(dir, mcpClient, fileA, fileB, lspEnv) {
  const lspCli = spawnSync(executable, ['lsp', '--cwd', dir], {
    cwd: dir, env: lspEnv, encoding: 'utf8', windowsHide: true, timeout: 10_000,
  })
  assert.equal(lspCli.status, 0, lspCli.stderr)
  assert.match(lspCli.stdout, /LSP proxy:.*servers=/)

  const diagCli = spawnSync(executable, ['diagnostics', 'src/a.ts', '--cwd', dir], {
    cwd: dir, env: lspEnv, encoding: 'utf8', windowsHide: true, timeout: 15_000,
  })
  assert.equal(diagCli.status, 0, diagCli.stderr)
  assert.match(diagCli.stdout, /TS001/)

  const refsCli = spawnSync(executable, ['semantic-refs', 'src/a.ts', '--line', '1', '--character', '16', '--cwd', dir], {
    cwd: dir, env: lspEnv, encoding: 'utf8', windowsHide: true, timeout: 15_000,
  })
  assert.equal(refsCli.status, 0, refsCli.stderr)
  assert.match(refsCli.stdout, /src\/b\.ts:2:18/)

  await mcpClient.connect({
    command: executable,
    args: ['mcp', '--workspace', dir],
    cwd: dir,
    env: lspEnv,
  })
  const rejectUnsafePreview = async () => {
    const previous = readFileSync(fileA)
    const modified = statSync(fileA).mtimeMs
    const result = await call(mcpClient, 'apply_edits', {
      cwd: dir, dry_run: true, lsp_check: true,
      edits: [{ path: 'src/a.ts', target: 'oldSym', replacement: 'virtualOnly' }],
    })
    assert.equal(result.isError, true, text(result))
    assert.match(text(result), /lsp_check.*no isolated in-memory LSP session/)
    assert.deepEqual(readFileSync(fileA), previous)
    assert.equal(statSync(fileA).mtimeMs, modified)
  }
  await rejectUnsafePreview()
  const renamed = await call(mcpClient, 'rename_symbol', {
    cwd: dir, path: 'src/a.ts', line: 1, character: 16, new_name: 'newSym',
  })
  assert.equal(Boolean(renamed.isError), false, text(renamed))
  assert.match(readFileSync(fileA, 'utf8'), /export function newSym/)
  assert.match(readFileSync(fileB, 'utf8'), /import \{ newSym \} from "\.\/a";\nexport const v = newSym\(\);/)

  const rolledBack = await call(mcpClient, 'checkpoint', {
    cwd: dir, action: 'rollback', target: 'last',
  })
  assert.equal(Boolean(rolledBack.isError), false, text(rolledBack))
  assert.match(readFileSync(fileA, 'utf8'), /export function oldSym/)
  assert.match(readFileSync(fileB, 'utf8'), /import \{ oldSym \} from "\.\/a";\nexport const v = oldSym\(\);/)
  const originalA = readFileSync(fileA, 'utf8')
  const originalB = readFileSync(fileB, 'utf8')
  await rejectUnsafePreview()
  for (const newName of ['raceSource', 'raceSibling']) {
    const rejected = await call(mcpClient, 'rename_symbol', {
      cwd: dir, path: 'src/a.ts', line: 1, character: 16, new_name: newName, strict_rev: true,
    })
    assert.equal(rejected.isError, true, newName + ": " + text(rejected))
    assert.match(text(rejected), /changed during rename/)
    assert.equal(readFileSync(fileA, 'utf8'), newName === 'raceSource' ? originalA.replace('oldSym', 'newVar') : originalA)
    assert.equal(readFileSync(fileB, 'utf8'), newName === 'raceSibling' ? originalB.replaceAll('oldSym', 'newVar') : originalB)
    writeFileSync(fileA, originalA)
    writeFileSync(fileB, originalB)
  }
}

function ipcEnv(state, profile, instance, overrides) {
  return buildIsolatedEnv(join(state, instance), {
    LOCALAPPDATA: state, AGYRS_HOST_PROFILE: profile, AGYRS_NO_IPC: '0',
    AGYRS_IPC_DIR: join(state, profile === 'codex' ? 'agyrs-codex' : 'agyrs', 'ipc'),
    ...overrides,
  })
}

function forwardIpc(state, profile, cwd, session, args) {
  const result = spawnSync(executable, [...args, '--session-id', session], {
    cwd, env: ipcEnv(state, profile, 'cli'), input: '', encoding: 'utf8', windowsHide: true, timeout: 10_000,
  })
  assert.ifError(result.error)
  assert.equal(result.status, 0, result.stderr || result.stdout)
}

function watchedChanges(events) {
  return readFileSync(events, 'utf8').split('\n').filter(line => line.startsWith('watched '))
    .flatMap(line => JSON.parse(line.slice(8)))
}

async function watchEditFixture(t, profile = 'antigravity', prepare) {
  const state = realpathSync.native(mkdtempSync(join(tmpdir(), 'agyrs-watch-edits-')))
  const dir = join(state, 'workspace')
  const src = join(dir, 'src')
  const clients = []
  t.after(async () => {
    try { await Promise.all(clients.map(client => client.close())) } finally {
      rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
  })
  mkdirSync(src, { recursive: true })
  writeFileSync(join(dir, 'tsconfig.json'), '{}')
  writeFileSync(join(src, 'a.ts'), 'export const n = 1;\n')
  prepare?.(src)
  async function watch(root, path) {
    const client = new NativeStdioMcpClient({ name: profile, version: '1' })
    clients.push(client)
    const instance = 'peer-' + clients.length
    const data = join(state, instance)
    mkdirSync(data)
    const events = join(data, 'events.txt')
    const env = ipcEnv(state, profile, instance, {
      AGYRS_WORKSPACE_BROKER: '0', AGYRS_LSP_DISABLE: '0', AGYRS_LSP_TS_BIN: writeMockServer(data, events),
    })
    await client.connect({ command: executable, args: ['mcp', '--ipc', '--workspace', root], cwd: root, env })
    const warm = await call(client, 'inspect', { cwd: root, warmup: true, path })
    assert.match(text(warm), /Ready/)
    return { client, events, changes: () => watchedChanges(events) }
  }
  return { state, dir, src, watch, ...await watch(dir, 'src/a.ts') }
}

for (const profile of ['codex', 'antigravity']) {
  test(profile + ' notifies a second resident session before its next query', options, async t => {
    const { dir, watch, changes, client } = await watchEditFixture(t, profile)
    const writer = await watch(dir, 'src/a.ts')
    // Establish a document on both sides. An unopened file has no known
    // history, and atomic replacement can give it a new creation time.
    for (const reader of [client, writer.client]) {
      assert.match(text(await call(reader, 'analyze', {
        cwd: dir, action: 'diagnostics', paths: ['src/a.ts'],
      })), /TS001/)
    }
    const edit = await call(writer.client, 'apply_edits', {
      cwd: dir, session_id: 'second-session', edits: [{ path: 'src/a.ts', target: 'n = 1', replacement: 'n = 2' }],
    })
    assert.equal(Boolean(edit.isError), false, text(edit))
    await until(() => changes().length && writer.changes().length, 5000, 'missing same-host IPC invalidation')
    for (const [reader, read] of [[client, changes], [writer.client, writer.changes]]) {
      assert.match(text(await call(reader, 'inspect', { cwd: dir, warmup: true, path: 'src/a.ts' })), /Ready/)
      assert.deepEqual(read().map(c => [c.uri.split('/').at(-1), c.type]), [['a.ts', 2]])
    }
  })
}

test('external writes to an unopened dependency refresh warm diagnostics in both directions', options, async t => {
  const { dir, src, client, changes } = await watchEditFixture(t, 'antigravity', src => {
    mkdirSync(join(src, 'vendor'))
    writeFileSync(join(src, 'vendor', 'dep.ts'), 'export const dep = 1;\n')
    writeFileSync(join(src, 'a.ts'), 'import { dep } from "./vendor/dep";\nexport const n: number = dep;\n')
  })
  const dependency = join(src, 'vendor', 'dep.ts')
  const diagnostics = async () => {
    const result = await call(client, 'analyze', { cwd: dir, action: 'diagnostics', paths: ['src/a.ts'], severity: 'error' })
    assert.match(text(result), /\[semantic\]/)
    return text(result)
  }
  assert.doesNotMatch(await diagnostics(), /dependency mismatch/)
  const before = changes().length
  writeFileSync(dependency, 'export const dep = "broken";\n')
  assert.match(await diagnostics(), /dependency mismatch/)
  writeFileSync(dependency, 'export const dep = 1;\n')
  assert.doesNotMatch(await diagnostics(), /dependency mismatch/)
  assert.deepEqual(changes().slice(before).map(c => c.uri.split('/').at(-1)), ['dep.ts', 'dep.ts'])
})

test('a moved dependency directory with a dot in its name invalidates the whole server', options, async t => {
  const { dir, src, client, events } = await watchEditFixture(t, 'codex', src => {
    mkdirSync(join(src, 'deps.v1'))
    writeFileSync(join(src, 'deps.v1', 'dep.ts'), 'export const dep = 1;\n')
    writeFileSync(join(src, 'a.ts'), 'import { dep } from "./deps.v1/dep";\n')
    writeFileSync(join(src, 'other.txt'), 'unrelated')
  })
  const refresh = async (before, after, starts) => {
    renameSync(join(src, before), join(src, after))
    const result = await call(client, 'inspect', { cwd: dir, path: 'src/a.ts', warmup: true })
    assert.match(text(result), /Ready/)
    assert.equal(readFileSync(events, 'utf8').split(' initialize\n').length - 1, starts)
  }
  await refresh('other.txt', 'moved.txt', 1)
  await refresh('deps.v1', 'deps.v2', 2)
  await refresh('deps.v2', 'deps.v1', 3)
})

test('local CLI with a nested writable directory invalidates both verified peer roots', options, async t => {
  const { state, dir, src, watch, changes } = await watchEditFixture(t)
  const nested = await watch(src, 'a.ts')
  forwardIpc(state, 'codex', dir, 'nested-write', [
    'apply', '--writable-dir', src, '--path', 'src/a.ts', '--target', 'n = 1', '--replacement', 'n = 2',
  ])
  const file = join(src, 'a.ts')
  assert.equal(readFileSync(file, 'utf8'), 'export const n = 2;\n')
  for (const [scope, read] of [['nested', nested.changes], ['parent', changes]]) {
    await until(() => read().length > 0, 5000, 'missing ' + scope + ' peer invalidation')
    assert.deepEqual(read().map(change => fileURLToPath(change.uri).toLowerCase()), [file.toLowerCase()])
  }
})

test('resident MCP with nested and sibling writable directories invalidates peer LSP roots', options, async t => {
  const { state, dir, src, watch, changes } = await watchEditFixture(t)
  const sibling = join(state, 'sibling')
  const siblingFile = join(sibling, 'b.ts')
  mkdirSync(sibling, { recursive: true })
  writeFileSync(join(sibling, 'tsconfig.json'), '{}')
  writeFileSync(siblingFile, 'export const b = 1;\n')
  const nested = await watch(src, 'a.ts')
  const peerSibling = await watch(sibling, 'b.ts')

  const writer = new NativeStdioMcpClient({ name: 'codex', version: '1' })
  try {
    await writer.connect({
      command: executable,
      args: ['mcp', '--ipc', '--workspace', dir, '--writable-dir', src, '--writable-dir', sibling],
      cwd: dir,
      env: ipcEnv(state, 'codex', 'writer-writable', { AGYRS_WORKSPACE_BROKER: '0', AGYRS_LSP_DISABLE: '1' }),
    })

    const nestedEdit = await call(writer, 'apply_edits', {
      cwd: dir, edits: [{ path: 'src/a.ts', target: 'n = 1', replacement: 'n = 2' }],
    })
    assert.equal(Boolean(nestedEdit.isError), false, text(nestedEdit))
    const nestedFile = join(src, 'a.ts')
    for (const [scope, read] of [['nested', nested.changes], ['parent', changes]]) {
      await until(() => read().length > 0, 5000, 'missing ' + scope + ' MCP writable-dir invalidation')
      assert.deepEqual(read().map(change => fileURLToPath(change.uri).toLowerCase()), [nestedFile.toLowerCase()])
    }
    assert.equal(peerSibling.changes().length, 0)

    const siblingEdit = await call(writer, 'apply_edits', {
      cwd: dir, edits: [{ path: siblingFile, target: 'b = 1', replacement: 'b = 2' }],
    })
    assert.equal(Boolean(siblingEdit.isError), false, text(siblingEdit))
    await until(() => peerSibling.changes().length >= 1, 5000, 'missing sibling MCP writable-dir invalidation')
    assert.deepEqual(
      peerSibling.changes().map(change => fileURLToPath(change.uri).toLowerCase()),
      [siblingFile.toLowerCase()],
    )

    const rollback = await call(writer, 'checkpoint', { cwd: dir, action: 'rollback', target: 'last' })
    assert.equal(Boolean(rollback.isError), false, text(rollback))
    assert.equal(readFileSync(siblingFile, 'utf8'), 'export const b = 1;\n')
    await until(() => peerSibling.changes().length >= 2, 5000, 'missing sibling MCP rollback invalidation')
    assert.deepEqual(
      peerSibling.changes().map(change => fileURLToPath(change.uri).toLowerCase()),
      [siblingFile.toLowerCase(), siblingFile.toLowerCase()],
    )
    assert.deepEqual(nested.changes().map(change => fileURLToPath(change.uri).toLowerCase()), [nestedFile.toLowerCase()])
  } finally {
    await writer.close()
  }
})

test('case-only rename and rollback deliver a deletion before the creation in both directions', options, async t => {
  await checkCaseRename(await watchEditFixture(t))
})

async function checkCaseRename({ dir, src, client, changes }) {
  const expected = []
  let from = 'a.ts'
  for (const name of ['apply_edits', 'apply_edits', 'checkpoint', 'checkpoint']) {
    const to = from === 'a.ts' ? 'A.ts' : 'a.ts'
    const args = name === 'apply_edits'
      ? { edits: [{ path: 'src/' + from, rename_to: 'src/' + to }] }
      : { action: 'rollback', target: 'last' }
    const result = await call(client, name, { cwd: dir, ...args })
    assert.equal(Boolean(result.isError), false, text(result))
    assert.deepEqual(readdirSync(src), [to])
    await until(() => changes().length > expected.length, 5000, 'missing rename events')
    expected.push([from, 3], [to, 1])
    assert.deepEqual(changes().map(({ uri, type }) => [uri.split('/').at(-1), type]), expected)
    from = to
  }
}

for (const scope of ['subdirectory', 'sibling']) {
  test('peer receives forwarded ' + scope + ' writes and rollback without a workspace broker', options, async t => {
    const state = realpathSync.native(mkdtempSync(join(tmpdir(), 'agyrs-peer-')))
    const a = join(state, 'a')
    const b = join(state, 'b')
    const src = join(b, 'src')
    const file = join(src, 'a.ts')
    const sibling = scope === 'sibling'
    const cwd = sibling ? a : src
    const writer = new NativeStdioMcpClient({ name: 'codex', version: '1' }, { capabilities: { roots: {} } })
    const peer = new NativeStdioMcpClient({ name: 'antigravity', version: '1' })
    t.after(async () => {
      try { await Promise.all([writer.close(), peer.close()]) } finally {
        rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      }
    })
    mkdirSync(a)
    mkdirSync(src, { recursive: true })
    const source = name => 'export function ' + name + '() {}\n'
    writeFileSync(file, source('firstName'))
    writeFileSync(join(a, 'other.txt'), 'firstName')
    writeFileSync(join(b, 'tsconfig.json'), '{}')
    const events = join(state, 'events.txt')
    const mock = writeMockServer(state, events)
    const roots = sibling ? [a, b] : [b]
    writer.setRequestHandler('roots/list', async () => ({ roots: roots.map(dir => ({ uri: pathToFileURL(dir).href })) }))
    const isolated = { AGYRS_WORKSPACE_BROKER: '0', AGYRS_LSP_DISABLE: '0', AGYRS_LSP_TS_BIN: mock }
    await writer.connect({ command: executable, args: ['mcp', '--ipc'], cwd, env: ipcEnv(state, 'codex', 'writer', isolated) })
    await peer.connect({
      command: executable, args: ['mcp', '--ipc', '--workspace', b], cwd: b,
      env: ipcEnv(state, 'antigravity', 'peer', isolated),
    })
    const path = 'src/a.ts'
    const warm = await call(peer, 'inspect', { cwd: b, warmup: true, path })
    assert.match(text(warm), /Ready/)
    async function checkPeer(symbol) {
      const body = source(symbol)
      assert.equal(readFileSync(file, 'utf8'), body)
      const rev = createHash('sha256').update(body).digest('hex').slice(0, 12)
      const result = await call(peer, 'inspect', { cwd: b, mode: 'static', path, symbol })
      assert.equal(Boolean(result.isError), false, text(result))
      assert.ok(text(result).includes('rev:' + rev) && text(result).includes(body.trim()), text(result))
    }
    await checkPeer('firstName')
    const edits = (sibling ? ['other.txt', file] : ['a.ts']).map(path => ({ path, target: 'firstName', replacement: 'otherName' }))
    const preview = await call(writer, 'apply_edits', { cwd, session_id: 'peer-test', edits, dry_run: true })
    assert.equal(preview.structuredContent?.edits_cached, true, text(preview))
    const watched = () => watchedChanges(events)
    const expected = []
    for (const [args, symbol] of [
      [['apply', '--plan-id', preview.structuredContent.plan_id], 'otherName'],
      [['checkpoint', 'rollback', 'last'], 'firstName'],
    ]) {
      forwardIpc(state, 'codex', cwd, 'peer-test', args)
      if (sibling) assert.equal(readFileSync(join(a, 'other.txt'), 'utf8'), symbol)
      await checkPeer(symbol)
      expected.push(file.toLowerCase())
      await until(() => watched().length >= expected.length, 5000, 'missing ' + scope + ' peer invalidation for ' + args[0])
      assert.deepEqual(watched().map(change => fileURLToPath(change.uri).toLowerCase()), expected)
    }
  })
}

test('workspace broker shares one language server, invalidates writes and exits with its clients', options,
  t => checkBroker(t))

async function checkBroker(t) {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-broker-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-broker-state-'))
  const clients = []
  t.after(async () => {
    try { await Promise.all(clients.map(client => client.close())) } finally {
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
  })
  const events = join(state, 'events.txt')
  const history = () => readFileSync(events, 'utf8')
  writeFileSync(events, '')
  const mock = writeMockServer(state, events)
  writeFileSync(join(dir, 'tsconfig.json'), '{}')
  writeFileSync(join(dir, 'a.ts'), 'export function firstName() { return 1 }\n')
  const nested = join(dir, 'src')
  mkdirSync(nested)
  writeFileSync(join(nested, 'a.ts'), 'export function secondName() { return 1 }\n')
  async function open(profile, extra = {}) {
    const client = new NativeStdioMcpClient({ name: profile, version: '1' })
    clients.push(client)
    await client.connect({
      command: executable,
      args: ['mcp', '--workspace', dir, '--profile', 'code', '--ipc'],
      cwd: dir,
      env: ipcEnv(state, profile, profile + '-' + clients.length, {
         AGYRS_WORKSPACE_BROKER: '1',
        AGYRS_LSP_TS_BIN: mock, AGYRS_LSP_DISABLE: '0', AGYRS_LSP_IDLE_TIMEOUT_SECS: '30', ...extra,
      }),
    })
    return client
  }
  const first = await open('codex')
  const peerProfile = 'antigravity'
  const status = async client => text(await call(client, 'analyze', {
    cwd: dir, action: 'lsp_status', language: 'typescript',
  }))
  const warm = async client => text(await call(client, 'inspect', { cwd: dir, warmup: true, path: 'a.ts' }))
  assert.match(await status(first), /pid=None/)
  assert.equal(history(), '')
  assert.match(await warm(first), /Ready/)
  const startup = history()
  const pid = Number(startup.split(' ')[0])
  const brokerPid = Number(startup.match(/^parent (\d+)$/m)?.[1])
  assert.ok(pid > 0 && pidAlive(pid))
  assert.ok(brokerPid > 0 && pidAlive(brokerPid))
  await checkCaseRename({ dir, src: nested, client: first, changes: () => watchedChanges(events) })
  const peer = await open(peerProfile)
  for (const overrides of [
    { AGYRS_IPC_DIR: join(state, 'private') },
    { AGYRS_IPC_ENDPOINT: 'private' },
    { AGYRS_LSP_IDLE_TIMEOUT_SECS: '5' },
    { AGYRS_LSP_DISABLE: '1' },
  ]) {
    const isolated = await open('codex', overrides)
    assert.match(await status(isolated), /pid=None/)
    await isolated.close()
  }
  // Neither the status probe nor the first write should require prior warmup here.
  assert.ok((await status(peer)).includes('pid=Some(' + pid + ')'))
  // The writer and the peer can both route the same commit to this broker.
  // It must see exactly one delete/create pair, including on rollback.
  const offset = watchedChanges(events).length
  await checkCaseRename({ dir, src: nested, client: first, changes: () => watchedChanges(events).slice(offset) })
  // The other host warmed the declared root. This host has no persistent
  // client there, and the CLI's subdirectory has no broker of its own.
  await checkBrokerIpcWrites(peer, peerProfile, nested, state, history, pid)
  const before = history().length
  const edit = await call(peer, 'apply_edits', {
    cwd: dir, edits: [{ path: 'a.ts', target: 'firstName', replacement: 'secondName' }],
  })
  assert.equal(Boolean(edit.isError), false, text(edit))
  await until(() => history().slice(before).includes(pid + ' workspace/didChangeWatchedFiles'), 5000, 'missing broker invalidation')
  assert.match(await warm(peer), /Ready/)
  assert.equal(history().slice(before).split(pid + ' workspace/didChangeWatchedFiles').length - 1, 1, history().slice(before))
  await first.close()
  assert.match(await warm(peer), /Ready/)
  assert.equal(history().split(' initialize\n').length - 1, 1)
  assert.ok(pidAlive(pid))
  await checkBrokerIpcWrites(peer, peerProfile, dir, state, history, pid)
  await peer.close()
  await until(() => !pidAlive(pid), 5000, 'broker leaked the shared language server')
  // The broker inherits the workspace as its cwd and can outlive its LSP child on Windows.
  await until(() => !pidAlive(brokerPid), 5000, 'workspace broker did not exit after its last client')
}

async function checkBrokerIpcWrites(peer, profile, dir, state, history, pid) {
  // Only this host can resolve the cached plan. A local CLI fallback would mask a miss.
  const session = 'broker-ipc'
  const preview = await call(peer, 'apply_edits', {
    cwd: dir, session_id: session, dry_run: true,
    edits: [{ path: 'a.ts', target: 'secondName', replacement: 'thirdName' }],
  })
  assert.equal(preview.structuredContent?.edits_cached, true, text(preview))
  const notifications = () => history().split(pid + ' workspace/didChangeWatchedFiles\n').length - 1
  for (const [args, name] of [
    [['apply', '--plan-id', preview.structuredContent.plan_id], /thirdName/],
    [['checkpoint', 'rollback', 'last'], /secondName/],
  ]) {
    const before = notifications()
    forwardIpc(state, profile, dir, session, args)
    assert.match(readFileSync(join(dir, 'a.ts'), 'utf8'), name)
    await until(() => notifications() > before, 5000, 'missing IPC broker invalidation for ' + args[0])
  }
}
