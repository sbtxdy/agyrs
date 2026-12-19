import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, statSync, utimesSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { call, executable, options, text, until } from './support.mjs'

const files = 400
const pattern = 'probe_0_17()'
const updated = 'fresh_0_17()'
const modified = 1600000000

function fixture(t) {
  // Keep the repo outside TEMP so the resident index and its watcher are active.
  const sandbox = mkdtempSync(join(process.env.LOCALAPPDATA, 'agyrs-index-contract-'))
  const cwd = join(sandbox, 'repo')
  const clients = new Set()
  t.after(async () => {
    try { await Promise.all([...clients].map(client => client.close())) } finally {
      rmSync(sandbox, { recursive: true, force: true, maxRetries: 8 })
    }
  })
  mkdirSync(join(cwd, '.git'), { recursive: true })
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
        TEMP: temp, TMP: temp, AGYRS_INDEX_DISK_CACHE: flag, AGYRS_HOT_RELOAD: '0',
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

test('default and disabled scoped readers bypass a published snapshot while opt-in readers reuse it', options, async t => {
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

test('a warm watched search rechecks ancestor ignore rule changes', options, async t => {
  const { cwd, open, close } = fixture(t)
  const client = await open('ancestor-rule', '0', 'ancestor-rule', { AGYRS_NATIVE_WATCH: '1' })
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

async function sharedFixture(t) {
  const { sandbox, cwd, file, open, close, search, snapshot } = fixture(t)
  const shared = join(sandbox, 'agyrs-shared', 'index-cache')
  const start = (name, profile, flag = '1') => open(name, flag, name, {
    LOCALAPPDATA: sandbox, AGYRS_HOST_PROFILE: profile, AGYRS_INDEX_SHARED: '1',
    AGYRS_NATIVE_WATCH: '1',
  })
  const writer = await start('writer', 'antigravity')
  assert.match(await search(writer, pattern, false), /module_0\.rs/)
  const name = await until(() => existsSync(shared) && readdirSync(shared).find(f => f.endsWith('.v3.bin')), 10000, 'missing V3 snapshot')
  const path = join(shared, name)
  const bytes = readFileSync(path)
  assert.equal(bytes.toString('ascii', 0, 8), 'AGYIC003')
  assert.equal(bytes.readUInt32LE(40), files + 1)
  assert.equal(snapshot('writer'), null)
  await close(writer)
  return { cwd, file, close, search, snapshot, start, path, bytes }
}

test('V3 text and symbol results match disk after an offline rename and same-size, same-mtime replacement', options, async t => {
  const { cwd, file, close, search, start, path, bytes } = await sharedFixture(t)
  const peer = await start('peer', 'codex')
  assert.match(await search(peer), /module_0\.rs/)
  await close(peer)

  const prior = statSync(file, { bigint: true })
  const source = readFileSync(file, 'utf8')
  renameSync(file, join(cwd, 'module_x.rs'))
  writeFileSync(file, source.replace(pattern, updated), { flag: 'wx' })
  utimesSync(file, modified, modified)
  const replacement = statSync(file, { bigint: true })
  assert.equal(replacement.size, prior.size)
  assert.equal(replacement.mtimeNs, prior.mtimeNs)

  const readers = [await start('peer', 'codex'), await start('direct', 'codex', '0')]
  const before = readOperations(readers)
  for (const [needle, expected] of [[pattern, 'module_x.rs'], [updated, 'module_0.rs']]) {
    const symbol = needle.slice(0, -2)
    const queries = [
      { type: 'text', pattern: needle, file_type: 'rs' },
      // Exclude fuzzy matches such as probe_10_17 while keeping both paths in scope.
      { type: 'symbol', pattern: symbol, file_type: 'rs', glob: 'module_?.rs' },
    ]
    const [shared, direct] = await Promise.all(readers.map(async client => {
      const response = await call(client, 'batch_search', { cwd, queries })
      const output = text(response)
      assert.ok(!response.isError, output)
      assert.doesNotMatch(output, /incomplete scan|truncated/)
      return output
    }))
    assert.equal(shared, direct)
    assert.ok(shared.includes('pub fn ' + needle + ' {}'), shared)
    assert.deepEqual(shared.match(/^module_\w+\.rs.*$/gm), [expected, expected + ':1: fn ' + symbol], shared)
  }
  const [reused, cold] = readOperations(readers).map((count, i) => count - before[i])
  assert.ok(reused < files && cold >= files, 'unchanged sources must reuse V3: ' + [reused, cold])
  await Promise.all(readers.map(close))
  assert.deepEqual(readFileSync(path), bytes)
})

test('independent hosts reuse a V3 generation and reject changed sources and damaged snapshots', options, async t => {
  const { cwd, file, close, search, snapshot, start, path, bytes } = await sharedFixture(t)
  const peer = await start('peer', 'codex')
  const disabled = await start('disabled', 'codex', '0')
  const readers = [peer, disabled]
  const before = readOperations(readers)
  const results = await Promise.all(readers.map(client => search(client)))
  assert.match(results[0], /module_0\.rs/)
  assert.equal(results[0], results[1])
  const [reused, cold] = readOperations(readers).map((v, i) => v - before[i])
  assert.ok(cold - reused >= files, 'V3 scoped reuse: ' + [reused, cold])
  await Promise.all(readers.map(close))
  assert.equal(snapshot('peer'), null)
  assert.deepEqual(readFileSync(path), bytes)
  const prior = statSync(file)
  writeFileSync(file, readFileSync(file, 'utf8').replace(pattern, updated))
  utimesSync(file, modified, modified)
  assert.equal(statSync(file).size, prior.size)
  assert.equal(statSync(file).mtimeMs, prior.mtimeMs)
  const restart = await start('restart', 'codex')
  assert.match(await search(restart, updated), /module_0\.rs/)
  assert.doesNotMatch(await search(restart), /module_0\.rs/)
  await close(restart)
  bytes[44] ^= 1
  writeFileSync(path, bytes)
  const damaged = await start('damaged', 'antigravity')
  assert.match(await search(damaged, updated), /module_0\.rs/)
  assert.doesNotMatch(await search(damaged), /module_0\.rs/)
  await close(damaged)
  assert.equal(existsSync(join(cwd, '.agyrs')), false)
})
