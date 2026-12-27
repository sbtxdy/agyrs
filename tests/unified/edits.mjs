import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:net'
import { createInterface } from 'node:readline'
import { createHash } from 'node:crypto'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  root, executable, options, original, edited, connect, editRequest, call, text, shell, until, trackedFixture,
} from './support.mjs'

test('unbound same-root stdio windows require a session before the first hook', options, async t => {
  const unbound = { AGYRS_SESSION_ID: null, CODEX_THREAD_ID: null, AGYRS_NO_IPC: '0' }
  const { client, dir, state } = await connect(t, ['--ipc'], tmpdir(), unbound)
  const peer = new NativeStdioMcpClient({ name: 'second-window', version: '1' })
  await peer.connect({
    command: executable, args: ['mcp', '--workspace', dir, '--ipc'], cwd: dir,
    env: buildIsolatedEnv(state, unbound),
  })
  try {
    for (const current of [client, peer]) {
      const result = await call(current, 'apply_edits', editRequest(dir))
      assert.equal(result.isError, true, text(result))
      assert.match(text(result), /Ambiguous checkpoint session.*session_id/)
    }
    assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
    const scoped = await call(client, 'apply_edits', editRequest(dir, { session_id: 'window-a' }))
    assert.match(text(scoped), /\[tx: t001\]/)
    const rollback = await call(peer, 'checkpoint', { cwd: dir, action: 'rollback', target: 'last' })
    assert.equal(rollback.isError, true)
    assert.match(text(rollback), /Ambiguous checkpoint session.*session_id/)
    assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), edited)
  } finally {
    await peer.close()
  }
  const sole = await call(client, 'checkpoint', { cwd: dir, action: 'list' })
  assert.equal(Boolean(sole.isError), false, text(sole))
  assert.doesNotMatch(text(sole), /subject\.txt/)
})

test('cold plugin windows cannot share a default journal before discovering their roots', options, async t => {
  const base = mkdtempSync(join(tmpdir(), 'agyrs-cold-windows-'))
  const plugin = join(base, 'plugin')
  const workspaces = ['a', 'b'].map(name => join(base, name))
  const windows = workspaces.map((_, i) => new NativeStdioMcpClient({ name: `window-${i}`, version: '1' }))
  t.after(async () => {
    await Promise.all(windows.map(client => client.close()))
    rmSync(base, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
  })
  for (const dir of [plugin, ...workspaces]) mkdirSync(dir)
  const env = buildIsolatedEnv(join(base, 'state'), {
    AGYRS_HOST_PROFILE: 'codex', AGYRS_SESSION_ID: null, CODEX_THREAD_ID: null, AGYRS_NO_IPC: '0',
  })
  for (const client of windows) {
    await client.connect({ command: executable, args: ['mcp', '--ipc'], cwd: plugin, env })
  }
  const cli = spawnSync(executable, ['apply', '--json-stdin'], {
    cwd: workspaces[0], env, encoding: 'utf8', windowsHide: true,
    input: JSON.stringify({ edits: [{ path: 'cli.txt', create: original }] }),
  })
  assert.equal(cli.status, 1, cli.stderr)
  assert.match(cli.stderr, /Ambiguous checkpoint session.*--session-id/)
  assert.equal(existsSync(join(workspaces[0], 'cli.txt')), false)
  const attempts = await Promise.all(windows.map((client, i) => call(client, 'apply_edits', {
    cwd: workspaces[0], edits: [{ path: `early-${i}.txt`, create: original }],
  })))
  for (const [i, result] of attempts.entries()) {
    assert.equal(result.isError, true, text(result))
    assert.match(text(result), /Ambiguous checkpoint session.*session_id/)
    assert.equal(existsSync(join(workspaces[0], `early-${i}.txt`)), false)
  }
  // Once both windows have confirmed disjoint roots, neither can own the other's journal.
  for (const [i, client] of windows.entries()) {
    const result = await call(client, 'apply_edits', {
      cwd: workspaces[i], session_id: `owner-${i}`, edits: [{ path: 'subject.txt', create: original }],
    })
    assert.match(text(result), /\[tx: t001\]/)
  }
  for (const [i, client] of windows.entries()) {
    const result = await call(client, 'apply_edits', editRequest(workspaces[i]))
    assert.match(text(result), /\[tx: t001\]/)
    assert.equal(readFileSync(join(workspaces[i], 'subject.txt'), 'utf8'), edited)
  }
  const shared = join(base, 'shared')
  mkdirSync(shared)
  const raced = await Promise.all(windows.map((client, i) => call(client, 'apply_edits', {
    cwd: shared, edits: [{ path: `peer-${i}.txt`, create: original }],
  })))
  assert.ok(raced.some(result => result.isError), 'two workers wrote to the same default journal')
  for (const [i, result] of raced.entries()) {
    if (result.isError) assert.match(text(result), /Ambiguous checkpoint session.*session_id/)
    assert.equal(existsSync(join(shared, `peer-${i}.txt`)), !result.isError)
  }
  const records = readdirSync(env.AGYRS_IPC_DIR).filter(name => /^session-\d+\.json$/.test(name))
  assert.equal(records.length, 2)
  for (const name of records) {
    const record = JSON.parse(readFileSync(join(env.AGYRS_IPC_DIR, name), 'utf8'))
    assert.deepEqual(record.default_scopes ?? [], [])
  }
})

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

test('atomic plan binds a selected AST hit and preserves JSONC through first-write recovery', options, async t => {
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  const run = async (name, args) => {
    const result = await call(client, name, { cwd: dir, ...args })
    assert.equal(Boolean(result.isError), false, text(result))
    return result
  }
  const source = join(dir, 'sample.ts')
  const config = join(dir, 'settings.jsonc')
  const originalConfig = '{\r\n  // preserve\r\n  "count": 3,\r\n}\r\n'
  writeFileSync(source, 'pair(1,1); pair(2,2);\n')
  writeFileSync(config, originalConfig)
  const pattern = 'pair($X,$X)'
  const hits = await run('batch_search', { queries: [{ type: 'ast', language: 'ts', path: 'sample.ts', pattern }] })
  const hit = JSON.parse(text(hits).split('\n').filter(line => line.startsWith('{'))[1])
  assert.ok(hit.match_id)
  const edits = [
    { path: 'sample.ts', expected_rev: hit.rev, ast: { language: 'ts', pattern, replacement: 'single($X)', match_id: hit.match_id, expected_matches: 2 } },
    { path: 'settings.jsonc', config_path: '/count', replacement: '7' },
    { path: 'subject.txt', target: 'original', replacement: 'edited' },
  ]
  const preview = await run('apply_edits', { edits, auto_mark: true, dry_run: true })
  const plan_id = preview.structuredContent.plan_id
  assert.ok(plan_id)
  await run('apply_edits', { edits, auto_mark: true, plan_id })
  assert.equal(readFileSync(source, 'utf8'), 'pair(1,1); single(2);\n')
  assert.equal(readFileSync(config, 'utf8'), originalConfig.replace('3', '7'))
  const brief = (await run('changes', { target: 'first-write', resume: true })).structuredContent
  assert.equal(brief.totals.transactions, 3)
  assert.equal(brief.cursor.arguments.result_offset, 0)
  const full = await run('changes', brief.cursor.arguments)
  assert.deepEqual(full.structuredContent.totals, brief.totals)
  await run('checkpoint', { action: 'rollback', target: 'first-write' })
  assert.equal(readFileSync(config, 'utf8'), originalConfig)
  assert.equal(readFileSync(source, 'utf8'), 'pair(1,1); pair(2,2);\n')
})

test('apply --plan-id reads piped JSON before replaying a cached edit', options, async t => {
  const overrides = { AGYRS_NO_IPC: '0', AGYRS_READ_ONLY_DIRS: null, AGYRS_WRITABLE_DIRS: null }
  const { client, dir, state } = await connect(t, ['--ipc'], tmpdir(), overrides)
  const env = buildIsolatedEnv(state, overrides)
  const file = join(dir, 'subject.txt')
  const session = 'cli-plan-stdin'
  const preview = await call(client, 'apply_edits', editRequest(dir, { session_id: session, dry_run: true }))
  assert.equal(preview.structuredContent?.edits_cached, true, text(preview))
  const replay = ['--plan-id', preview.structuredContent.plan_id, '--session-id', session]
  const apply = (args, input) => spawnSync(executable, ['apply', ...args], {
    cwd: dir, env, input, encoding: 'utf8', windowsHide: true, timeout: 10_000,
  })
  for (const [args, input, status, error] of [
    [replay, '{"dry_run":true}', 1, /plan_id.*dry_run/],
    [replay, '{"edits":[]}', 1, /edits/],
    [replay, '{', 2, /invalid JSON input/],
    [replay, '   ', 2, /empty JSON input/],
    [[...replay, '--json-stdin'], '', 2, /empty JSON input/],
    [[], '', 2, /empty JSON input/],
    [[], '{}', 1, /edits/],
  ]) {
    const result = apply(args, input)
    assert.equal(result.status, status, result.stderr || result.stdout)
    assert.match(result.stderr, error)
    assert.equal(readFileSync(file, 'utf8'), original)
  }
  const committed = apply(replay, '')
  assert.equal(committed.status, 0, committed.stderr)
  assert.equal(readFileSync(file, 'utf8'), edited)
})

test('plan_id-only commit revalidates its session and current disk bytes', options, async t => {
  const { client, dir } = await connect(t)
  const file = join(dir, 'subject.txt')
  const preview = await call(client, 'apply_edits', {
    cwd: dir,
    session_id: 'preview-owner',
    dry_run: true,
    edits: [{ path: 'subject.txt', target: 'original', replacement: 'planned' }],
  })
  assert.equal(preview.isError, undefined, text(preview))
  const planId = preview.structuredContent.plan_id
  assert.ok(planId)

  const wrongSession = await call(client, 'apply_edits', {
    cwd: dir, session_id: 'other-session', plan_id: planId,
  })
  assert.equal(wrongSession.isError, true)
  assert.match(text(wrongSession), /plan_id|preview/i)
  assert.equal(readFileSync(file, 'utf8'), original)

  writeFileSync(file, 'manual drift\n')
  const drifted = await call(client, 'apply_edits', {
    cwd: dir, session_id: 'preview-owner', plan_id: planId,
  })
  assert.equal(drifted.isError, true)
  assert.equal(readFileSync(file, 'utf8'), 'manual drift\n')

  writeFileSync(file, original)
  const committed = await call(client, 'apply_edits', {
    cwd: dir, session_id: 'preview-owner', plan_id: planId,
  })
  assert.equal(committed.isError, undefined, text(committed))
  assert.equal(readFileSync(file, 'utf8'), 'planned\n')
})

test('plan_id-only commit retains command-execution permission gates', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code'])
  const preview = await call(client, 'apply_edits', {
    cwd: dir,
    session_id: 'restricted-preview',
    dry_run: true,
    edits: [{ path: 'subject.txt', target: 'original', replacement: 'planned' }],
  })
  assert.equal(preview.isError, undefined, text(preview))
  const denied = await call(client, 'apply_edits', {
    cwd: dir,
    session_id: 'restricted-preview',
    plan_id: preview.structuredContent.plan_id,
    verify: 'node --version',
  })
  assert.equal(denied.isError, true)
  assert.match(text(denied), /Command execution is disabled/)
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

for (const host of ['codex', 'antigravity']) {
  test(host + ' 1 KiB best_effort preserves every request index when all edits fail', options, async t => {
    const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_HOST_PROFILE: host, AGYRS_MAX_INLINE_BYTES: '1024' })
    const prefix = 'workspace-root/packages-group/'
    const edits = Array.from({ length: 18 }, (_, i) => {
      const dirName = prefix + 'pkg-' + String(i).padStart(2, '0') + '/src'
      mkdirSync(join(dir, dirName), { recursive: true })
      const path = dirName + '/lib.rs'
      writeFileSync(join(dir, path), original)
      return { path, target: 'missing', replacement: 'new' }
    })
    const id = client.nextId
    const result = await call(client, 'apply_edits', { cwd: dir, best_effort: true, edits })
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result })) <= 1024)
    assert.equal(result.isError, true, text(result))
    const data = result.structuredContent
    assert.equal(data.effects, 'none')
    assert.deepEqual(data.failed_edit_indices, edits.map((_, i) => i))
    assert.deepEqual(data.applied_edit_indices, [])
    const body = text(result)
    assert.ok(body.includes('edits[0] ' + edits[0].path) || (
      body.includes('Directory prefix: ' + prefix) && body.includes('edits[0] pkg-00/src/lib.rs:')
    ), body)
    for (const { path } of edits) assert.equal(readFileSync(join(dir, path), 'utf8'), original)
  })

  test(host + ' 1 KiB best_effort receipt attributes locked rename conflicts and supports selective retry', options, async t => {
    const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_HOST_PROFILE: host, AGYRS_MAX_INLINE_BYTES: '1024' })
    const extra = Array.from({ length: 15 }, (_, i) => 'f' + i)
    const initial = 'one\ntwo\n'
    const read = path => readFileSync(join(dir, path), 'utf8').replaceAll('\r\n', '\n')
    for (const path of ['Makefile backup', 'src', 'dest', 'both.txt', 'same.txt', ...extra]) {
      writeFileSync(join(dir, path), initial)
    }
    // The formatter runs after planning and before the lock-time disk checks.
    // Change one rename source, another destination and all merged/ordinary edits.
    const bin = join(dir, 'node_modules', '.bin')
    mkdirSync(bin, { recursive: true })
    writeFileSync(join(bin, 'prettier.cmd'), [
      '@echo off', 'echo manual>"Makefile backup"', 'echo manual>dest',
      ...['both.txt', ...extra].map(path => 'echo manual>>' + path),
      'echo export const done = 1', '',
    ].join('\r\n'))
    const edits = [
      { path: 'Makefile backup', rename_to: 'Makefile' },
      { path: 'ok.ts', create: 'export const done = 1\n' },
      { path: 'src', rename_to: 'dest', overwrite: true },
      { path: 'both.txt', target: 'one', replacement: 'first' },
      { path: 'same.txt', target: 'one', replacement: 'one' },
      { path: 'both.txt', target: 'two', replacement: 'second' },
      ...extra.map(path => ({ path, target: 'one', replacement: 'first' })),
    ]
    const id = client.nextId
    const result = await call(client, 'apply_edits', { cwd: dir, best_effort: true, format: true, edits })
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result })) <= 1024)
    assert.equal(result.isError, true, text(result))
    const data = result.structuredContent
    assert.equal(data.effects, 'partial')
    assert.deepEqual(data.applied_edit_indices, [1])
    assert.deepEqual(data.failed_edit_indices, [0, 2, 3, 5, ...extra.map((_, i) => i + 6)])
    assert.equal(read('ok.ts'), edits[1].create)
    assert.equal(read('same.txt'), initial)
    assert.equal(read('Makefile backup'), 'manual\n')
    assert.ok(!existsSync(join(dir, 'Makefile')))
    assert.equal(read('src'), initial)
    assert.equal(read('dest'), 'manual\n')
    assert.equal(read('both.txt'), initial + 'manual\n')
    const rows = [...text(result).matchAll(/^edits\[([\d,]+)\] (.+?):/gm)]
    assert.ok(rows.length, text(result))
    const labels = ['0', '2', '3,5', ...extra.map((_, i) => String(i + 6))]
    const paths = ['Makefile backup', 'dest', 'both.txt', ...extra]
    for (const [, label, path] of rows) assert.equal(path, paths[labels.indexOf(label)], text(result))
    assert.deepEqual(data.failed_paths, paths)

    const retry = await call(client, 'apply_edits', { cwd: dir, edits: data.failed_edit_indices.map(i => edits[i]) })
    assert.equal(Boolean(retry.isError), false, text(retry))
    assert.equal(read('Makefile'), 'manual\n')
    assert.equal(read('dest'), initial)
    for (const path of ['Makefile backup', 'src']) assert.ok(!existsSync(join(dir, path)))
    assert.equal(read('both.txt'), 'first\nsecond\nmanual\n')
    for (const path of extra) assert.equal(read(path), 'first\ntwo\nmanual\n')
  })
}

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

test('inline verification and verify_delta count actual Node TAP cases across files', options, async t => {
  const { client, dir } = await trackedFixture(t)
  const scope = { cwd: dir, session_id: 'node-tap-counts' }
  writeFileSync(join(dir, 'one.mjs'), `import test from 'node:test'
    test('selected', () => {})
    test('broken', () => { throw Error('deliberate') })`)
  writeFileSync(join(dir, 'two.mjs'), `import test from 'node:test'; test('unrelated', () => {})`)
  let previous = 'original'
  for (const [pattern, status, tests] of [
    ['missing', 'passed', 'zero'], ['selected', 'passed', 'ran'], ['broken', 'failed', 'ran'],
  ]) {
    const result = await call(client, 'apply_edits', {
      ...scope, edits: [{ path: 'subject.txt', target: previous, replacement: pattern }],
      verify: `node --test --test-reporter=tap --test-name-pattern=${pattern} one.mjs two.mjs`, verify_record: true,
    })
    assert.equal(result.structuredContent?.verify, status, text(result))
    assert.equal(result.structuredContent?.tests, tests, text(result))
    const delta = await call(client, 'verify_delta', scope)
    const record = delta.structuredContent
    assert.equal(record.tests, tests, text(delta))
    if (tests === 'zero') {
      assert.equal(record.state, '0-test', text(delta))
      const message = record.text ?? text(delta)
      assert.match(message, /no tests ran/)
      assert.doesNotMatch(message, /compilation/i)
      assert.equal(record.summary, null)
    } else if (status === 'passed') {
      assert.equal(record.test_count, 1, text(delta))
    }
    previous = pattern
  }
})

test('verify_delta exposes incomplete test evidence consistently across CLI and MCP', options, async t => {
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
  assert.equal((await call(client, 'checkpoint', { ...scope, action: 'mark', label: 'start' })).isError, undefined)
  const edited = await call(client, 'apply_edits', editRequest(dir, { ...scope, verify: command, verify_record: true }))
  assert.equal(edited.isError, undefined, text(edited))
  const delta = await call(client, 'verify_delta', { ...scope, checkpoint: 'start' })
  assert.equal(delta.structuredContent?.state, 'incomplete', text(delta))
  assert.equal(delta.structuredContent?.summary, null, text(delta))
  const changes = async () => (await call(client, 'changes', { ...scope, target: 'start' })).structuredContent
  assert.equal((await changes()).verify_delta, 'unavailable')
  for (const args of [['--profile', 'code'], ['--tools', 'changes'], ['--profile', 'code+verify']]) {
    const expected = delta.structuredContent.summary ?? 'unavailable'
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
  assert.equal((await changes()).verify_delta, 'unavailable')
  writeFileSync(join(dir, 'subject.txt'), 'external')
  assert.equal((await call(client, 'verify_delta', scope)).structuredContent.state, 'stale')
  assert.equal((await changes()).verify_delta, 'unavailable')
  const restricted = await connect(t, ['--profile', 'code+verify'], tmpdir(), {}, 'codex-mcp-client')
  const restrictedTools = (await restricted.client.listTools()).tools
  const names = restrictedTools.map(tool => tool.name)
  for (const name of ['apply_edits', 'rename_symbol']) {
    const properties = restrictedTools.find(tool => tool.name === name).inputSchema.properties
    assert.deepEqual(Object.keys(properties).filter(key => key === 'format' || key.includes('verify')), [], name)
  }
  assert.ok(names.includes('verify_delta') && !names.some(name => /^(exec|job_|verify$)/.test(name)))
  const rejected = await call(restricted.client, 'verify_delta', { cwd: restricted.dir, command: 'echo nope' })
  assert.equal(rejected.isError, true)
  const disabled = await call(restricted.client, 'apply_edits', editRequest(restricted.dir, { verify: command, verify_record: true }))
  assert.equal(disabled.isError, true)
  assert.equal(readFileSync(join(restricted.dir, 'subject.txt'), 'utf8'), original)
})

test('changes attributes a directory converted back to a file to checkpoint rollback', options, async t => {
  const { client, dir } = await trackedFixture(t)
  const run = async (name, args) => {
    const result = await call(client, name, { cwd: dir, session_id: 'directory-rollback', ...args })
    assert.equal(Boolean(result.isError), false, text(result))
    return result.structuredContent
  }
  const path = 'subject.txt'
  await run('checkpoint', { action: 'mark', label: 'before' })
  await run('apply_edits', { edits: [{ path, delete: true }] })
  await run('apply_edits', { edits: [{ path: 'subject.txt/child', create: 'child\n' }] })
  await run('checkpoint', { action: 'rollback', target: 'before' })
  assert.equal(readFileSync(join(dir, path), 'utf8'), original)
  const view = await run('changes', { target: 'before' })
  assert.deepEqual(view.external, [])
  assert.ok(view.transactions.some(row => row.path === path && row.source === 'rollback' && row.status === 'created'))
  assert.ok(view.net.some(row => row.path === path && row.status === 'unchanged'))
})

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

test('exec auto summaries count real Node tests across empty file wrappers', options, async t => {
  const { client, dir } = await connect(t)
  const padding = 'x'.repeat(80)
  for (let n = 0; n < 30; n++) {
    const name = n === 0 ? 'selected' : 'other'
    writeFileSync(join(dir, `${padding}_${n}.test.mjs`),
      `import test from 'node:test'; test('${name}_${padding}_${n}', () => {})`)
  }
  for (const [pattern, expected] of [['absent', 0], ['selected', 1], ['_', 30]]) {
    const result = await shell(client, 'exec', {
      cwd: dir, command: `node --test --test-name-pattern=${pattern}`, verify_record: true,
    })
    assert.equal(result.exit_code, 0, JSON.stringify(result))
    assert.ok(result.log_id && result.verify_summary, JSON.stringify(result))
    const delta = await call(client, 'verify_delta', { cwd: dir, current_id: result.verify_record.current_id })
    const summary = result.verify_summary
    if (expected < 30) {
      assert.doesNotMatch(summary, /(?:tests|pass) 30\b/)
    }
    if (summary.includes('confirmed passed')) {
      // Spec reports a successful file and an identically named test the same way.
      assert.ok(summary.includes(`${expected} confirmed passed`), summary)
      assert.match(summary, /unknown/)
      assert.equal(delta.structuredContent.test_count, undefined, text(delta))
    } else {
      assert.ok(summary.includes(`pass ${expected}`), summary)
      assert.equal(delta.structuredContent.test_count, expected, text(delta))
    }
    if (expected === 0) {
      assert.notEqual(delta.structuredContent.tests, 'ran', text(delta))
      assert.equal(delta.structuredContent.summary, null, text(delta))
    }
  }
})

test('verify_delta does not resolve failed Node tests by skipping them', options, async t => {
  const { client, dir } = await connect(t)
  const run = async (reporter, skip) => {
    writeFileSync(join(dir, 'failing.mjs'),
      `import test from 'node:test'; test${skip}('broken', () => { throw Error('failure') })`)
    const result = await shell(client, 'exec', {
      cwd: dir, command: `node --test --test-reporter=${reporter} failing.mjs`, verify_record: true,
    })
    assert.equal(result.exit_code, skip ? 0 : 1, JSON.stringify(result))
    const delta = await call(client, 'verify_delta', { cwd: dir, current_id: result.verify_record.current_id })
    return delta.structuredContent
  }
  for (const reporter of ['tap', 'dot']) {
    assert.equal((await run(reporter, '')).verify, 'failed')
    const skipped = await run(reporter, '.skip')
    assert.equal(skipped.summary, null, JSON.stringify(skipped))
    if (reporter === 'tap') {
      assert.equal(skipped.state, '0-test')
      assert.equal(skipped.test_count, 0)
    } else {
      assert.equal(skipped.tests, 'unknown')
      assert.equal(skipped.state, 'incomplete')
    }
  }
})

for (const reporter of ['tap', 'spec']) {
  test(`verify_delta needs the original failing test to pass without filters (${reporter})`, options, async t => {
    const { client, dir } = await connect(t)
    const run = async (cases, fail, baseline) => {
      writeFileSync(join(dir, 'cases.mjs'), "import test, {describe} from 'node:test'\n" + cases.join('\n'))
      const result = await shell(client, 'exec', {
        cwd: dir, command: `node --test --test-reporter=${reporter} cases.mjs`, verify_record: true,
      })
      assert.equal(result.exit_code, fail ? 1 : 0, JSON.stringify(result))
      const delta = await call(client, 'verify_delta', {
        cwd: dir, baseline, current_id: result.verify_record.current_id,
      })
      assert.equal(delta.isError, undefined, text(delta))
      assert.equal(delta.structuredContent.test_count, cases.length, text(delta))
      return delta.structuredContent
    }
    const fail = "test('rollback', () => { throw 'fixture failure' })"
    const pass = "test('rollback', () => {})"
    const other = "test('login', () => {})"
    const before = await run([fail], true)
    const replaced = await run([other], false, before.current)
    const fixed = await run([pass], false, before.current)
    assert.equal(fixed.summary?.resolved, 1, JSON.stringify(fixed))
    assert.equal(replaced.baseline, before.current)
    assert.equal(replaced.state, 'incomplete', JSON.stringify(replaced))
    assert.equal(replaced.summary, null)
    const suite = await run([`describe('rollback', () => ${other})`], false, before.current)
    assert.equal(suite.state, 'incomplete', JSON.stringify(suite))
    const grouped = await run([`describe('outer', () => ${fail})`], true)
    const repaired = await run([`describe('outer', () => ${pass})`], false, grouped.current)
    assert.equal(repaired.state, 'compared', JSON.stringify(repaired))
    for (const [original, next] of [
      [[fail, fail], [pass, other]],
      [[fail, pass], [other, pass]],
      [[fail, other], [pass, pass]],
      [[`describe('A', () => ${fail})`, `describe('B', () => ${other})`],
        [`describe('A', () => ${other})`, `describe('B', () => ${pass})`]],
    ]) {
      const base = await run(original, true)
      const ambiguous = await run(next, false, base.current)
      assert.equal(ambiguous.state, 'incomplete', JSON.stringify(ambiguous))
      assert.equal(ambiguous.summary, null)
    }
  })
}

test('a replacement Node test cannot mask a skipped failure at equal counts', options, async t => {
  const { client, dir } = await connect(t)
  for (const reporter of ['tap', 'spec']) {
    const run = async (body, code) => {
      writeFileSync(join(dir, 'mixed.mjs'), `import test from 'node:test'; ${body}`)
      const result = await shell(client, 'exec', {
        cwd: dir, command: `node --test --test-reporter=${reporter} mixed.mjs`, verify_record: true,
      })
      assert.equal(result.exit_code, code, JSON.stringify(result))
      const delta = await call(client, 'verify_delta', { cwd: dir, current_id: result.verify_record.current_id })
      return delta.structuredContent
    }
    const before = await run("test('broken', () => { throw Error('failure') })", 1)
    assert.equal(before.verify, 'failed')
    const skipped = await run("test('new', () => {}); test.skip('broken', () => {})", 0)
    assert.equal(skipped.test_count, 1)
    assert.equal(skipped.baseline, before.current)
    assert.equal(skipped.summary, null, JSON.stringify(skipped))
    assert.match(skipped.state, /skip/)
    const fixed = await run("test('broken', () => {}); test.skip('other', () => {})", 0)
    const replay = await call(client, 'verify_delta', {
      cwd: dir, baseline: before.current, current_id: fixed.current,
    })
    assert.ok(replay.structuredContent.summary?.resolved > 0, text(replay))
  }
})
