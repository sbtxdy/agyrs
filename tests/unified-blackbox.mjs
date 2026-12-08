// Windows integration contracts across code tools, the execution service and the plugin's one MCP connection.
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { createServer } from 'node:net'
import { createInterface } from 'node:readline'
import { createHash } from 'node:crypto'
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs'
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

async function connect(testContext, extraArgs = [], workspaceParent = tmpdir()) {
  const dir = mkdtempSync(join(workspaceParent, 'agyrs-unified-test-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-unified-state-'))
  writeFileSync(join(dir, 'subject.txt'), original)
  const client = new NativeStdioMcpClient({ name: 'unified-cross-engine', version: '1' })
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
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
      AGYRS_SHELL_COMPACT_DEFAULT: '0',
    }),
  })
  return { client, dir, state, audit: join(state, 'agyrs-shell', 'audit.jsonl') }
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
  const { client, dir } = await connect(t)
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
  const { client, dir } = await connect(t)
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
  const { client, dir, audit } = await connect(t)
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
  const { client, dir } = await connect(t)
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
  const { client, dir } = await connect(t)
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
  const { client, dir } = await connect(t)
  createTreeFixture(dir)
  const job = await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  const pids = await until(() => readPids(dir), 8000, 'background processes did not start')
  assert.ok(job.job_id && pids.every(pidAlive))
  client.proc.stdin.end()
  await until(() => pids.every(pid => !pidAlive(pid)), 2000, 'job survived MCP EOF')
  await client.exitPromise
  const fresh = await connect(t)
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
    const name = 'agyrs-shell-guide'
    const uri = 'skill://agyrs-shell/SKILL.md'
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
test('mcp --profile code scopes prompts, resources, and resource templates away from agyrs-shell', options, async t => {
  const { client } = await connect(t, ['--profile', 'code'])
  const prompts = await client.listPrompts()
  assert.deepEqual(
    prompts.prompts.map(p => p.name),
    ['agyrs-recon-guide', 'agyrs-atomic-refactor-guide', 'agyrs-cli-guide'],
  )
  await assert.rejects(
    () => client.getPrompt({ name: 'agyrs-shell-guide' }),
    err => err.code === -32602,
  )
  const resList = await client.request('resources/list', {})
  const uris = resList.resources.map(r => r.uri)
  assert.deepEqual(uris, [
    'skill://agyrs-recon/SKILL.md',
    'skill://agyrs-atomic-refactor/SKILL.md',
    'skill://agyrs-cli/SKILL.md',
  ])
  const templates = await client.request('resources/templates/list', {})
  assert.deepEqual(templates.resourceTemplates, [])
  await assert.rejects(
    () => client.request('resources/read', { uri: 'skill://agyrs-shell/SKILL.md' }),
    err => err.code === -32002,
  )
})

async function connectHotReloadPlugin(t) {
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
    args: ['mcp', '--hot-reload', '--workspace', dir],
    cwd: dir,
    env: buildIsolatedEnv(state, {
      AGYRS_MAX_INLINE_BYTES: '9800',
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
      AGYRS_SHELL_COMPACT_DEFAULT: '0',
    }),
  })
  return { client, pluginDir, pluginExe, dir, state }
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
  const { client, pluginDir, dir, state } = await connectHotReloadPlugin(t)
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
  const { client, pluginDir, dir, state } = await connectHotReloadPlugin(t)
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
    AGYRS_IPC_ENDPOINT: '\\\\.\\pipe\\nonexistent-host-pipe',
    AGYRS_IPC_TOKEN: 'poisoned-host-token',
  }
  const isolatedEnv = buildIsolatedEnv(state, { AGYRS_SHELL_COMPACT_DEFAULT: '0' }, poisonedHostEnv)
  assert.equal(isolatedEnv.AGYRS_IPC_ENDPOINT, undefined)
  assert.equal(isolatedEnv.AGYRS_IPC_TOKEN, undefined)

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
