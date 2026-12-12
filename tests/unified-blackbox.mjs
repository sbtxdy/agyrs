// Windows integration contracts across code tools, the execution service and the plugin's one MCP connection.
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:net'
import { createInterface } from 'node:readline'
import { createHash } from 'node:crypto'
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import test from 'node:test'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { NativeStdioMcpClient } from './shell-blackbox/client.mjs'
import { buildIsolatedEnv } from './sandbox-env.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const executable = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target/release/agyrs.exe'))
const options = { timeout: 45_000 }
const original = 'original\n'
const edited = 'edited\n'
const FULL_TOOLS_ARG = [
  '--tools',
  'batch_search,apply_edits,quick_outline,read_slices,checkpoint,analyze,rename_symbol,inspect,code_actions,trace,verify_delta,changes,exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill',
]

async function connect(testContext, extraArgs = [], workspaceParent = tmpdir(), envOverrides = {}, clientName = 'unified-cross-engine') {
  const dir = mkdtempSync(join(workspaceParent, 'agyrs-unified-test-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-unified-state-'))
  writeFileSync(join(dir, 'subject.txt'), original)
  const client = new NativeStdioMcpClient({ name: clientName, version: '1' })
  testContext.after(async () => {
    try { await client.close() } finally {
      rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  await client.connect({
    command: executable,
    args: ['mcp', '--workspace', dir, ...extraArgs],
    cwd: dir,
    env: buildIsolatedEnv(state, {
      AGYRS_MAX_INLINE_BYTES: '9800',
      AGYRS_HOST_PROFILE: null,
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
      AGYRS_SHELL_COMPACT_DEFAULT: '0',
      ...envOverrides,
    }),
  })
  return { client, dir, state, pluginData: join(state, 'plugin-data'), audit: join(state, 'agyrs-shell', 'audit.jsonl') }
}

function editRequest(dir, extra = {}) {
  return {
    cwd: dir,
    edits: [{ path: 'subject.txt', hunks: [{ target: 'original', replacement: 'edited' }] }],
    ...extra,
  }
}

function call(client, name, args) {
  return client.callTool({ name, arguments: args })
}

function text(result) {
  return result.content.map(entry => entry.text || '').join('\n')
}

test('host profile aligns advertised and actual code and compact shell budgets', options, async t => {
  for (const [name, limit, eager] of [['codex-mcp-client', 16384, 3], ['Antigravity', 10200, 5], ['other', 9800, 5]]) {
    const { client, dir } = await connect(t, [], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: null, AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: null,
      AGYRS_SHELL_STRUCTURED_CONTENT: '0', AGYRS_SHELL_COMPACT_DEFAULT: '1',
    }, name)
    const { tools } = await client.listTools()
    assert.equal(tools.find(tool => tool.name === 'read_slices').inputSchema.properties.max_chars.maximum, limit)
    assert.equal(tools.filter(tool => tool._meta?.['anthropic/alwaysLoad']).length, eager)
    const lines = 'abcdefghijklmnopqrstuvwxy\n'.repeat(405)
    writeFileSync(join(dir, 'budget.txt'), lines)
    const read = await call(client, 'read_slices', { cwd: dir, slices: [{ path: 'budget.txt' }] })
    assert.equal(read.isError, false, text(read))
    if (name === 'codex-mcp-client') {
      assert.match(read.structuredContent.text, /405:abc/)
      assert.equal(read.structuredContent.complete, true)
      assert.match(text(read), /structuredContent\.text/)
    } else {
      assert.equal(read.structuredContent.text, undefined)
      assert.equal(text(read).includes('405:abc'), false, name)
    }
    assert.ok(Buffer.byteLength(JSON.stringify(read)) <= limit)
    const result = await call(client, 'exec', { cwd: dir, command: "printf '%012000d' 0" })
    const payload = JSON.parse(text(result))
    assert.equal(payload.exit_code, 0, name)
    assert.equal(payload.stdout.length === 12000, limit > 12000, name)
    assert.ok(Buffer.byteLength(text(result)) <= limit)
    if (limit < 12000) assert.ok(payload.read_hint && payload.log_id, name)
  }
})

test('Codex receives code text alongside cursors, trace evidence and edit receipts', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code'], tmpdir(), {
    AGYRS_HOST_PROFILE: 'codex', AGYRS_LSP_DISABLE: '1',
  })
  const path = 'entry.rs'
  writeFileSync(join(dir, path), 'fn start() { mid(); mid(); }\nfn mid() { end(); }\nfn end() {}\n')
  const read = async (name, args) => {
    const result = await call(client, name, { cwd: dir, ...args })
    assert.equal(result.isError, false, text(result))
    assert.equal(result.structuredContent.text, text(result), name)
    return result.structuredContent
  }
  const slices = [{ path }]
  const initial = await read('read_slices', { slices })
  assert.match(initial.text, /fn start\(\)/)
  const since_rev = initial.text.match(/\[rev:([a-f0-9]{12})/)?.[1]
  assert.ok(since_rev)
  assert.match((await read('read_slices', { slices, since_rev })).text, /Unchanged/)
  const first = await read('batch_search', { queries: [{ type: 'ast', language: 'rs', pattern: 'mid()', path, max_results: 1 }] })
  assert.match(first.text, /entry\.rs/)
  assert.equal(first.complete, false)
  const last = await read(first.cursor.tool, first.cursor.arguments)
  assert.equal(last.complete, true)
  assert.notEqual(last.text, first.text)
  const trace = await read('trace', { symbol: 'start', to: 'end' })
  assert.match(trace.text, /-> mid[\s\S]*-> end/)
  assert.equal(typeof trace.complete, 'boolean')
  const denied = await call(client, 'apply_edits', editRequest(dir, { format: true }))
  assert.equal(denied.isError, true)
  assert.equal(denied.structuredContent.write, 'none')
  assert.equal(denied.structuredContent.text, text(denied))
  assert.match(denied.structuredContent.text, /format/i)
})

test('Codex dense pages preserve every line across the wire limit', options, async t => {
  const limit = 4096
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_MAX_INLINE_BYTES: String(limit) }, 'codex')
  const path = 'dense.txt'
  const lines = Array.from({ length: 170 }, (_, index) => `line-${index} 猫🐾 "\\quoted\\"`)
  writeFileSync(join(dir, path), lines.join('\n') + '\n')
  const seen = []
  let args = { slices: [{ path }] }
  for (let page = 0; page < 10; page++) {
    const result = await call(client, 'read_slices', { cwd: dir, ...args })
    assert.equal(result.isError, false, text(result))
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id: page, result })) <= limit)
    const { text: body, cursor, complete } = result.structuredContent
    for (const match of body.matchAll(/^\d+:(.+)$/gmu)) seen.push(match[1])
    if (complete) break
    assert.equal(cursor.tool, 'read_slices')
    assert.match(cursor.arguments.slices[0].expected_rev, /^[a-f0-9]{12}$/)
    args = cursor.arguments
  }
  assert.deepEqual(seen, lines)
})

test('explicit host, budget, eager and code permissions take precedence over client identity', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code', '--eager-tools', 'analyze'], tmpdir(), {
    AGYRS_HOST_PROFILE: 'generic', AGYRS_MAX_INLINE_BYTES: '4096',
  }, 'codex')
  const { tools } = await client.listTools()
  assert.equal(tools.find(tool => tool.name === 'read_slices').inputSchema.properties.max_chars.maximum, 4096)
  assert.deepEqual(tools.filter(tool => tool._meta?.['anthropic/alwaysLoad']).map(tool => tool.name), ['analyze'])
  assert.equal(tools.some(tool => tool.name === 'exec'), false)
  const result = await call(client, 'apply_edits', editRequest(dir, { format: true }))
  assert.equal(result.isError, true)
  assert.equal(result.structuredContent.write, 'none')
  assert.equal(result.structuredContent.text, undefined)
  for (const name of ['apply_edits', 'rename_symbol']) {
    const denied = await call(client, name, { cwd: 'C:relative', verify: 'echo not-run' })
    assert.equal(denied.isError, true)
    assert.equal(denied.structuredContent.write, 'none')
    assert.equal(denied.structuredContent.verify, 'skipped')
  }
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('search and analysis distinguish lexical, static and partial results', options, async t => {
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  writeFileSync(join(dir, 'input.rs'), 'pub fn original() {}\noriginal();\n')
  const search = await call(client, 'batch_search', { cwd: dir, queries: [
    { type: 'text', pattern: 'original', path: 'subject.txt', enclosing: true },
    { type: 'text', pattern: 'original', path: 'input.rs', enclosing_role: 'def', definition_body: true },
    { type: 'text', pattern: 'original', path: 'input.rs', max_results: 1 },
  ] })
  const sections = text(search).split(/^## Query /m).slice(1)
  assert.match(sections[0], /\[lexical\]/)
  assert.doesNotMatch(sections[0], /\[static\]/)
  assert.match(sections[1], /\[static\]/)
  assert.match(sections[2], /\[partial\]/)
  const refs = await call(client, 'analyze', { cwd: dir, action: 'semantic_refs', symbol: 'original', paths: ['.'] })
  assert.match(text(refs), /^\[static\] \[fallback:/)
  assert.doesNotMatch(text(refs), /\[semantic\]/)
})

test('stateless MCP 2026 negotiates host from the first tools/list and keeps it stable', options, () => {
  const frames = ['codex', 'other'].map((name, index) => JSON.stringify({
    jsonrpc: '2.0', id: index + 1, method: 'tools/list', params: { _meta: {
      'io.modelcontextprotocol/protocolVersion': '2026-07-28',
      'io.modelcontextprotocol/clientInfo': { name, version: '1' },
    } },
  }))
  const env = { ...process.env, AGYRS_SESSION_IPC: '0', AGYRS_HOT_RELOAD: '0' }
  delete env.AGYRS_MAX_INLINE_BYTES
  delete env.AGYRS_HOST_PROFILE
  const child = spawnSync(executable, ['mcp', '--tools', 'read_slices'], {
    cwd: root, windowsHide: true, env, input: frames.join('\n') + '\n', encoding: 'utf8', timeout: 15000,
  })
  assert.equal(child.status, 0, child.stderr)
  const replies = child.stdout.trim().split(/\r?\n/).map(line => JSON.parse(line))
  assert.equal(replies.length, 2)
  for (const { result } of replies) assert.equal(result.tools[0].inputSchema.properties.max_chars.maximum, 16384)
})

test('escaped MCP results preserve complete spill paths and continuation notes', options, async t => {
  const { client, dir } = await connect(t)
  const source = Array.from({ length: 400 }, (_, index) =>
    `pub fn spill_item_${index}(input: &str, count: usize) -> &'static str { "C:\\\\src\\\\quoted\\\\file.rs" }\n`,
  ).join('')
  writeFileSync(join(dir, 'dense.rs'), source)
  for (const [name, args, note] of [
    ['read_slices', { slices: [{ path: 'dense.rs' }] }, /\[resume slice:/],
    ['read_slices', { slices: [{ path: 'dense.rs' }], max_chars: 1500 }, /\[resume slice:/],
    ['batch_search', { queries: [{ type: 'text', pattern: 'spill_item_', max_results: 200 }] }, /\[truncated:/],
    ['quick_outline', { paths: ['dense.rs'], signatures: true, max_chars: 9800 }, /omitted|more|truncated/],
  ]) {
    const result = await call(client, name, args)
    const body = text(result)
    assert.equal(Boolean(result.isError), false, body)
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id: 1, result })) <= 9800, name)
    assert.ok([...body].length <= (args.max_chars ?? 9800), name)
    assert.match(body, note)
    const path = body.match(/\[full output spilled \([^)]+\): (.+) — read_slices by line range\]$/u)?.[1]
    assert.ok(path && existsSync(path), `${name}: ${body.slice(-350)}`)
    if (name === 'read_slices') {
      const last = Number(body.match(/truncated at L(\d+)\//)?.[1])
      assert.ok(last > 0 && body.includes(`fn spill_item_${last - 1}(`), body.slice(-450))
    }
  }
  const tiny = await call(client, 'read_slices', { slices: [{ path: 'dense.rs' }], max_chars: 64 })
  assert.ok([...text(tiny)].length <= 64 && (text(tiny).includes('max_chars') || existsSync(text(tiny))), text(tiny))
})

test('shell first call publishes hook policies for all client roots', options, async t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-root-policy-'))
  const roots = ['first', 'second'].map(name => join(state, name))
  for (const dir of roots) mkdirSync(join(dir, 'protected'), { recursive: true })
  const client = new NativeStdioMcpClient({ name: 'roots-policy', version: '1' }, { capabilities: { roots: { listChanged: true } } })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  client.setRequestHandler('roots/list', async () => ({ roots: roots.map(dir => ({ uri: pathToFileURL(dir).href })) }))
  const args = ['mcp', ...roots.flatMap(dir => ['--read-only-dir', join(dir, 'protected')])]
  await client.connect({ command: executable, args, cwd: state, env: buildIsolatedEnv(state) })
  const result = await call(client, 'exec', { command: 'echo ready' })
  assert.equal(Boolean(result.isError), false, text(result))
  const policyDir = join(state, 'plugin-data', 'hook-state')
  const policies = readdirSync(policyDir).filter(name => /^policy-.*\.json$/.test(name))
  assert.equal(policies.length, 2)
  const paths = policies.flatMap(name => JSON.parse(readFileSync(join(policyDir, name), 'utf8')).owners.flatMap(owner => owner.dirs))
  for (const dir of roots) assert.ok(paths.some(path => path.endsWith(join(dir, 'protected'))), JSON.stringify(paths))
})

async function shell(client, name, args) {
  const result = await call(client, name, args)
  assert.equal(Boolean(result.isError), false, text(result))
  return result.structuredContent || JSON.parse(text(result))
}

async function until(check, budget, label) {
  const stop = performance.now() + budget
  for (;;) {
    const found = check()
    if (found) return found
    assert.ok(performance.now() < stop, label)
    await delay(10)
  }
}

function readPids(dir) {
  try { return JSON.parse(readFileSync(join(dir, 'pids.json'), 'utf8')) } catch { return null }
}

function pidAlive(pid) {
  try {
    process.kill(pid, 0)
    return true
  } catch (err) {
    if (err.code === 'ESRCH') return false
    throw err
  }
}

function createTreeFixture(dir) {
  writeFileSync(join(dir, 'tree.cjs'), [
    "const fs = require('node:fs')",
    "const { spawn } = require('node:child_process')",
    "const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 60000)'], { stdio: 'ignore', windowsHide: true })",
    "child.once('spawn', () => fs.writeFileSync('pids.json', JSON.stringify([process.pid, child.pid])))",
    "setInterval(() => {}, 60000)",
  ].join('\n'))
}

test('structural search pages, rewrites atomically and exposes only journal evidence', options, async t => {
  const { client, dir, state } = await connect(t, ['--ipc'], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  const path = 'two.ts'
  const file = join(dir, path)
  const before = Buffer.from('\uFEFFconst 猫 = 1;\r\npair(猫, 猫); pair(2,2); pair(3,4);\r\n', 'utf16le')
  writeFileSync(file, before)
  const checked = async (name, args) => {
    const result = await call(client, name, { cwd: dir, ...args })
    assert.equal(Boolean(result.isError), false, text(result))
    return result
  }
  const query = { type: 'ast', path, language: 'ts', pattern: 'pair($X,$X)', max_results: 1 }
  const first = await checked('batch_search', { queries: [query] })
  const row = JSON.parse(text(first).split('\n').find(line => line.startsWith('{')))
  assert.equal(row.captures.X.text, '猫')
  const second = await checked('batch_search', first.structuredContent.cursor.arguments)
  assert.equal(second.structuredContent.complete, true)
  assert.match(text(second), /"text":"2"/)
  const cli = (args) => spawnSync(executable, [...args, '--cwd', dir], {
    encoding: 'utf8', env: buildIsolatedEnv(state), windowsHide: true, timeout: 10_000,
  })
  const cold = cli(['search', '-t', 'ast', '--language', 'ts', '-p', path, query.pattern, '--no-ipc'])
  assert.equal(cold.status, 0, cold.stderr)
  assert.ok(cold.stdout.includes(row.rev))
  await checked('checkpoint', { action: 'mark', label: 'prior' })
  const ast = { language: query.language, pattern: query.pattern, replacement: 'single($X)' }
  const edits = [{ path, expected_rev: row.rev, ast }, { path: 'subject.txt', target: 'original', replacement: 'edited' }]
  const preview = await checked('apply_edits', { dry_run: true, edits })
  assert.match(text(preview), /single\(猫\)/)
  assert.deepEqual(readFileSync(file), before)
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
  await checked('apply_edits', { edits })
  assert.equal(readFileSync(file, 'utf16le'), '\uFEFFconst 猫 = 1;\r\nsingle(猫); single(2); pair(3,4);\r\n')
  const stale = await call(client, 'apply_edits', { cwd: dir, edits: [edits[0]] })
  assert.equal(stale.isError, true)
  const view = await checked('changes', { target: 'prior' })
  assert.match(text(view), /two\.ts/)
  assert.match(text(view), /unavailable/)
  const forged = await call(client, 'changes', { cwd: dir, target: 'prior', verify_delta: { new: 0 } })
  assert.equal(forged.isError, true)
  const status = cli(['changes', '--target', 'prior'])
  assert.equal(status.status, 0, status.stderr)
  assert.match(status.stdout, /two\.ts/)
  await checked('checkpoint', { action: 'rollback', target: 'last' })
  assert.deepEqual(readFileSync(file), before)
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('a checkpoint restores selected bytes and refuses a later manual edit', options, async t => {
  const { client, dir, state } = await connect(t, ['--ipc'])
  const checked = async (name, args) => {
    const out = await call(client, name, { cwd: dir, ...args })
    assert.equal(Boolean(out.isError), false, text(out))
    return text(out)
  }
  const file = join(dir, 'subject.txt')
  await checked('checkpoint', { action: 'mark', label: 'before', toolSummary:'Mark test fixture' })
  const snippet = await checked('read_slices', { slices: [{ path: 'subject.txt', line: 1 }] })
  const rev = snippet.match(/rev:([0-9a-f]{12})/)?.[1]
  assert.equal(rev, createHash('sha256').update(original).digest('hex').slice(0,12))
  const result = await checked('apply_edits', { edits: [
    { path: 'subject.txt', expected_rev: rev, patch: '@@ -1 +1 @@\n-original\n+edited\n' },
    { path: 'other.txt', create: 'keep\n' }
  ] })
  assert.match(result.split('\n')[0], /\[tx: t\d+\]/)
  assert.match(await checked('checkpoint', { action: 'diff', target: 'before' }), /subject\.txt/)
  const cli = spawnSync(executable, ['checkpoint', 'list', '--cwd', dir], {
    encoding: 'utf8',
    env: buildIsolatedEnv(state),
    timeout: 5000,
  })
  assert.equal(cli.status, 0, cli.stderr)
  assert.match(cli.stdout, /before/)
  const rollback = { action: 'rollback', target: 'before', paths:['subject.txt'] }
  await checked('checkpoint', { ...rollback, dry_run:true })
  assert.equal(readFileSync(file,'utf8'), edited)
  writeFileSync(file, 'manual\r\n')
  const conflict = await call(client, 'checkpoint', { cwd:dir,...rollback })
  assert.equal(conflict.isError,true,text(conflict))
  assert.match(text(conflict), /subject\.txt/)
  assert.equal(readFileSync(file,'utf8'), 'manual\r\n')
  await checked('checkpoint', { ...rollback, force:true })
  assert.equal(readFileSync(file,'utf8'), original)
  assert.equal(readFileSync(join(dir,'other.txt'),'utf8'), 'keep\n')
})

test('resident search follows file name casing through edits and checkpoint rollback', options, async t => {
  // The system temp directory uses a fresh catalog walk on each access. Exercise the watcher here.
  const { client, dir, state } = await connect(t, [], join(root, 'target'))
  mkdirSync(join(dir, '.git'))
  const names = ['widget.ts', 'Widget.ts', 'WIDGET.ts']
  const queries = [
    ...names.map(pattern => ({ type: 'glob', pattern, case_sensitive: true })),
    { type: 'text', pattern: 'widget-content-' },
  ]
  async function checked(session, name, args) {
    const result = await call(session, name, { cwd: dir, ...args })
    assert.equal(Boolean(result.isError), false, text(result))
    return text(result)
  }
  async function compareWithFreshSession(name, content) {
    const warm = await checked(client, 'batch_search', { queries })
    const fresh = new NativeStdioMcpClient({ name: 'cold-search', version: '1' })
    try {
      await fresh.connect({
        command: executable, args: ['mcp', '--workspace', dir], cwd: dir,
        env: buildIsolatedEnv(state),
      })
      assert.equal(warm, await checked(fresh, 'batch_search', { queries }))
    } finally {
      await fresh.close()
    }
    if (name) {
      assert.ok(warm.includes(`\n${name}\n  1: ${content}`), warm)
    }
  }
  await compareWithFreshSession()
  await checked(client, 'apply_edits', { edits: [{ path: names[0], create: 'widget-content-0\n' }] })
  await compareWithFreshSession(names[0], 'widget-content-0')
  await checked(client, 'checkpoint', { action: 'mark', label: 'before-case-renames' })
  for (let i = 1; i < names.length; i++) {
    const before = `widget-content-${i - 1}`
    const after = `widget-content-${i}`
    await checked(client, 'apply_edits', { edits: [{ path: names[i - 1], rename_to: names[i] }] })
    await compareWithFreshSession(names[i], before)
    await checked(client, 'apply_edits', { edits: [{ path: names[i], target: before, replacement: after }] })
    await compareWithFreshSession(names[i], after)
  }
  await checked(client, 'checkpoint', { action: 'rollback', target: 'before-case-renames' })
  await compareWithFreshSession(names[0], 'widget-content-0')
})

test('read then edit preserves mixed line endings and a newer manual edit', options, async t => {
  const { client, dir, state } = await connect(t)
  const path = '双语.txt'
  const file = join(dir, path)
  const encoded = body => Buffer.from('\uFEFF' + body, 'utf16le')
  const initial = '备注\r\n名称=旧\r\n保留中文\n值=旧\r\n尾行'
  writeFileSync(file, encoded(initial))

  const cliRead = spawnSync(executable, ['read', '--no-ipc', path], {
    cwd: dir, encoding: 'utf8', timeout: 5000, windowsHide: true,
    env: buildIsolatedEnv(state),
  })
  assert.equal(cliRead.status, 0, cliRead.stderr)
  const read = await call(client, 'read_slices', { cwd: dir, slices: [{ path }] })
  assert.equal(Boolean(read.isError), false, text(read))
  assert.ok(cliRead.stdout.includes('保留中文'), cliRead.stdout)
  assert.ok(text(read).includes('保留中文'), text(read))
  const rev = createHash('sha256').update(initial.replaceAll('\r\n', '\n')).digest('hex').slice(0, 12)
  assert.ok(cliRead.stdout.includes('rev:' + rev), cliRead.stdout)
  assert.ok(text(read).includes('rev:' + rev), text(read))

  const manual = initial.replace('备注', '手工备注')
  const target = '名称=旧\n保留中文\n值=旧'
  const replacement = '名称=新\n保留中文\n值=新'
  const request = { cwd: dir, edits: [{ path, expected_rev: rev, target, replacement }] }
  const ambiguous = encoded(manual + '\n' + target)
  writeFileSync(file, ambiguous)
  const conflict = await call(client, 'apply_edits', request)
  assert.equal(conflict.isError, true, text(conflict))
  assert.match(text(conflict), /ambiguous/)
  assert.deepEqual(readFileSync(file), ambiguous)

  writeFileSync(file, encoded(manual))
  const applied = await call(client, 'apply_edits', request)
  assert.equal(Boolean(applied.isError), false, text(applied))
  assert.deepEqual(readFileSync(file), encoded('手工备注\r\n名称=新\r\n保留中文\n值=新\r\n尾行'))
})

test('foreground handoff pages both Chinese output streams through the final error', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const stdout = '标准输出😀\n'.repeat(19)
  const stderr = '警告🌱\n'.repeat(11) + '最后一条错误\n'
  writeFileSync(join(dir, 'produce.mjs'), [
    "import { appendFileSync, existsSync } from 'node:fs'",
    "import { setTimeout as delay } from 'node:timers/promises'",
    "appendFileSync('launches.txt', 'once\\n')",
    "while (!existsSync('continue')) await delay(10)",
    'process.stdout.write(' + JSON.stringify(stdout) + ')',
    'process.stderr.write(' + JSON.stringify(stderr) + ')',
    'process.exitCode = 23',
  ].join('\n'))

  const started = await shell(client, 'exec', {
    cwd: dir, command: 'node produce.mjs', foreground_wait_ms: 50, timeout_ms: 10000,
  })
  assert.ok(started.still_running && started.job_id, JSON.stringify(started))
  writeFileSync(join(dir, 'continue'), '')
  const finished = await shell(client, 'job_wait', { job_id: started.job_id, wait_ms: 5000 })
  assert.equal(finished.exit_code, 23)
  for (const [stream, expected] of [['stdout', stdout], ['stderr', stderr]]) {
    const cursorKey = stream === 'stdout' ? 'offset_bytes' : 'stderr_offset_bytes'
    const nextKey = stream === 'stdout' ? 'next_offset' : 'next_stderr_offset'
    const bytes = Buffer.from(expected)
    let cursor = 0
    while (cursor < bytes.length) {
      const page = await shell(client, 'log_read', {
        job_id: started.job_id, stream, [cursorKey]: cursor,
        options: { tail_bytes: 13, strip_ansi: false },
      })
      assert.equal(page.exit_code, 23)
      assert.equal(page[stream + '_bytes'], bytes.length)
      assert.equal(page[stream + '_offset'], cursor)
      const next = page[nextKey]
      assert.ok(next > cursor && next <= bytes.length, JSON.stringify(page))
      assert.deepEqual(Buffer.from(page[stream]), bytes.subarray(cursor, next))
      cursor = next
    }
  }
  assert.equal(readFileSync(join(dir, 'launches.txt'), 'utf8'), 'once\n')
})

test('job_wait returns reusable offsets for every split of a readiness marker', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const marker = 'READY'
  for (const stream of ['stdout', 'stderr']) {
    const cursor = stream === 'stdout' ? 'offset_bytes' : 'stderr_offset_bytes'
    for (let split = 1; split < marker.length; split++) {
      const gate = `continue-${stream}-${split}`
      const prefix = 'service ' + marker.slice(0, split)
      const command = [
        'import pathlib, sys, time',
        `print('${prefix}', file=sys.${stream}, end='', flush=True)`,
        `while not pathlib.Path('${gate}').exists(): time.sleep(0.01)`,
        `print('${marker.slice(split)}', file=sys.${stream}, flush=True)`,
      ].join('\n')
      const started = await shell(client, 'job_start', {
        cwd: dir, shell: 'python', command, timeout_ms: 10000,
        ready: { text: prefix, stream, line_end: false, wait_ms: 5000 },
      })
      assert.equal(started.wait_reason, 'matched')
      const request = { job_id: started.job_id, ready: { text: marker, stream, line_end: false } }
      const timeout = await call(client, 'job_wait', { ...request, wait_ms: 10, include_output: split % 2 === 0 })
      assert.equal(Boolean(timeout.isError), false, text(timeout))
      const partial = JSON.parse(text(timeout))
      assert.equal(partial[cursor], timeout.structuredContent[cursor])
      assert.equal(partial.wait_reason, 'timeout')
      assert.ok(Number.isInteger(partial[cursor]) && partial[cursor] <= 'service '.length, JSON.stringify(partial))
      writeFileSync(join(dir, gate), '')
      const resumed = await shell(client, 'job_wait', { ...request, [cursor]: partial[cursor], wait_ms: 5000 })
      assert.equal(resumed.wait_reason, 'matched')
      assert.equal(resumed.match.text, marker)
    }
  }
})

test('inline rollback guards manual edits when apply runs outside the journal', options, t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-inline-conflict-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-inline-state-'))
  t.after(() => {
    rmSync(dir, { recursive:true, force:true })
    rmSync(state, { recursive:true, force:true })
  })
  writeFileSync(join(dir, 'subject.txt'), original)
  writeFileSync(join(dir, 'manual.cjs'), "require('node:fs').writeFileSync('subject.txt','manual\\n'); process.exitCode=1;\n")
  const result = spawnSync(executable, ['apply','--no-ipc','--json-stdin'], {
    cwd:dir, env: buildIsolatedEnv(state), input:JSON.stringify(editRequest(dir,{verify:'node manual.cjs',rollback_on_verify_fail:true})),encoding:'utf8',timeout:8000
  })
  assert.equal(result.status,1,result.stdout)
  assert.match(result.stderr,/modified after commit/)
  assert.equal(readFileSync(join(dir,'subject.txt'),'utf8'),'manual\n')
})

test('the post-write hook is fail-open without IPC or a usable path', options, t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-hook-failopen-'))
  t.after(() => rmSync(state, { recursive:true, force:true }))
  for (const input of ['{bad','{}',JSON.stringify({cwd:root,toolCall:{args:{Path:'README.md'}}})]) {
    const out = spawnSync(executable,['hook-post-tool'],{
      input,encoding:'utf8',env: buildIsolatedEnv(state, {AGYRS_NO_IPC:'1'}),timeout:2000
    })
    assert.equal(out.status,0,out.stderr)
    assert.equal(out.stderr,'')
    assert.deepEqual(JSON.parse(out.stdout),{})
  }
})

test('post-write invalidation reaches both sessions only after a successful edit', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-hook-windows-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const received = []
  for (const id of [1, 2]) {
    const token = createHash('sha256').update(dir + id).digest('hex').slice(0, 32)
    const endpoint = '\\\\.\\pipe\\agyrs-hook-test-' + token
    const server = createServer(socket => {
      const input = createInterface({ input: socket })
      input.once('line', line => {
        received.push({ id, frame: JSON.parse(line) })
        socket.end('{"ok":true}\n')
      })
    })
    server.listen(endpoint)
    await once(server, 'listening')
    t.after(() => new Promise(resolve => server.close(resolve)))
    writeFileSync(join(dir, 'session-' + id + '.json'), JSON.stringify({
      version: 1, pid: process.pid, endpoint, token, roots: [dir],
    }))
  }
  async function notify(error) {
    const env = buildIsolatedEnv(dir, { AGYRS_IPC_DIR: dir, AGYRS_NO_IPC: '0' })
    const child = spawn(executable, ['hook-post-tool'], { cwd: dir, env, windowsHide: true })
    const finished = once(child, 'close')
    child.stdin.end(JSON.stringify({ cwd: dir, error, toolCall: { args: { Path: 'subject.txt' } } }))
    assert.equal((await finished)[0], 0)
  }
  await notify('write failed')
  assert.deepEqual(received, [])
  await notify(null)
  assert.deepEqual(received.map(({ id }) => id).sort(), [1, 2])
  for (const { frame } of received) {
    assert.equal(frame.op, 'InvalidatePaths')
    assert.deepEqual(frame.paths, ['subject.txt'])
  }
})

test('a failed edit verification exposes all original bytes, one launch and the committed effects', options, async t => {
  const { client, dir, audit } = await connect(t, FULL_TOOLS_ARG)
  const logBytes = 8 * 1024 * 1024 + 37_111
  const rootCause = '\nerror: original build failed on the final record\n'
  writeFileSync(join(dir, 'produce.cjs'), [
    "const fs = require('node:fs')",
    "fs.appendFileSync('launches.txt', 'once\\n')",
    'process.stdout.write(Buffer.alloc(' + logBytes + ', 120))',
    'process.stdout.write(' + JSON.stringify(rootCause) + ')',
    'process.exitCode = 23',
  ].join('\n'))
  createTreeFixture(dir)
  const active = await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  assert.ok(active.job_id, JSON.stringify(active))
  await until(() => readPids(dir), 8000, 'background job did not start')

  const changed = await call(client, 'apply_edits', editRequest(dir, {
    verify: 'node produce.cjs', rollback_on_verify_fail: false, max_verify_chars: 300,
  }))
  assert.equal(Boolean(changed.isError), false, text(changed))
  assert.match(text(changed), /\[effects: applied — edits committed; do NOT re-apply, fix forward\]/)
  assert.ok(Buffer.byteLength(text(changed)) <= 9800)
  const logId = changed.structuredContent?.log_id
  assert.match(logId || '', /^log-/)
  assert.ok(text(changed).includes(logId))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), edited)
  assert.equal(readFileSync(join(dir, 'launches.txt'), 'utf8'), 'once\n')

  const total = logBytes + Buffer.byteLength(rootCause)
  const expected = createHash('sha256').update(Buffer.alloc(logBytes, 120)).update(rootCause).digest('hex')
  const received = createHash('sha256')
  let offset = 0
  let finalPage
  while (offset < total) {
    const page = await shell(client, 'log_read', {
      log_id: logId, stream: 'stdout', offset_bytes: offset,
      options: { tail_bytes: 65_536, strip_ansi: false },
    })
    assert.equal(page.exit_code, 23)
    assert.equal(page.stdout_bytes, total)
    assert.equal(page.stdout_offset, offset)
    assert.ok(page.next_offset > offset && page.next_offset <= total)
    assert.equal(page.remaining, total - page.next_offset)
    assert.equal(page.complete, page.next_offset === total)
    if (page.complete) {
      assert.equal(page.cursor, null)
    } else {
      assert.equal(page.cursor.tool, 'log_read')
      assert.equal(page.cursor.arguments.offset_bytes, page.next_offset)
      assert.equal(page.cursor.arguments.options.strip_ansi, false)
    }
    assert.equal(Buffer.byteLength(page.stdout), page.next_offset - offset)
    received.update(page.stdout)
    offset = page.next_offset
    finalPage = page.stdout
  }
  assert.equal(received.digest('hex'), expected)
  assert.ok(finalPage.endsWith(rootCause))
  const background = await shell(client, 'job_list', { status: 'running' })
  assert.ok(background.jobs.some(job => job.job_id === active.job_id))
  await client.close()
  const records = readFileSync(audit, 'utf8').trim().split(/\r?\n/).map(row => JSON.parse(row))
  const launches = records.filter(row => row.tool === 'apply_edits.verify' && row.phase === 'start')
  assert.equal(launches.length, 1, JSON.stringify(records))
  assert.ok(records.some(row => row.audit_id === launches[0].audit_id && row.phase === 'finish' && row.exit_code === 23))
})

test('a clipped multi-file edit receipt preserves the verification job in both MCP outputs', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const edits = Array.from({ length: 90 }, (_, i) => ({
    path: i + '-' + 'long-name-'.repeat(12) + '.txt', create: 'ok\n',
  }))
  const result = await call(client, 'apply_edits', {
    cwd: dir, edits, verify_shell: 'bash', verify: 'sleep 0.4 && echo verified',
    verify_foreground_wait_ms: 5, verify_timeout_ms: 10000,
  })
  assert.equal(Boolean(result.isError), false, text(result))
  const { effects, verify_status, job_id } = result.structuredContent
  assert.equal(effects, 'applied')
  assert.equal(verify_status, 'running')
  assert.match(job_id, /^job-/)
  assert.ok(text(result).split('\n')[0].includes(job_id), 'text-only host must see the handle on the first line')
  const settled = await shell(client, 'job_wait', { job_id, wait_ms: 5000, verify_compact: false })
  assert.equal(settled.exit_code, 0)
})
for (const reason of ['timeout', 'cancel']) {
  for (const rollback of [true, false]) {
    test(reason + ' kills the verification subtree and respects rollbackOnVerifyFail=' + rollback, options, async t => {
      const { client, dir } = await connect(t)
      createTreeFixture(dir)
      const requestId = client.nextId
      const started = performance.now()
      const timeoutSec = reason === 'timeout' ? 3 : 30
      const request = call(client, 'apply_edits', editRequest(dir, {
        verify: 'node tree.cjs', verify_timeout_ms: timeoutSec * 1000, rollback_on_verify_fail: rollback,
      }))
      const pids = await until(() => readPids(dir), 8000, 'verification process tree did not launch')
      assert.equal(pids.length, 2)
      assert.ok(pids.every(pidAlive), 'both processes must exist before the termination event')
      let stopAt = started + timeoutSec * 1000
      if (reason === 'cancel') {
        stopAt = performance.now()
        await client.notification({ method: 'notifications/cancelled', params: { requestId, reason: 'cancel build' } })
      }
      const dead = until(() => pids.every(pid => !pidAlive(pid)), Math.max(1, stopAt + 2000 - performance.now()), 'tree survived two seconds past ' + reason)
      const [, result] = await Promise.all([dead, request])
      assert.equal(Boolean(result.isError), rollback, text(result))
      assert.match(text(result), rollback ? /\[effects: none\]/ : /\[effects: applied/)
      if (reason === 'timeout') assert.equal(result.structuredContent?.timed_out, true, text(result))
      assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), rollback ? original : edited)
    })
  }
}

test('Windows sharing violation reports the owning descendant, its session job and the original effects', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  writeFileSync(join(dir, 'hold.ps1'), [
    "$ErrorActionPreference = 'Stop'",
    "$f = [IO.File]::Open((Join-Path $PWD 'subject.txt'), [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)",
    "try { [IO.File]::WriteAllText((Join-Path $PWD 'owner.pid'), [string]$PID); Start-Sleep -Seconds 30 } finally { $f.Dispose() }",
  ].join('\r\n'))
  const job = await shell(client, 'job_start', {
    cwd: dir, shell: 'bash',
    command: 'powershell.exe -NoProfile -NonInteractive -File hold.ps1; exit "$?"',
  })
  const owner = await until(() => {
    try { return Number(readFileSync(join(dir, 'owner.pid'), 'utf8')) } catch { return null }
  }, 8000, 'file lock did not open')
  const denied = await call(client, 'apply_edits', editRequest(dir))
  assert.equal(denied.isError, true, text(denied))
  assert.match(text(denied), /\[effects: none\]/)
  const evidence = denied.structuredContent?.file_locks?.find(item => item.pid === owner)
  assert.ok(evidence, text(denied))
  assert.ok(evidence.process_name)
  assert.equal(evidence.job_id, job.job_id)
  assert.ok(text(denied).includes(evidence.process_name) && text(denied).includes(String(owner)) && text(denied).includes(job.job_id))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('EOF reaps the live job subtree within two seconds and a fresh session has no running jobs', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  createTreeFixture(dir)
  const job = await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  const pids = await until(() => readPids(dir), 8000, 'background processes did not start')
  assert.ok(job.job_id && pids.every(pidAlive))
  client.proc.stdin.end()
  await until(() => pids.every(pid => !pidAlive(pid)), 2000, 'job survived MCP EOF')
  await client.exitPromise
  const fresh = await connect(t, FULL_TOOLS_ARG)
  const list = await shell(fresh.client, 'job_list', { status: 'running' })
  assert.equal(list.running_total, 0)
  assert.deepEqual(list.jobs, [])
})

test('CLI exec --verify-compact compacts noisy build logs with the injected compactor', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-unified-cli-compact-'))
  const state = join(dir, 'state')
  mkdirSync(state)
  mkdirSync(join(dir, 'src'))
  t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 }))
  writeFileSync(
    join(dir, 'src', 'main.rs'),
    'fn main() {\n    let ok = 1;\n    missing_fn();\n}\n',
  )
  writeFileSync(join(dir, 'noisy.cjs'), [
    'for (let i = 0; i < 60; i++) process.stderr.write(`   Compiling dep-${i} v0.1.0\\n`)',
    "process.stderr.write('error[E0425]: cannot find function `missing_fn`\\n --> src/main.rs:3:5\\n')",
    'process.exitCode = 101',
  ].join('\n'))

  const proc = spawnSync(
    executable,
    ['exec', '--shell', 'bash', '--cwd', dir, '--verify-compact', '--command', 'node noisy.cjs'],
    {
      cwd: dir,
      encoding: 'utf8',
      windowsHide: true,
      timeout: 20_000,
      env: buildIsolatedEnv(state),
    },
  )
  assert.equal(proc.error, undefined)
  assert.equal(proc.status, 101, proc.stdout + proc.stderr)
  const payload = JSON.parse(proc.stdout)
  assert.equal(payload.ok, false)
  assert.equal(payload.exit_code, 101)
  assert.equal(typeof payload.verify_summary, 'string', proc.stdout)
  assert.ok(payload.verify_summary.includes('missing_fn'), payload.verify_summary)
  assert.ok(payload.verify_summary.includes('Source context (src/main.rs:3):'), payload.verify_summary)
  assert.ok(!payload.verify_summary.includes('Compiling dep-30'), payload.verify_summary)
  assert.equal(payload.stdout, '')
  assert.equal(payload.stderr, '')
  assert.ok(
    !(payload.warnings || []).some(w => w.includes('verify_compact') || w.includes('unified agyrs')),
    proc.stdout,
  )
})

test('read-only shell guides advertise exactly the selected inspection tools', options, async t => {
  const inspect = ['log_read', 'job_wait', 'job_list']
  for (const enabled of [['job_list'], ['log_read', 'job_wait'], inspect, ['job_kill']]) {
    const readOnly = !enabled.includes('job_kill')
    const args = readOnly ? ['--read-only'] : []
    const { client } = await connect(t, [...args, '--tools', enabled.join(',')])
    assert.deepEqual((await client.listTools()).tools.map(tool => tool.name), enabled)
    const name = 'agyrs-edit-shell-guide'
    const uri = 'skill://agyrs-edit-shell/SKILL.md'
    const promptEntry = (await client.listPrompts()).prompts.find(p => p.name === name)
    const prompt = await client.getPrompt({ name })
    const metadata = (await client.request('resources/list', {})).resources.find(r => r.uri === uri)
    const resource = (await client.request('resources/read', { uri })).contents[0]
    const body = prompt.messages[0].content.text
    assert.equal(body, resource.text)
    assert.equal(metadata.size, Buffer.byteLength(resource.text))
    assert.equal(metadata._meta.sha256, createHash('sha256').update(resource.text).digest('hex'))
    if (!readOnly) {
      assert.doesNotMatch(client.instructions, /read-only inspection mode/)
      assert.doesNotMatch(body, /read-only mode/)
    }
    for (const tool of [...inspect, 'job_kill']) {
      for (const field of [client.instructions, promptEntry.description, prompt.description, metadata.description, body]) {
        assert.equal(field.includes(tool), enabled.includes(tool), `${enabled}: ${tool} in ${field}`)
      }
    }
  }
})
test('resident function diffs and static call paths remain available in read-only code mode', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code', '--read-only'], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  const path = 'entry.rs'
  const request = { cwd: dir, session_id: 'reader', slices: [{ path }] }
  const source = 'fn start() { mid(); }\nfn mid() { end(); }\nfn end() {}\n'
  writeFileSync(join(dir, path), source)
  const initial = await call(client, 'read_slices', request)
  const since_rev = text(initial).match(/\[rev:([0-9a-f]{12})\b/)?.[1]
  assert.ok(since_rev, text(initial))
  assert.match(text(await call(client, 'read_slices', { ...request, since_rev })), /Unchanged/)
  const isolated = await call(client, 'read_slices', { ...request, since_rev, session_id: 'other' })
  assert.equal(isolated.isError, true, text(isolated))
  const trace = await call(client, 'trace', { cwd: dir, symbol: 'start', to: 'end' })
  assert.match(text(trace), /\[static\][\s\S]*-> mid[\s\S]*-> end/)
  writeFileSync(join(dir, path), source.replace('end();', 'start();'))
  const diff = await call(client, 'read_slices', { ...request, since_rev })
  assert.match(text(diff), /-fn mid[\s\S]*\+fn mid/)
  assert.doesNotMatch(text(diff), /fn start|fn end/)
})

test('record and verify-delta follow a registered workspace session without executing over IPC', options, async t => {
  const { client, dir, state } = await trackedFixture(t, ['--ipc'])
  const env = buildIsolatedEnv(state, { AGYRS_NO_IPC: '0', AGYRS_SESSION_ID: null })
  const run = (args, input) => spawnSync(executable, args, { cwd: dir, env, input, encoding: 'utf8', windowsHide: true, timeout: 10000 })
  await until(() => existsSync(join(state, 'ipc', `session-${client.proc.pid}.json`)), 5000, 'missing IPC discovery file')
  const conversationId = 'verify-from-hooks'
  const hook = run(['hook-pre-invocation'], JSON.stringify({ workspacePaths: [dir], conversationId, invocationNum: 0 }))
  assert.equal(hook.status, 0, hook.stderr)
  const record = () => run(['verify', '--record', '--', 'node', '--version'])
  const first = record()
  assert.equal(first.status, 0, first.stderr)
  const initial = await call(client, 'verify_delta', { cwd: dir, session_id: conversationId })
  assert.equal(initial.structuredContent?.state, 'first_run', text(initial))
  assert.equal(record().status, 0)
  const result = run(['verify-delta', '--json'])
  assert.equal(result.status, 0, result.stderr)
  assert.equal(JSON.parse(result.stdout).summary?.verify, 'passed')
  const local = run(['verify-delta', '--json', '--no-ipc'])
  assert.equal(JSON.parse(local.stdout).state, 'no_baseline')
  const invalid = await call(client, 'verify_delta', { cwd: dir, _recording_scope: true })
  assert.equal(invalid.isError, true)
})

test('verify_delta compares only recorded evidence across CLI and MCP, bound to session and checkpoint', options, async t => {
  const { client, dir, state } = await trackedFixture(t, ['--ipc'])
  const scope = { cwd: dir, session_id: 'delta-test' }
  const env = buildIsolatedEnv(state)
  const run = (...args) => spawnSync(executable, args, { cwd: dir, env, encoding: 'utf8', windowsHide: true })
  const command = 'node check.cjs'
  writeFileSync(join(dir, 'check.cjs'), `
    const before = require('fs').readFileSync('subject.txt', 'utf8').startsWith('original')
    console.error('error[E01]: same\\n --> src/lib.rs:' + (before ? 1 : 2) + ':2')
    console.error('FAIL [ 0.01s] (1/2) app tests::' + (before ? 'old' : 'new'))
    process.exit(1)
  `)
  const first = run('verify', '--record', '--session-id', scope.session_id, '--', command)
  assert.equal(first.status, 1, first.stdout + first.stderr)
  assert.match(first.stderr, /verify_delta: [a-f0-9]+ failed/)
  const initial = await call(client, 'verify_delta', scope)
  assert.equal(initial.structuredContent?.state, 'first_run', text(initial))
  assert.equal((await call(client, 'checkpoint', { ...scope, action: 'mark', label: 'start' })).isError, false)
  const edited = await call(client, 'apply_edits', editRequest(dir, { ...scope, verify: command, verify_record: true }))
  assert.equal(edited.isError, false, text(edited))
  const delta = await call(client, 'verify_delta', { ...scope, checkpoint: 'start' })
  assert.deepEqual(delta.structuredContent?.summary, { new: 1, resolved: 1, existing: 1, verify: 'failed', tests: 'unknown', complete: true }, text(delta))
  const changes = async () => (await call(client, 'changes', { ...scope, target: 'start' })).structuredContent
  assert.deepEqual((await changes()).verify_delta, delta.structuredContent.summary)
  for (const args of [['--profile', 'code'], ['--tools', 'changes'], ['--profile', 'code+verify']]) {
    const expected = args.includes('code+verify') ? delta.structuredContent.summary : 'unavailable'
    const cliView = run(...args, 'changes', '--target', 'start', '--session-id', scope.session_id)
    assert.equal(cliView.status, 0, cliView.stderr)
    assert.deepEqual(JSON.parse(cliView.stdout.slice(cliView.stdout.indexOf('{'))).verify_delta, expected)
    const reader = new NativeStdioMcpClient({ name: 'changes-reader', version: '1' })
    try {
      await reader.connect({ command: executable, args: ['mcp', '--workspace', dir, ...args], cwd: dir, env })
      const result = await call(reader, 'changes', { ...scope, target: 'start' })
      assert.deepEqual(result.structuredContent?.verify_delta, expected, text(result))
    } finally {
      await reader.close()
    }
  }
  const comparison = run('--profile', 'code+verify', 'verify-delta', '--baseline', initial.structuredContent.current, '--session-id', scope.session_id, '--json')
  assert.equal(comparison.status, 0, comparison.stderr)
  assert.deepEqual(JSON.parse(comparison.stdout).summary, delta.structuredContent.summary)
  assert.equal((await call(client, 'verify_delta', { ...scope, session_id: 'different' })).structuredContent.summary, null)
  writeFileSync(join(dir, '.hidden'), 'excluded by shared worktree inventory')
  assert.deepEqual((await changes()).verify_delta, delta.structuredContent.summary)
  writeFileSync(join(dir, 'subject.txt'), 'external')
  assert.equal((await call(client, 'verify_delta', scope)).structuredContent.state, 'stale')
  assert.equal((await changes()).verify_delta, 'unavailable')
  const restricted = await connect(t, ['--profile', 'code+verify'], tmpdir(), {}, 'codex-mcp-client')
  const restrictedTools = (await restricted.client.listTools()).tools
  const names = restrictedTools.map(tool => tool.name)
  for (const name of ['apply_edits', 'rename_symbol']) {
    const properties = restrictedTools.find(tool => tool.name === name).inputSchema.properties
    assert.match(properties.verify.description, /unavailable/i)
  }
  assert.ok(names.includes('verify_delta') && !names.some(name => /^(exec|job_|verify$)/.test(name)))
  const rejected = await call(restricted.client, 'verify_delta', { cwd: restricted.dir, command: 'echo nope' })
  assert.equal(rejected.isError, true)
  const disabled = await call(restricted.client, 'apply_edits', editRequest(restricted.dir, { verify: command, verify_record: true }))
  assert.equal(disabled.isError, true)
  assert.equal(readFileSync(join(restricted.dir, 'subject.txt'), 'utf8'), original)
})

test('default profile exposes 15 model tools, 5 eager, and 2 guides; --profile code --read-only drops edit-shell guide', options, async t => {
  const { client: defaultClient } = await connect(t)
  const listed = (await defaultClient.listTools()).tools
  assert.deepEqual(
    listed.map(tool => tool.name),
    ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'checkpoint', 'analyze', 'rename_symbol', 'inspect', 'code_actions', 'trace', 'verify_delta', 'changes', 'exec', 'exec_batch', 'log_read'],
  )
  assert.deepEqual(
    listed.filter(tool => tool._meta?.['anthropic/alwaysLoad'] === true).map(tool => tool.name),
    ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'exec'],
  )
  assert.deepEqual(
    (await defaultClient.listPrompts()).prompts.map(p => p.name),
    ['agyrs-code-intel-guide', 'agyrs-edit-shell-guide'],
  )
  assert.deepEqual(
    (await defaultClient.request('resources/list', {})).resources.map(r => r.uri),
    ['skill://agyrs-code-intel/SKILL.md', 'skill://agyrs-edit-shell/SKILL.md'],
  )

  const { client: codeClient } = await connect(t, ['--profile', 'code'])
  assert.deepEqual(
    (await codeClient.listPrompts()).prompts.map(p => p.name),
    ['agyrs-code-intel-guide', 'agyrs-edit-shell-guide'],
  )

  const { client: roCodeClient } = await connect(t, ['--profile', 'code', '--read-only'])
  const readOnlyTools = (await roCodeClient.listTools()).tools.map(tool => tool.name)
  assert.ok(readOnlyTools.includes('inspect') && !readOnlyTools.includes('code_actions'))
  assert.ok(readOnlyTools.includes('changes'))
  const prompts = await roCodeClient.listPrompts()
  assert.deepEqual(
    prompts.prompts.map(p => p.name),
    ['agyrs-code-intel-guide'],
  )
  await assert.rejects(
    () => roCodeClient.getPrompt({ name: 'agyrs-edit-shell-guide' }),
    err => err.code === -32602,
  )
  const resList = await roCodeClient.request('resources/list', {})
  assert.deepEqual(
    resList.resources.map(r => r.uri),
    ['skill://agyrs-code-intel/SKILL.md'],
  )
  const templates = await roCodeClient.request('resources/templates/list', {})
  assert.deepEqual(templates.resourceTemplates, [])
  await assert.rejects(
    () => roCodeClient.request('resources/read', { uri: 'skill://agyrs-edit-shell/SKILL.md' }),
    err => err.code === -32002,
  )
})

async function connectHotReloadPlugin(t, extraArgs = []) {
  const pluginDir = mkdtempSync(join(tmpdir(), 'agyrs-hotreload-plugin-'))
  const binDir = join(pluginDir, 'bin')
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-hotreload-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-hotreload-state-'))
  mkdirSync(binDir, { recursive: true })
  const pluginExe = join(binDir, 'agyrs.exe')
  copyFileSync(executable, pluginExe)
  writeFileSync(join(dir, 'subject.txt'), original)

  const client = new NativeStdioMcpClient({ name: 'hot-reload-e2e', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(pluginDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
  })
  await client.connect({
    command: pluginExe,
    args: ['mcp', '--hot-reload', '--workspace', dir, ...extraArgs],
    cwd: dir,
    env: buildIsolatedEnv(state, {
      AGYRS_MAX_INLINE_BYTES: '9800',
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
      AGYRS_SHELL_COMPACT_DEFAULT: '0',
    }),
  })
  return { client, pluginDir, pluginExe, dir, state, pluginData: join(state, 'plugin-data') }
}

function runReloadCli(state, args) {
  const proc = spawnSync(executable, ['reload', ...args, '--json'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 15_000,
    env: buildIsolatedEnv(state),
  })
  assert.equal(proc.error, undefined)
  return { status: proc.status, json: JSON.parse(proc.stdout) }
}

test('mcp --hot-reload swaps worker live across binary replacement and keeps stdio session alive', options, async t => {
  const { client, pluginDir, pluginExe, dir, state } = await connectHotReloadPlugin(t)
  const initialSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'original' }],
  })
  assert.equal(Boolean(initialSearch.isError), false, text(initialSearch))

  const st1 = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
  assert.equal(st1.status, 0)
  assert.equal(st1.json.matched, 1)
  assert.equal(st1.json.results[0].state, 'running')
  const oldWorkerPid = st1.json.results[0].worker_pid
  assert.ok(oldWorkerPid > 0 && pidAlive(oldWorkerPid))

  // Simulate Windows lock-safe binary swap before firing `agyrs reload --force`.
  const retiredExe = `${pluginExe}.old.e2e-${process.pid}`
  renameSync(pluginExe, retiredExe)
  copyFileSync(executable, pluginExe)

  const reloaded = runReloadCli(state, ['--plugin-dir', pluginDir, '--force'])
  assert.equal(reloaded.status, 0, JSON.stringify(reloaded.json))
  assert.equal(reloaded.json.ok, true)
  assert.equal(reloaded.json.status, 'reloaded')
  assert.equal(reloaded.json.old_worker_pid, oldWorkerPid)
  const newWorkerPid = reloaded.json.new_worker_pid
  assert.ok(newWorkerPid > 0 && newWorkerPid !== oldWorkerPid)

  await until(() => !pidAlive(oldWorkerPid), 5000, 'old worker W1 survived reload')

  const postSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'original' }],
  })
  assert.equal(Boolean(postSearch.isError), false, text(postSearch))
  const postExec = await shell(client, 'exec', { cwd: dir, command: 'echo reloaded-ok' })
  assert.match(postExec.stdout, /reloaded-ok/)
})

test('mcp --hot-reload defers reload while job_start subtree is running and auto-swaps once idle', options, async t => {
  const { client, pluginDir, dir, state } = await connectHotReloadPlugin(t, FULL_TOOLS_ARG)
  writeFileSync(join(dir, 'wait.cjs'), [
    "const fs = require('node:fs')",
    "fs.writeFileSync('child.pid', String(process.pid))",
    "setInterval(() => { if (fs.existsSync('stop')) process.exit(0) }, 30)",
  ].join('\n'))

  const st1 = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
  const oldWorkerPid = st1.json.results[0].worker_pid

  const job = await shell(client, 'job_start', { cwd: dir, command: 'node wait.cjs' })
  const childPid = await until(() => {
    try { return Number(readFileSync(join(dir, 'child.pid'), 'utf8')) } catch { return null }
  }, 8000, 'background job did not start')
  assert.ok(pidAlive(childPid))

  const deferred = runReloadCli(state, ['--plugin-dir', pluginDir, '--force'])
  assert.equal(deferred.status, 0, JSON.stringify(deferred.json))
  assert.equal(deferred.json.ok, true)
  assert.equal(deferred.json.status, 'deferred')
  assert.ok(deferred.json.active_jobs >= 1)
  assert.ok(pidAlive(childPid), 'deferred reload must not kill active job subtree')

  const runningJobs = await shell(client, 'job_list', { status: 'running' })
  assert.ok(runningJobs.jobs.some(j => j.job_id === job.job_id), JSON.stringify(runningJobs))

  writeFileSync(join(dir, 'stop'), 'go')
  await until(() => !pidAlive(childPid), 5000, 'background job did not exit')

  const swapped = await until(() => {
    const st = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
    const rec = st.json.results?.[0]
    return rec && rec.state === 'running' && rec.worker_pid !== oldWorkerPid ? rec : null
  }, 8000, 'deferred reload did not auto-swap after job exited')
  assert.ok(swapped.worker_pid > 0 && pidAlive(swapped.worker_pid))

  const postExec = await shell(client, 'exec', { cwd: dir, command: 'echo after-defer' })
  assert.match(postExec.stdout, /after-defer/)
})

test('EOF on --hot-reload stdio reaps supervisor, active worker, and live job subtree', options, async t => {
  const { client, pluginDir, dir, state } = await connectHotReloadPlugin(t, FULL_TOOLS_ARG)
  createTreeFixture(dir)
  const st1 = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
  const workerPid = st1.json.results[0].worker_pid

  await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  const pids = await until(() => readPids(dir), 8000, 'background processes did not start')
  assert.ok(pids.every(pidAlive) && pidAlive(workerPid))

  client.proc.stdin.end()
  await until(() => !pidAlive(workerPid) && pids.every(pid => !pidAlive(pid)), 4000, 'worker or job subtree survived supervisor EOF')
  await client.exitPromise
})

test('mcp --hot-reload --ipc preserves client roots/list across reload without prior tool call on new worker', options, async t => {
  const pluginDir = mkdtempSync(join(tmpdir(), 'agyrs-hr-roots-plugin-'))
  const binDir = join(pluginDir, 'bin')
  const clientCwd = mkdtempSync(join(tmpdir(), 'agyrs-hr-roots-cwd-'))
  const repoA = mkdtempSync(join(tmpdir(), 'agyrs-hr-roots-repoA-'))
  const repoB = mkdtempSync(join(tmpdir(), 'agyrs-hr-roots-repoB-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-hr-roots-state-'))
  mkdirSync(binDir, { recursive: true })
  const pluginExe = join(binDir, 'agyrs.exe')
  copyFileSync(executable, pluginExe)
  writeFileSync(join(repoA, 'a.txt'), 'a-v1\n')
  writeFileSync(join(repoB, 'b.txt'), 'b-v1\n')

  const client = new NativeStdioMcpClient(
    { name: 'hot-reload-roots-e2e', version: '1' },
    { capabilities: { roots: { listChanged: true } } },
  )
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(pluginDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(clientCwd, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(repoA, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(repoB, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    }
  })

  let rootsListCalls = 0
  client.setRequestHandler('roots/list', async () => {
    rootsListCalls += 1
    return {
      roots: [
        { uri: pathToFileURL(repoA).href, name: 'repoA' },
        { uri: pathToFileURL(repoB).href, name: 'repoB' },
      ],
    }
  })

  await client.connect({
    command: pluginExe,
    args: ['mcp', '--hot-reload', '--ipc'],
    cwd: clientCwd,
    env: buildIsolatedEnv(state, {
      AGYRS_MAX_INLINE_BYTES: '9800',
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
      AGYRS_SHELL_COMPACT_DEFAULT: '0',
    }),
  })

  const initialSearch = await call(client, 'batch_search', {
    queries: [{ type: 'text', pattern: 'a-v1' }],
  })
  assert.equal(Boolean(initialSearch.isError), false, text(initialSearch))
  assert.ok(text(initialSearch).includes('a-v1'), text(initialSearch))
  assert.ok(rootsListCalls >= 1, 'W1 must resolve client roots/list')

  const st1 = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
  assert.equal(st1.status, 0)
  const oldWorkerPid = st1.json.results[0].worker_pid
  assert.ok(oldWorkerPid > 0 && pidAlive(oldWorkerPid))

  const rootsListBeforeReload = rootsListCalls
  const reloaded = runReloadCli(state, ['--plugin-dir', pluginDir, '--force'])
  assert.equal(reloaded.status, 0, JSON.stringify(reloaded.json))
  assert.equal(reloaded.json.ok, true)
  assert.equal(reloaded.json.status, 'reloaded')
  const newWorkerPid = reloaded.json.new_worker_pid
  assert.ok(newWorkerPid > 0 && newWorkerPid !== oldWorkerPid)

  await until(() => !pidAlive(oldWorkerPid), 5000, 'old worker W1 survived reload')

  const sessionPath = join(state, 'ipc', `session-${newWorkerPid}.json`)
  assert.ok(existsSync(sessionPath), `missing W2 session discovery file: ${sessionPath}`)
  const sessionRec = JSON.parse(readFileSync(sessionPath, 'utf8'))
  const normPath = p => realpathSync.native(p).toLowerCase()
  const advertisedRoots = (sessionRec.roots || []).map(normPath)
  assert.ok(advertisedRoots.includes(normPath(repoA)), `W2 session roots missing repoA: ${JSON.stringify(sessionRec)}`)
  assert.ok(advertisedRoots.includes(normPath(repoB)), `W2 session roots missing repoB: ${JSON.stringify(sessionRec)}`)

  const applyRes = spawnSync(executable, ['apply', '--cwd', repoA, '--json-stdin'], {
    cwd: repoA,
    input: JSON.stringify({
      edits: [
        { path: 'a.txt', target: 'a-v1', replacement: 'a-v2' },
        { path: join(repoB, 'b.txt'), target: 'b-v1', replacement: 'b-v2' },
      ],
    }),
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
    env: buildIsolatedEnv(state, {
      AGYRS_READ_ONLY_DIRS: null,
      AGYRS_WRITABLE_DIRS: null,
      AGYRS_ALLOW_OUTSIDE_CWD: null,
      AGYRS_NO_IPC: null,
    }),
  })
  assert.equal(applyRes.error, undefined)
  assert.equal(applyRes.status, 0, `cross-sibling CLI apply after reload failed: ${applyRes.stdout}\n${applyRes.stderr}`)
  assert.equal(readFileSync(join(repoA, 'a.txt'), 'utf8'), 'a-v2\n')
  assert.equal(readFileSync(join(repoB, 'b.txt'), 'utf8'), 'b-v2\n')
  assert.equal(rootsListCalls, rootsListBeforeReload, 'W2 should reuse restored roots without re-querying roots/list')
})

test('sandbox env helper redirects audit logs and ignores inherited IPC overrides', options, async t => {
  const fakeHost = mkdtempSync(join(tmpdir(), 'agyrs-fake-host-'))
  const ws = mkdtempSync(join(tmpdir(), 'agyrs-iso-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-iso-state-'))
  const client = new NativeStdioMcpClient({ name: 'iso-verify', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(fakeHost, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(ws, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  const sentinelAudit = join(fakeHost, 'agyrs-shell', 'audit.jsonl')
  const sentinelIpc = join(fakeHost, 'ipc', 'session-999999.json')
  mkdirSync(dirname(sentinelAudit), { recursive: true })
  mkdirSync(dirname(sentinelIpc), { recursive: true })
  const auditSentinelBytes = Buffer.from('{"sentinel":true}\n', 'utf8')
  const ipcSentinelBytes = Buffer.from('{"version":1,"pid":999999,"endpoint":"\\\\.\\pipe\\bogus-sentinel","token":"deadbeef"}\n', 'utf8')
  writeFileSync(sentinelAudit, auditSentinelBytes)
  writeFileSync(sentinelIpc, ipcSentinelBytes)
  writeFileSync(join(ws, 'subject.txt'), original)

  const poisonedHostEnv = {
    ...process.env,
    LOCALAPPDATA: fakeHost,
    XDG_STATE_HOME: fakeHost,
    AGYRS_IPC_DIR: join(fakeHost, 'ipc'),
    AGYRS_PLUGIN_DATA: join(fakeHost, 'plugin-data'),
    PLUGIN_DATA: join(fakeHost, 'plugin-data'),
    AGYRS_IPC_ENDPOINT: '\\\\.\\pipe\\nonexistent-host-pipe',
    AGYRS_IPC_TOKEN: 'poisoned-host-token',
  }
  const isolatedEnv = buildIsolatedEnv(state, { AGYRS_SHELL_COMPACT_DEFAULT: '0' }, poisonedHostEnv)
  assert.equal(isolatedEnv.AGYRS_IPC_ENDPOINT, undefined)
  assert.equal(isolatedEnv.AGYRS_IPC_TOKEN, undefined)
  assert.equal(isolatedEnv.AGYRS_PLUGIN_DATA, join(state, 'plugin-data'))
  assert.equal(isolatedEnv.PLUGIN_DATA, join(state, 'plugin-data'))

  await client.connect({
    command: executable,
    args: ['mcp', '--workspace', ws],
    cwd: ws,
    env: isolatedEnv,
  })
  const execRes = await call(client, 'exec', { cwd: ws, command: 'echo isolated-exec' })
  assert.equal(Boolean(execRes.isError), false, text(execRes))
  const editRes = await call(client, 'apply_edits', {
    ...editRequest(ws),
    verify: 'node -e "process.exit(0)"',
  })
  assert.equal(Boolean(editRes.isError), false, text(editRes))
  assert.equal(editRes.structuredContent?.verify_status, 'passed', text(editRes))
  await client.close()
  assert.equal(client.proc.exitCode, 0, 'MCP must shut down cleanly before checking audit files')

  assert.equal(readFileSync(join(ws, 'subject.txt'), 'utf8'), edited)
  assert.ok(readFileSync(sentinelAudit).equals(auditSentinelBytes), 'simulated host audit.jsonl was modified')
  assert.ok(readFileSync(sentinelIpc).equals(ipcSentinelBytes), 'simulated host IPC file was modified')
  const sandboxAudit = join(state, 'agyrs-shell', 'audit.jsonl')
  const records = readFileSync(sandboxAudit, 'utf8').trim().split(/\r?\n/).map(line => JSON.parse(line))
  for (const [tool, command] of [['exec', 'echo isolated-exec'], ['apply_edits.verify', 'node -e "process.exit(0)"']]) {
    assert.ok(records.some(row => row.tool === tool && row.command === command &&
      row.phase === 'finish' && row.exit_code === 0), `missing successful ${tool} audit entry: ${JSON.stringify(records)}`)
  }
})

// Phase 1 + Phase 2 black-box E2E tests

test('default profile exec runs synchronously without handoff even with foreground_wait_ms', options, async t => {
  const { client, dir } = await connect(t)
  writeFileSync(join(dir, 'short.cjs'), "setTimeout(() => { console.log('sync-finished') }, 80)\n")
  const res = await shell(client, 'exec', {
    cwd: dir,
    command: 'node short.cjs',
    foreground_wait_ms: 10,
    timeout_ms: 10_000,
  })
  assert.equal(res.exit_code, 0, JSON.stringify(res))
  assert.equal(res.still_running, false, JSON.stringify(res))
  assert.equal(res.job_id, undefined, JSON.stringify(res))
  assert.match(res.stdout, /sync-finished/)
})

test('exec returns HOST_APPROVAL_REQUIRED for git push / rm -rf while allowing echo "git push"', options, async t => {
  const { client, dir } = await connect(t)
  mkdirSync(join(dir, 'some-dir'), { recursive: true })
  writeFileSync(join(dir, 'some-dir', 'keep.txt'), 'keep\n')

  for (const dangerous of ['git push origin main', 'rm -rf ./some-dir']) {
    const blocked = await call(client, 'exec', { cwd: dir, command: dangerous })
    assert.equal(blocked.isError, true, `${dangerous} must be blocked: ${text(blocked)}`)
    const payload = blocked.structuredContent || JSON.parse(text(blocked))
    assert.equal(payload.error_code, 'HOST_APPROVAL_REQUIRED', text(blocked))
  }
  assert.equal(readFileSync(join(dir, 'some-dir', 'keep.txt'), 'utf8'), 'keep\n')

  const allowed = await shell(client, 'exec', { cwd: dir, command: 'echo "git push"' })
  assert.equal(allowed.exit_code, 0)
  assert.match(allowed.stdout, /git push/)
})

test('SessionStart IPC RegisterSession seeds omitted cwd for modern 2026 stateless exec', options, async t => {
  const clientCwd = mkdtempSync(join(tmpdir(), 'agyrs-ss-decoy-'))
  const ws = mkdtempSync(join(tmpdir(), 'agyrs-ss-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-ss-state-'))
  writeFileSync(join(ws, 'README.md'), '# session start ws\n')
  const client = new NativeStdioMcpClient({ name: 'session-start-2026', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(clientCwd, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(ws, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })

  const isoEnv = buildIsolatedEnv(state, {
    AGYRS_SHELL_REQUIRE_CWD: '1',
    AGYRS_SHELL_STRUCTURED_CONTENT: '1',
    AGYRS_SHELL_COMPACT_DEFAULT: '0',
    AGYRS_NO_IPC: '0',
  })
  await client.connect({
    command: executable,
    args: ['mcp', '--ipc'],
    cwd: clientCwd,
    env: isoEnv,
  })
  const discPath = join(state, 'ipc', `session-${client.proc.pid}.json`)
  await until(() => existsSync(discPath), 5000, 'missing IPC discovery file')

  const meta2026 = { 'io.modelcontextprotocol/protocolVersion': '2026-07-28' }
  const before = await client.request('tools/call', {
    name: 'exec',
    arguments: { command: 'echo no-cwd' },
    _meta: meta2026,
  })
  assert.equal(before.isError, true, text(before))
  const beforeJson = before.structuredContent || JSON.parse(text(before))
  assert.equal(beforeJson.error_code, 'CWD_REQUIRED', text(before))

  const hookRes = spawnSync(executable, ['session-start'], {
    cwd: ws,
    input: JSON.stringify({ cwd: ws, workspacePaths: [ws], conversationId: 'conv-ss-2026' }),
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
  })
  assert.equal(hookRes.status, 0, hookRes.stderr)

  const after = await client.request('tools/call', {
    name: 'exec',
    arguments: { command: 'node -e "console.log(process.cwd())"' },
    _meta: meta2026,
  })
  assert.equal(Boolean(after.isError), false, text(after))
  const afterJson = after.structuredContent || JSON.parse(text(after))
  assert.equal(afterJson.exit_code, 0)
  const actualCwd = realpathSync.native(afterJson.stdout.trim()).toLowerCase()
  const expectedCwd = realpathSync.native(ws).toLowerCase()
  assert.equal(actualCwd, expectedCwd)
})

test('batch_search type fuzzy matches paths and rejects unsupported text-only options', options, async t => {
  const { client, dir } = await connect(t)
  mkdirSync(join(dir, 'src', 'auth'), { recursive: true })
  mkdirSync(join(dir, 'src', 'billing'), { recursive: true })
  writeFileSync(join(dir, 'src', 'auth', 'login_handler.ts'), 'export function handleUserLogin() {}\n')
  writeFileSync(join(dir, 'src', 'billing', 'invoice_service.ts'), 'export function issueInvoice() {}\n')

  const ok = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'fuzzy', pattern: 'lgn_hndlr' }],
  })
  assert.equal(Boolean(ok.isError), false, text(ok))
  assert.match(text(ok), /src\/auth\/login_handler\.ts/)
  assert.doesNotMatch(text(ok), /invoice_service\.ts/)

  for (const invalidOpt of [{ context_lines: 2 }, { case_sensitive: true }]) {
    const bad = await call(client, 'batch_search', {
      cwd: dir,
      queries: [{ type: 'fuzzy', pattern: 'lgn', ...invalidOpt }],
    })
    assert.equal(bad.isError, true, text(bad))
    assert.match(text(bad), /Parameter\(s\) not supported for type: "fuzzy" queries/)
  }
})

async function trackedFixture(t, args = []) {
  const { client, dir, state } = await connect(t, args)
  mkdirSync(join(dir, 'src'), { recursive: true })
  mkdirSync(join(dir, 'tests'), { recursive: true })
  writeFileSync(join(dir, 'Cargo.toml'), '[package]\nname = "analyze-demo"\nversion = "0.1.0"\n')
  writeFileSync(join(dir, 'src', 'core.rs'), 'pub fn core_val(x: i32) -> i32 { x + 1 }\n')
  writeFileSync(join(dir, 'src', 'lib.rs'), 'pub mod core;\npub fn run_app(v: i32) -> i32 { crate::core::core_val(v) }\n')
  writeFileSync(join(dir, 'tests', 'app_test.rs'), '#[test]\nfn test_run_app() { assert_eq!(analyze_demo::run_app(1), 2); }\n')

  for (const gitArgs of [
    ['init'],
    ['config', 'user.email', 'test@example.com'],
    ['config', 'user.name', 'Test User'],
    ['add', '.'],
    ['commit', '-m', 'init'],
  ]) {
    const g = spawnSync('git', gitArgs, { cwd: dir, encoding: 'utf8', windowsHide: true })
    assert.equal(g.status, 0, g.stderr)
  }
  writeFileSync(join(dir, 'src', 'core.rs'), 'pub fn core_val(x: i32, delta: i32) -> i32 { x + delta }\n')
  return { client, dir, state }
}

test('changes distinguishes pre-existing dirt, transaction paths, external drift and rollback', options, async t => {
  const { client, dir } = await trackedFixture(t)
  const scope = { cwd: dir, session_id: 'task-evidence' }
  const checked = async (name, args) => {
    const out = await call(client, name, { ...scope, ...args })
    assert.equal(Boolean(out.isError), false, text(out))
    return out.structuredContent
  }
  const snapshot = () => checked('changes', { target: 'before' })
  const pending = join(dir, 'untracked.txt')
  writeFileSync(pending, 'user-file')
  await checked('checkpoint', { action: 'mark', label: 'before' })
  const start = await snapshot()
  assert.ok(start.pre_existing.some(row => row.path === 'src/core.rs' && row.status === 'modified_bytes'))
  assert.ok(start.pre_existing.some(row => row.path === 'untracked.txt' && row.status === 'untracked_or_added'))
  assert.deepEqual(start.transactions, [])
  await checked('apply_edits', { edits: [
    { path: 'subject.txt', rename_to: 'moved.txt' },
    { path: 'untracked.txt', delete: true },
    { path: 'src/core.rs', target: 'x + delta', replacement: 'x - delta' },
  ] })
  const applied = await snapshot()
  assert.ok(applied.transactions.some(row => row.path === 'moved.txt' && row.renamed_from === 'subject.txt'))
  assert.ok(applied.transactions.some(row => row.path === 'untracked.txt' && row.status === 'deleted'))
  assert.deepEqual(applied.external, [])
  assert.equal(applied.complete, false)
  assert.ok(applied.unknown.some(row => row.path === 'src/core.rs'))
  assert.equal(applied.verify_delta, 'unavailable')
  writeFileSync(join(dir, 'side.txt'), 'outside the journal')
  const drift = await snapshot()
  assert.ok(drift.external.some(row => row.path === 'side.txt'))
  const foreign = await call(client, 'changes', { ...scope, target: 'before', session_id: 'other' })
  assert.equal(foreign.isError, true)
  await checked('checkpoint', { action: 'rollback', target: 'before' })
  const restored = await snapshot()
  assert.ok(restored.transactions.some(row => row.source === 'rollback'))
  assert.ok(restored.net.some(row => row.path === 'subject.txt' && row.status === 'unchanged'))
  assert.equal(readFileSync(pending, 'utf8'), 'user-file')
  assert.equal(readFileSync(join(dir, 'side.txt'), 'utf8'), 'outside the journal')
})

test('lazy analyze MCP tool runs all 6 repository analysis actions', options, async t => {
  const { client, dir } = await trackedFixture(t)

  const checks = [
    [{ action: 'diff_impact', with_callers: true, with_tests: true }, /core_val/],
    [{ action: 'dep_graph', paths: ['src/lib.rs'], direction: 'both' }, /core\.rs/],
    [{ action: 'affected_tests', paths: ['src/core.rs'] }, /cargo test/],
    [{ action: 'symbol_refs', symbol: 'core_val' }, /src\/lib\.rs/],
    [{ action: 'repo_map', focus: ['src/lib.rs'] }, /run_app/],
    [{ action: 'pack_context', paths: ['src/lib.rs', 'src/core.rs'] }, /core_val/],
  ]
  for (const [params, expectedRe] of checks) {
    const out = await call(client, 'analyze', { cwd: dir, ...params })
    assert.equal(Boolean(out.isError), false, `${params.action}: ${text(out)}`)
    assert.match(text(out), expectedRe, `${params.action}: ${text(out)}`)
  }
  const bad = await call(client, 'analyze', { cwd: dir, action: 'bogus_action' })
  assert.equal(bad.isError, true, text(bad))
})

test('oversized batch_search output spills to a read-only file under sandbox AGYRS_PLUGIN_DATA/results', options, async t => {
  const { client, dir, pluginData } = await connect(t)
  const makeRows = (start, end) =>
    Array.from({ length: end - start }, (_, idx) => {
      const tag = String(start + idx).padStart(3, '0')
      return `// SPILL_ROW_${tag} ${'x'.repeat(90)}`
    }).join('\n')
  writeFileSync(join(dir, 'big_a.rs'), `${makeRows(0, 90)}\n`)
  writeFileSync(join(dir, 'big_b.rs'), `${makeRows(90, 180)}\n`)

  const out = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'SPILL_ROW_', max_results: 200 }],
  })
  assert.equal(Boolean(out.isError), false, text(out))
  assert.ok(Buffer.byteLength(text(out), 'utf8') <= 9800, text(out))
  const match = text(out).match(/\[full output spilled \([^)]+\): ([^\n]+?) — read_slices by line range\]/)
  assert.ok(match, `expected spill footer in:\n${text(out)}`)
  const spillPath = match[1].trim()
  t.after(() => {
    try { chmodSync(spillPath, 0o666) } catch {}
  })

  const normResultsDir = realpathSync.native(join(pluginData, 'results')).toLowerCase()
  const normSpillPath = realpathSync.native(spillPath).toLowerCase()
  assert.ok(normSpillPath.startsWith(normResultsDir), `${spillPath} not under ${normResultsDir}`)
  assert.equal((statSync(spillPath).mode & 0o200), 0, `expected read-only mode on ${spillPath}`)
  const fullSpill = readFileSync(spillPath, 'utf8')
  assert.match(fullSpill, /SPILL_ROW_000/)
  assert.match(fullSpill, /SPILL_ROW_179/)
  const page = await call(client, 'read_slices', {
    cwd: dir, slices: [{ path: spillPath, start_line: 1, end_line: 10 }],
  })
  assert.match(text(page), /SPILL_ROW_000/)
})

test('apply_edits supports replace_symbol and insert_symbol before/after while preserving CRLF', options, async t => {
  const { client, dir } = await connect(t)
  const file = join(dir, 'mod.rs')
  writeFileSync(
    file,
    'pub fn alpha(x: i32) -> i32 {\r\n    x + 1\r\n}\r\n\r\npub fn beta(y: i32) -> i32 {\r\n    y * 2\r\n}\r\n',
  )

  const applied = await call(client, 'apply_edits', {
    cwd: dir,
    edits: [
      { path: 'mod.rs', replace_symbol: 'alpha', replacement: 'pub fn alpha(x: i32) -> i32 {\n    x + 10\n}' },
      { path: 'mod.rs', insert_symbol: 'beta', insert: 'before', replacement: '// before beta' },
      { path: 'mod.rs', insert_symbol: 'beta', insert: 'after', replacement: 'pub fn gamma() -> i32 {\n    42\n}' },
    ],
  })
  assert.equal(Boolean(applied.isError), false, text(applied))
  assert.equal(
    readFileSync(file, 'utf8'),
    'pub fn alpha(x: i32) -> i32 {\r\n    x + 10\r\n}\r\n\r\n// before beta\r\npub fn beta(y: i32) -> i32 {\r\n    y * 2\r\n}\r\npub fn gamma() -> i32 {\r\n    42\r\n}\r\n',
  )

  const overlap = await call(client, 'apply_edits', {
    cwd: dir,
    edits: [
      { path: 'mod.rs', replace_symbol: 'beta', replacement: 'pub fn beta() {}' },
      { path: 'mod.rs', insert_symbol: 'beta', insert: 'before', replacement: '// nope' },
    ],
  })
  assert.equal(overlap.isError, true, text(overlap))
  assert.match(text(overlap), /\[effects: none\]/)
})

test('persistent PLUGIN_DATA checkpoints survive --hot-reload and roll back on new worker', options, async t => {
  const { client, pluginDir, dir, state, pluginData } = await connectHotReloadPlugin(t)
  const markRes = await call(client, 'checkpoint', { cwd: dir, action: 'mark', label: 'before-reload' })
  assert.equal(Boolean(markRes.isError), false, text(markRes))
  const editRes = await call(client, 'apply_edits', editRequest(dir))
  assert.equal(Boolean(editRes.isError), false, text(editRes))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), edited)
  assert.ok(existsSync(join(pluginData, 'checkpoints')), 'expected persisted checkpoints dir under PLUGIN_DATA')

  const st1 = runReloadCli(state, ['--plugin-dir', pluginDir, '--status'])
  const oldWorkerPid = st1.json.results[0].worker_pid
  const reloaded = runReloadCli(state, ['--plugin-dir', pluginDir, '--force'])
  assert.equal(reloaded.status, 0, JSON.stringify(reloaded.json))
  assert.notEqual(reloaded.json.new_worker_pid, oldWorkerPid)
  await until(() => !pidAlive(oldWorkerPid), 5000, 'old worker survived reload')

  const listAfter = await call(client, 'checkpoint', { cwd: dir, action: 'list' })
  assert.equal(Boolean(listAfter.isError), false, text(listAfter))
  assert.match(text(listAfter), /before-reload/)

  const rolledBack = await call(client, 'checkpoint', { cwd: dir, action: 'rollback', target: 'before-reload' })
  assert.equal(Boolean(rolledBack.isError), false, text(rolledBack))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('exec output-side secret redaction masks credentials even with AGYRS_SHELL_SCRUB_ENV=0', options, async t => {
  const secretEnv = 'super_secret_env_token_987654'
  const { client, dir } = await connect(t, [], tmpdir(), {
    AGYRS_SHELL_SCRUB_ENV: '0',
    AGYRS_SHELL_REDACT_OUTPUT: '1',
    MY_API_TOKEN: secretEnv,
  })
  writeFileSync(join(dir, 'emit-secret.cjs'), [
    "const v = process.env.MY_API_TOKEN || ''",
    "console.log('len=' + v.length)",
    "console.log('env=' + v)",
    "console.log('pat=' + 'ghp_' + '1234567890abcdef1234567890')",
  ].join('\n'))
  const res = await shell(client, 'exec', {
    cwd: dir,
    command: 'node emit-secret.cjs',
  })
  assert.equal(res.exit_code, 0)
  assert.match(res.stdout, new RegExp(`len=${secretEnv.length}`), 'child process must receive un-scrubbed credential')
  assert.ok(!res.stdout.includes(secretEnv), `env secret leaked in stdout: ${res.stdout}`)
  assert.ok(!res.stdout.includes('ghp_1234567890abcdef1234567890'), `token leaked in stdout: ${res.stdout}`)
  assert.match(res.stdout, /env=\[REDACTED\]/)
  assert.match(res.stdout, /pat=\[REDACTED\]/)
})

test('hook-pre-tool, hook-post-tool, and hook-pre-invocation enforce guards, checkpoints, AST notices, and git drift', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-hooks-e2e-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-hooks-e2e-state-'))
  const roDir = join(dir, 'ro')
  const srcDir = join(dir, 'src')
  const gitRefsHeads = join(dir, '.git', 'refs', 'heads')
  mkdirSync(roDir, { recursive: true })
  mkdirSync(srcDir, { recursive: true })
  mkdirSync(gitRefsHeads, { recursive: true })
  const secretFile = join(roDir, 'secret.txt')
  const gitConfig = join(dir, '.git', 'config')
  const libRs = join(srcDir, 'lib.rs')
  writeFileSync(secretFile, 'keep\n')
  writeFileSync(gitConfig, '[core]\n\tbare = false\n')
  writeFileSync(join(dir, '.git', 'HEAD'), 'ref: refs/heads/main\n')
  writeFileSync(join(gitRefsHeads, 'main'), '0000000000000000000000000000000000000001\n')
  writeFileSync(libRs, 'pub fn ok() -> i32 { 1 }\n')

  const client = new NativeStdioMcpClient({ name: 'hooks-e2e', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })

  const isoEnv = buildIsolatedEnv(state, { AGYRS_NO_IPC: '0' })
  await client.connect({
    command: executable,
    args: ['mcp', '--ipc', '--workspace', dir, '--read-only-dir', roDir],
    cwd: dir,
    env: isoEnv,
  })
  const discPath = join(state, 'ipc', `session-${client.proc.pid}.json`)
  await until(() => existsSync(discPath), 5000, 'missing IPC discovery file')

  const warmBeforeEdit = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'pub fn ok' }],
  })
  assert.equal(Boolean(warmBeforeEdit.isError), false, text(warmBeforeEdit))
  assert.match(text(warmBeforeEdit), /pub fn ok\(\) -> i32 \{ 1 \}/)

  const convId = 'conv-hooks-e2e'
  for (const guardedPath of [secretFile, gitConfig]) {
    const denyOut = spawnSync(executable, ['hook-pre-tool'], {
      cwd: dir,
      env: isoEnv,
      encoding: 'utf8',
      windowsHide: true,
      timeout: 5000,
      input: JSON.stringify({
        toolCall: { id: 'call-deny', name: 'write_file', args: { Path: guardedPath } },
        workspacePaths: [dir],
        conversationId: convId,
      }),
    })
    assert.equal(denyOut.status, 0, denyOut.stderr)
    const denyJson = JSON.parse(denyOut.stdout.trim())
    assert.equal(denyJson.decision, 'deny', `${guardedPath}: ${denyOut.stdout}`)
  }

  const editPayload = JSON.stringify({
    toolCall: { id: 'call-edit-1', name: 'edit_file', args: { Path: libRs } },
    workspacePaths: [dir],
    conversationId: convId,
  })
  const allowOut = spawnSync(executable, ['hook-pre-tool'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: editPayload,
  })
  assert.equal(allowOut.status, 0, allowOut.stderr)
  assert.equal(JSON.parse(allowOut.stdout.trim()).decision, 'allow')
  const hookStateDir = join(state, 'plugin-data', 'hook-state')
  assert.ok(
    readdirSync(hookStateDir).some(name => name.startsWith('pending-') && name.endsWith('.json')),
    'hook-pre-tool must capture pending before-snapshot',
  )

  writeFileSync(libRs, 'pub fn ok() -> i32 {\n')
  const postOut = spawnSync(executable, ['hook-post-tool'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: editPayload,
  })
  assert.equal(postOut.status, 0, postOut.stderr)
  assert.deepEqual(JSON.parse(postOut.stdout.trim()), {})

  const postSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'pub fn ok' }],
  })
  assert.equal(Boolean(postSearch.isError), false, text(postSearch))
  assert.match(text(postSearch), /pub fn ok\(\) -> i32 \{/)
  assert.doesNotMatch(text(postSearch), /-> i32 \{ 1 \}/)
  const postRead = await call(client, 'read_slices', {
    cwd: dir,
    slices: [{ path: 'src/lib.rs' }],
  })
  assert.equal(Boolean(postRead.isError), false, text(postRead))
  assert.match(text(postRead), /pub fn ok\(\) -> i32 \{/)
  assert.doesNotMatch(text(postRead), /-> i32 \{ 1 \}/)

  const inv1 = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir,
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({ invocationNum: 1, workspacePaths: [dir], conversationId: convId }),
  })
  assert.equal(inv1.status, 0, inv1.stderr)
  const inv1Json = JSON.parse(inv1.stdout.trim())
  assert.match(inv1Json.injectSteps?.[0]?.systemMessage?.systemMessage || '', /src\/lib\.rs/)

  const inv1Repeat = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir,
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({ invocationNum: 1, workspacePaths: [dir], conversationId: convId }),
  })
  assert.equal(inv1Repeat.status, 0, inv1Repeat.stderr)
  assert.deepEqual(JSON.parse(inv1Repeat.stdout.trim()), {})

  const rbOut = spawnSync(executable, ['checkpoint', '--cwd', dir, '--session-id', convId, 'rollback', 'last'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000,
  })
  assert.equal(rbOut.status, 0, rbOut.stderr)
  assert.equal(readFileSync(libRs, 'utf8'), 'pub fn ok() -> i32 { 1 }\n')

  const driftInput = JSON.stringify({ invocationNum: 0, workspacePaths: [dir], conversationId: 'conv-drift-e2e' })
  const driftSeed = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: driftInput,
  })
  assert.equal(driftSeed.status, 0, driftSeed.stderr)
  assert.deepEqual(JSON.parse(driftSeed.stdout.trim()), {})

  writeFileSync(join(gitRefsHeads, 'main'), '0000000000000000000000000000000000000002\n')
  writeFileSync(libRs, 'pub fn drifted_after_git() -> i32 { 2 }\n')
  writeFileSync(join(srcDir, 'drifted.rs'), 'pub fn drifted_extra_file() -> i32 { 3 }\n')
  const driftHit = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: driftInput,
  })
  assert.equal(driftHit.status, 0, driftHit.stderr)
  const driftJson = JSON.parse(driftHit.stdout.trim())
  assert.match(
    driftJson.injectSteps?.[0]?.systemMessage?.systemMessage || '',
    /External git\/workspace state changed/,
  )

  const driftSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [
      { type: 'text', pattern: 'drifted_after_git' },
      { type: 'text', pattern: 'drifted_extra_file' },
    ],
  })
  assert.equal(Boolean(driftSearch.isError), false, text(driftSearch))
  assert.match(text(driftSearch), /drifted_after_git/)
  assert.match(text(driftSearch), /drifted_extra_file/)
  const driftRead = await call(client, 'read_slices', {
    cwd: dir,
    slices: [{ path: 'src/lib.rs' }],
  })
  assert.equal(Boolean(driftRead.isError), false, text(driftRead))
  assert.match(text(driftRead), /drifted_after_git/)

  // Verify PreInvocation announces all safe multi-root workspace paths `[repoA, repoB]`.
  const decoyDir = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-decoy-'))
  const repoA = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-a-'))
  const repoB = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-b-'))
  const multiState = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-state-'))
  writeFileSync(join(repoA, 'a.rs'), 'pub fn multi_root_alpha() -> i32 { 10 }\n')
  writeFileSync(join(repoB, 'b.rs'), 'pub fn multi_root_beta() -> i32 { 20 }\n')
  const multiClient = new NativeStdioMcpClient({ name: 'hooks-multi-root-e2e', version: '1' })
  t.after(async () => {
    try { await multiClient.close() } finally {
      rmSync(decoyDir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(repoA, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(repoB, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(multiState, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  const multiEnv = buildIsolatedEnv(multiState, { AGYRS_NO_IPC: '0' })
  await multiClient.connect({
    command: executable,
    args: ['mcp', '--ipc'],
    cwd: decoyDir,
    env: multiEnv,
  })
  const multiDiscPath = join(multiState, 'ipc', `session-${multiClient.proc.pid}.json`)
  await until(() => existsSync(multiDiscPath), 5000, 'missing multi-root IPC discovery file')

  const multiPreInv = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: repoA,
    env: multiEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({
      invocationNum: 0,
      workspacePaths: [repoA, repoB],
      conversationId: 'conv-multi-root-e2e',
    }),
  })
  assert.equal(multiPreInv.status, 0, multiPreInv.stderr)
  assert.deepEqual(JSON.parse(multiPreInv.stdout.trim()), {})

  const normA = realpathSync.native(repoA).toLowerCase()
  const normB = realpathSync.native(repoB).toLowerCase()
  await until(() => {
    if (!existsSync(multiDiscPath)) return false
    try {
      const rec = JSON.parse(readFileSync(multiDiscPath, 'utf8'))
      if (!rec.roots_verified || !Array.isArray(rec.roots)) return false
      const normRoots = rec.roots.map(r => realpathSync.native(r).toLowerCase())
      return normRoots.includes(normA) && normRoots.includes(normB)
    } catch {
      return false
    }
  }, 5000, 'PreInvocation must announce both workspace roots [repoA, repoB] to resident MCP server')
  const multiSearchA = await call(multiClient, 'batch_search', {
    cwd: repoA,
    queries: [{ type: 'text', pattern: 'multi_root_alpha' }],
  })
  assert.equal(Boolean(multiSearchA.isError), false, text(multiSearchA))
  assert.match(text(multiSearchA), /multi_root_alpha/)
  const multiSearchB = await call(multiClient, 'batch_search', {
    cwd: repoB,
    queries: [{ type: 'text', pattern: 'multi_root_beta' }],
  })
  assert.equal(Boolean(multiSearchB.isError), false, text(multiSearchB))
  assert.match(text(multiSearchB), /multi_root_beta/)
})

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

  const lspEnv = buildIsolatedEnv(state, { AGYRS_LSP_TS_BIN: mockLsp, AGYRS_NO_IPC: '1' })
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
})
