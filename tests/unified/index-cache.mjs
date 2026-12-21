import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, utimesSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { spawnExclusiveFileLockWindows } from '../s11-plugin-sync.mjs'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { call, executable, options, text, until } from './support.mjs'

const files = 400
const pattern = 'probe_0_17()'
const updated = 'fresh_0_17()'
const modified = 1600000000

function fixture(t, { viaJunction = false } = {}) {
  // Keep the repo outside TEMP so the resident index and its watcher are active.
  const sandbox = mkdtempSync(join(process.env.LOCALAPPDATA, 'agyrs-index-contract-'))
  const repo = join(sandbox, 'repo')
  const cwd = viaJunction ? join(sandbox, 'alias') : repo
  const clients = new Set()
  t.after(async () => {
    try { await Promise.all([...clients].map(client => client.close())) } finally {
      rmSync(sandbox, { recursive: true, force: true, maxRetries: 8 })
    }
  })
  mkdirSync(join(repo, '.git'), { recursive: true })
  if (viaJunction) symlinkSync(repo, cwd, 'junction')
  for (let i = 0; i < files; i++) {
    writeFileSync(join(cwd, 'module_' + i + '.rs'), 'pub fn probe_' + i + '_17() {}\n')
  }
  const file = join(cwd, 'module_0.rs')
  utimesSync(file, modified, modified)
  writeFileSync(join(cwd, 'outside.txt'), pattern)

  async function open(name, flag, owner = name, overrides = {}) {
    const state = join(sandbox, name)
    const pluginData = join(sandbox, owner, 'plugin-data')
    const temp = join(state, 'temp')
    mkdirSync(temp, { recursive: true })
    const client = new NativeStdioMcpClient({ name: 'index-contract', version: '1' })
    clients.add(client)
    await client.connect({
      command: executable, args: ['mcp', '--workspace', cwd, '--profile', 'code', '--read-only'], cwd,
      env: buildIsolatedEnv(state, {
        TEMP: temp, TMP: temp, AGYRS_INDEX_DISK_CACHE: flag,
        AGYRS_LSP_DISABLE: '1', AGYRS_WATCHER_IDLE_SECS: '180', AGYRS_PLUGIN_DATA: pluginData, PLUGIN_DATA: pluginData,
        ...overrides,
      }),
    })
    return client
  }
  async function close(client) {
    await client.close()
    clients.delete(client)
  }
  async function search(client, needle = pattern, scoped = true) {
    const query = { type: 'text', pattern: needle }
    if (scoped) query.file_type = 'rs'
    const response = await call(client, 'batch_search', { cwd, queries: [query] })
    const output = text(response)
    assert.ok(!response.isError, output)
    if (scoped) assert.doesNotMatch(output, /outside\.txt/)
    else assert.match(output, /outside\.txt/)
    return output
  }
  function snapshot(name) {
    const dir = join(sandbox, name, 'plugin-data', 'index-cache')
    const names = existsSync(dir) ? readdirSync(dir).filter(entry => entry.endsWith('.v2.bin')) : []
    if (!names.length) return null
    assert.equal(names.length, 1)
    const path = join(dir, names[0])
    const bytes = readFileSync(path)
    assert.equal(bytes.toString('ascii', 0, 8), 'AGYIC002')
    assert.equal(bytes.readUInt32LE(8), files + 1)
    return {
      hash: createHash('sha256').update(bytes).digest('hex'), bytes: bytes.length,
      mtime: statSync(path, { bigint: true }).mtimeNs,
    }
  }
  return { sandbox, cwd, file, open, close, search, snapshot }
}

// A scoped search has the same result with or without reuse. Count source reads to distinguish them.
function readOperations(clients) {
  const ids = clients.map(client => client.proc.pid)
  const filter = ids.map(id => 'ProcessId=' + id).join(' OR ')
  const rows = JSON.parse(execFileSync('pwsh', ['-NoProfile', '-Command',
    "ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process -Filter '" + filter + "' -ErrorAction Stop | Select-Object ProcessId,ReadOperationCount)",
  ], { encoding: 'utf8', windowsHide: true, timeout: 8000 }))
  assert.equal(rows.length, ids.length)
  return ids.map(id => Number(rows.find(row => row.ProcessId === id).ReadOperationCount))
}

test('disk cache disabled prevents full searches publishing snapshots', options, async t => {
  const { open, close, search, snapshot } = fixture(t)
  const disabled = await open('disabled', '0')
  assert.match(await search(disabled, pattern, false), /module_0\.rs/)
  await close(disabled)
  assert.equal(snapshot('disabled'), null)
})

test('default and disabled scoped readers bypass a published private V2 snapshot while opted-in readers reuse it', options, async t => {
  const { open, close, search, snapshot } = fixture(t)
  const seed = await open('published', null)
  assert.match(await search(seed, pattern, false), /module_0\.rs/)
  const saved = await until(() => snapshot('published'), 5000, 'missing full index snapshot')
  const readers = [await open('default', null, 'published'), await open('disabled', '0', 'published')]
  const before = readOperations(readers)
  const results = await Promise.all(readers.map(client => search(client)))
  const reads = readOperations(readers).map((count, i) => count - before[i])
  assert.match(results[0], /module_0\.rs/)
  assert.ok(results[0].includes(pattern), results[0])
  assert.equal(results[1], results[0])
  assert.ok(reads.every(count => count >= files), 'scoped readers must read sources: ' + reads)
  await Promise.all(readers.map(close))
  assert.deepEqual(snapshot('published'), saved)

  // Alternate cold-reader order so a warm filesystem alone cannot explain the difference.
  for (let round = 0; round < 3; round++) {
    const peer = await open('peer-' + round, '1', 'published')
    const isolated = await open('isolated-' + round, '1')
    const pair = [peer, isolated]
    const start = readOperations(pair)
    for (const client of round % 2 ? [isolated, peer] : pair) {
      assert.equal(await search(client), results[0])
    }
    const [sharedReads, isolatedReads] = readOperations(pair).map((count, i) => count - start[i])
    assert.ok(isolatedReads - sharedReads >= files, 'expected scoped snapshot reuse: ' + [sharedReads, isolatedReads])
    await Promise.all(pair.map(close))
    assert.deepEqual(snapshot('published'), saved)
  }
})

test('watchers and a restarted scoped reader reject stale content after a same-size edit with restored mtime', options, async t => {
  const { file, open, close, search, snapshot } = fixture(t)
  const seed = await open('published', null)
  await search(seed, pattern, false)
  const saved = await until(() => snapshot('published'), 5000, 'missing full index snapshot')
  const clients = [seed, await open('peer', '1', 'published'), await open('isolated', '1')]
  for (const client of clients) assert.match(await search(client), /module_0\.rs/)
  const before = statSync(file)
  writeFileSync(file, readFileSync(file, 'utf8').replace(pattern, updated))
  utimesSync(file, modified, modified)
  assert.equal(statSync(file).size, before.size)
  assert.equal(statSync(file).mtimeMs, before.mtimeMs)
  await Promise.all(clients.map(async client => {
    const deadline = performance.now() + 5000
    for (;;) {
      const result = await search(client, updated)
      if (result.includes('module_0.rs') && result.includes(updated)) break
      assert.ok(performance.now() < deadline, result)
      await delay(20)
    }
    assert.doesNotMatch(await search(client), /module_0\.rs/)
    await close(client)
  }))
  assert.deepEqual(snapshot('published'), saved)
  const restarted = await open('restart', '1', 'published')
  const [start] = readOperations([restarted])
  const refreshed = await search(restarted, updated)
  assert.match(refreshed, /module_0\.rs/)
  assert.ok(refreshed.includes(updated), refreshed)
  assert.ok(readOperations([restarted])[0] - start < files, 'unchanged files must still reuse the snapshot')
  assert.doesNotMatch(await search(restarted), /module_0\.rs/)
})

test('a workspace opened through a junction recovers a locked subtree rule without a write', options, async t => {
  const { sandbox, cwd, open } = fixture(t, { viaJunction: true })
  mkdirSync(join(cwd, 'pkg', 'src'), { recursive: true })
  const rule = join(cwd, 'pkg', '.gitignore')
  writeFileSync(rule, 'hidden.rs\n')
  for (const name of ['hidden.rs', 'visible.rs']) {
    writeFileSync(join(cwd, 'pkg', 'src', name), 'fn scoped_marker() {}\n')
  }
  const client = await open('reader', '0')
  async function check(locked) {
    for (const [type, pattern] of [['glob', '*.rs'], ['text', 'scoped_marker']]) {
      const response = await call(client, 'batch_search', {
        cwd, queries: [{ type, pattern, path: 'pkg/src' }],
      })
      const output = text(response)
      assert.ok(!response.isError, output)
      assert.equal(output.includes('[incomplete scan:'), locked, output)
      assert.doesNotMatch(output, /hidden\.rs/)
      assert.equal(output.includes('visible.rs'), !locked, output)
    }
  }
  const holder = await spawnExclusiveFileLockWindows(rule, buildIsolatedEnv(join(sandbox, 'lock')))
  const exit = once(holder, 'exit')
  try {
    assert.throws(() => readFileSync(rule), { code: 'EBUSY' })
    await check(true)
  } finally {
    holder.stdin.end()
    await exit
  }
  await check(false)
})

test('a warm watched search rechecks ancestor ignore rule changes', options, async t => {
  const { cwd, open, close } = fixture(t)
  const client = await open('ancestor-rule', '0', 'ancestor-rule')
  const shadow = join(cwd, 'shadow.rs')
  writeFileSync(shadow, 'fn warm_rule_marker_17() {}\n')
  const queries = [
    { type: 'text', pattern: 'warm_rule_marker_17', file_type: 'rs' },
    { type: 'glob', pattern: 'shadow.rs' },
  ]
  const assertSearch = async present => {
    const response = await call(client, 'batch_search', { cwd, queries })
    const output = text(response)
    assert.ok(!response.isError, output)
    assert.equal((output.match(/^shadow\.rs$/gm) || []).length, present ? 2 : 0, output)
  }

  await assertSearch(true)
  for (const name of ['.ignore', '.antigravityignore']) {
    const rule = join(dirname(cwd), name)
    writeFileSync(rule, 'shadow.rs\n')
    await assertSearch(false)

    utimesSync(rule, modified, modified)
    const original = statSync(rule)
    writeFileSync(rule, 'absent.rs\n')
    utimesSync(rule, modified, modified)
    assert.equal(statSync(rule).size, original.size)
    assert.equal(statSync(rule).mtimeMs, original.mtimeMs)
    await assertSearch(true)

    writeFileSync(rule, 'shadow.rs\n')
    await assertSearch(false)
    rmSync(rule)
    await assertSearch(true)
  }
  await close(client)
})
