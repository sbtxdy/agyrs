import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { pathToFileURL } from 'node:url'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  executable, options, original, edited, FULL_TOOLS_ARG, editRequest, call, text, shell, until, readPids, pidAlive, createTreeFixture,
} from './support.mjs'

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

test('closing stdin preserves the final pipelined replies with and without a supervisor', options, t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-last-frame-'))
  t.after(() => rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 }))
  const ids = [1, 2, 3, 4]
  const input = ids.map(id => JSON.stringify({ jsonrpc: '2.0', id, method: 'ping' }) + '\n').join('')
  for (const extra of [[], ['--hot-reload']]) {
    const result = spawnSync(executable, ['mcp', '--workspace', state, '--profile', 'code', '--read-only', ...extra], {
      input, encoding: 'utf8', windowsHide: true, timeout: 15000, env: buildIsolatedEnv(state),
    })
    assert.ifError(result.error)
    assert.equal(result.status, 0, result.stderr)
    const replies = result.stdout.trim().split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line))
    assert.deepEqual(replies.map(reply => reply.id).sort(), ids, JSON.stringify(extra))
  }
})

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

test('EOF on --hot-reload rolls back a running verification and delivers its receipt', options, async t => {
  const { client, dir } = await connectHotReloadPlugin(t)
  createTreeFixture(dir)
  const request = call(client, 'apply_edits', editRequest(dir, {
    verify: 'node tree.cjs', verify_timeout_ms: 30_000, rollback_on_verify_fail: true,
  }))
  const pids = await until(() => readPids(dir), 8000, 'verification processes did not start')
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), edited)
  client.proc.stdin.end()
  const receipt = await request
  assert.equal(receipt.isError, true, text(receipt))
  assert.match(text(receipt), /\[effects: none\]/)
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
  await client.exitPromise
  assert.ok(pids.every(pid => !pidAlive(pid)), 'verification process survived EOF rollback')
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
