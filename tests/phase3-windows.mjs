// Opt-in Windows benchmark. The single-server control shares a transport too,
// so it measures potential savings only, never session isolation or daemon readiness.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { buildIsolatedEnv } from './sandbox-env.mjs'
import { NativeStdioMcpClient } from './shell-blackbox/client.mjs'

const command = resolve(process.env.AGYRS_UNIFIED_BIN || 'target/release/agyrs.exe')
assert.ok(existsSync(command), `Build agyrs or set AGYRS_UNIFIED_BIN before measuring: ${command}`)
const sandbox = mkdtempSync(join(process.env.LOCALAPPDATA, 'agyrs-three-windows-'))
const windows = [0, 1, 2]
const files = 400
const rounds = 40

function fixture(id) {
  const root = join(sandbox, `repo-${id}`)
  mkdirSync(join(root, '.git'), { recursive: true })
  for (let file = 0; file < files; file++) {
    const lines = Array.from({ length: 120 }, (_, line) =>
      `pub fn probe_${id}_${file}_${line}() -> usize { ${line * files + file} }\n`)
    writeFileSync(join(root, `module_${file}.rs`), lines.join(''))
  }
  return root
}

function counters(clients) {
  const ids = clients.map(client => client.proc.pid)
  const values = JSON.parse(execFileSync('pwsh', ['-NoProfile', '-Command',
    `ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process -Filter '${ids.map(id => `ProcessId=${id}`).join(' OR ')}' -ErrorAction Stop | Select-Object PrivatePageCount,ReadTransferCount,ReadOperationCount)`
  ], { encoding: 'utf8', windowsHide: true }))
  assert.equal(values.length, clients.length)
  return {
    privateBytes: values.reduce((sum, value) => sum + Number(value.PrivatePageCount), 0),
    readBytes: values.reduce((sum, value) => sum + Number(value.ReadTransferCount), 0),
    readOperations: values.reduce((sum, value) => sum + Number(value.ReadOperationCount), 0),
  }
}

async function snapshot(state, count = files) {
  const dir = join(state, 'plugin-data', 'index-cache')
  for (let attempt = 0; attempt < 100; attempt++) {
    const name = existsSync(dir) && readdirSync(dir).find(path => path.endsWith('.v2.bin'))
    if (name) {
      const bytes = readFileSync(join(dir, name))
      assert.equal(bytes.toString('ascii', 0, 8), 'AGYIC002')
      assert.equal(bytes.readUInt32LE(8), count)
      return { hash: createHash('sha256').update(bytes).digest('hex'), bytes: bytes.length,
        mtime: statSync(join(dir, name), { bigint: true }).mtimeNs }
    }
    await delay(50)
  }
  throw new Error(`Missing complete index snapshot in ${dir}`)
}

async function openWindow(clients, cwd, state, pluginData = join(state, 'plugin-data'), diskCache = '1') {
  const client = new NativeStdioMcpClient({ name: 'phase3-windows', version: '1' })
  clients.push(client)
  // Keep temp directories, transports and IPC discovery independent in all modes.
  const temp = join(state, 'temp')
  mkdirSync(temp, { recursive: true })
  const env = buildIsolatedEnv(state, { TEMP: temp, TMP: temp, AGYRS_WATCHER_IDLE_SECS: '180',
    AGYRS_LSP_DISABLE: '1', AGYRS_HOT_RELOAD: '0', AGYRS_INDEX_DISK_CACHE: diskCache,
    AGYRS_PLUGIN_DATA: pluginData, PLUGIN_DATA: pluginData })
  const connecting = client.connect({ command, args: ['mcp', '--workspace', cwd, '--profile', 'code', '--read-only'], cwd, env })
  client.proc.once('error', error => console.error(error.message))
  client.proc.stdin.on('error', error => console.error(error.message))
  await connecting
  return client
}

async function measure(mode, roots) {
  const clients = []
  const states = []
  const separate = mode === 'different-roots'
  const shared = mode === 'single-transport-control'
  async function query(window, round) {
    const id = separate ? window : 0
    const file = (round * 17 + window) % files
    const pattern = `probe_${id}_${file}_17()`
    const started = performance.now()
    const response = await clients[shared ? 0 : window].callTool({
      name: 'batch_search', arguments: { cwd: roots[id], queries: [{ type: 'text', pattern }] },
    })
    const elapsed = performance.now() - started
    const text = response.content.map(item => item.text).join('\n')
    assert.ok(!response.isError && text.includes(`module_${file}.rs`) && text.includes(pattern), text)
    return elapsed
  }
  try {
    for (const window of shared ? [0] : windows) {
      const cwd = roots[separate ? window : 0]
      const state = join(sandbox, mode, String(window))
      states.push(state)
      await openWindow(clients, cwd, state)
    }
    const before = counters(clients).privateBytes
    const coldMs = await Promise.all(windows.map(window => query(window, 0)))
    const snapshots = await Promise.all(states.map(state => snapshot(state)))
    const uniqueSnapshots = new Map(snapshots.map(item => [item.hash, item.bytes]))
    assert.equal(uniqueSnapshots.size, separate ? 3 : 1)
    const startReads = counters(clients).readBytes
    const samples = []
    for (let round = 1; round <= rounds; round++) {
      samples.push(...await Promise.all(windows.map(window => query(window, round))))
    }
    const end = counters(clients)
    const after = end.privateBytes
    const warmReadBytes = end.readBytes - startReads
    // IO counters include pipe traffic. Even one full reread per round invalidates this run.
    assert.ok(warmReadBytes >= 0 && warmReadBytes < rounds * snapshots[0].bytes,
      `Unexpected warm IO (${warmReadBytes} bytes), check watcher availability`)
    samples.sort((a, b) => a - b)
    return {
      mode, processes: clients.length, before, privateBytes: after, growth: after - before,
      duplicateDiskBytes: snapshots.reduce((sum, item) => sum + item.bytes, 0)
        - [...uniqueSnapshots.values()].reduce((sum, bytes) => sum + bytes, 0),
      coldMs, warmReadBytes, samples: samples.length, warmP95Ms: samples[Math.ceil(samples.length * 0.95) - 1],
    }
  } finally {
    await Promise.all(clients.map(client => client.close()))
  }
}

// Compare two cold scoped readers with identical requests. Only one can see the
// first process's full snapshot. IO counters include pipe traffic and metadata.
async function scopedReaders(cwd) {
  const clients = []
  const state = join(sandbox, 'published')
  const pluginData = join(state, 'plugin-data')
  const path = join(cwd, 'module_0.rs')
  const pattern = 'probe_0_0_17()'
  const updated = 'fresh_0_0_17()'
  const modified = 1600000000
  utimesSync(path, modified, modified)
  writeFileSync(join(cwd, 'outside.txt'), pattern)
  async function search(client, needle, scoped = true) {
    const query = { type: 'text', pattern: needle }
    if (scoped) query.file_type = 'rs'
    const result = await client.callTool({ name: 'batch_search', arguments: { cwd, queries: [query] } })
    const text = result.content.map(item => item.text).join('\n')
    assert.ok(!result.isError, text)
    if (scoped) assert.ok(!text.includes('outside.txt'), text)
    return text
  }
  async function cold(client, needle) {
    const before = counters([client])
    const start = performance.now()
    const text = await search(client, needle)
    const ms = performance.now() - start
    assert.ok(text.includes('module_0.rs') && text.includes(needle), text)
    const after = counters([client])
    return { text, stats: { ms, readOperations: after.readOperations - before.readOperations,
      readBytes: after.readBytes - before.readBytes } }
  }
  async function waitForChange(client) {
    const start = performance.now()
    do {
      const text = await search(client, updated)
      if (text.includes('module_0.rs') && text.includes(updated)) {
        assert.ok(!(await search(client, pattern)).includes('module_0.rs'))
        return performance.now() - start
      }
      await delay(20)
    } while (performance.now() - start < 5000)
    assert.fail('Watcher did not surface the same-size edit with restored mtime')
  }
  try {
    const seed = await openWindow(clients, cwd, state, pluginData, null)
    assert.match(await search(seed, pattern, false), /outside\.txt/)
    const saved = await snapshot(state, files + 1)
    // With the flag unset, a full query publishes but a scoped reader avoids
    // the full-snapshot checksum cost even when it can see the shared storage.
    const defaultPeer = await openWindow(clients, cwd, join(sandbox, 'default'), pluginData, null)
    const baseline = await cold(defaultPeer, pattern)
    assert.ok(baseline.stats.readOperations >= files, 'Default scoped queries should read sources')
    await clients.pop().close()
    // With the flag set to 0, full queries must not write a snapshot and scoped readers must not reuse one.
    const disabledState = join(sandbox, 'disabled-write')
    const disabledFull = await openWindow(clients, cwd, disabledState, join(disabledState, 'plugin-data'), '0')
    assert.match(await search(disabledFull, pattern, false), /outside\.txt/)
    await clients.pop().close()
    const disabledDir = join(disabledState, 'plugin-data', 'index-cache')
    const disabledSnapshots = existsSync(disabledDir)
      ? readdirSync(disabledDir).filter(name => name.endsWith('.v2.bin'))
      : []
    assert.equal(disabledSnapshots.length, 0, 'AGYRS_INDEX_DISK_CACHE=0 must not publish a snapshot')
    const disabledPeer = await openWindow(clients, cwd, join(sandbox, 'disabled-read'), pluginData, '0')
    const disabled = await cold(disabledPeer, pattern)
    assert.equal(disabled.text, baseline.text)
    assert.ok(disabled.stats.readOperations >= files, 'AGYRS_INDEX_DISK_CACHE=0 must read sources directly')
    assert.deepEqual(await snapshot(state, files + 1), saved)
    await clients.pop().close()
    const trials = []
    for (let round = 0; round < 3; round++) {
      const peer = await openWindow(clients, cwd, join(sandbox, `peer-${round}`), pluginData)
      const control = await openWindow(clients, cwd, join(sandbox, `isolated-${round}`))
      const [shared, isolated] = round % 2 === 0
        ? [await cold(peer, pattern), await cold(control, pattern)]
        : [await cold(control, pattern), await cold(peer, pattern)].reverse()
      assert.equal(shared.text, isolated.text)
      assert.equal(shared.text, baseline.text)
      assert.deepEqual(await snapshot(state, files + 1), saved)
      const savedReads = isolated.stats.readOperations - shared.stats.readOperations
      assert.ok(savedReads >= files, `Expected fewer source reads, observed delta ${savedReads}`)
      trials.push({ shared: shared.stats, isolated: isolated.stats, savedReads })
      if (round < 2) await Promise.all(clients.splice(1).map(client => client.close()))
    }
    writeFileSync(path, readFileSync(path, 'utf8').replace(pattern, updated))
    utimesSync(path, modified, modified)
    const visibilityMs = await Promise.all(clients.map(waitForChange))
    await Promise.all(clients.splice(0).map(client => client.close()))
    assert.deepEqual(await snapshot(state, files + 1), saved)
    const restarted = await openWindow(clients, cwd, join(sandbox, 'restart'), pluginData)
    const refreshed = await cold(restarted, updated)
    assert.ok(!(await search(restarted, pattern)).includes('module_0.rs'))
    assert.ok(refreshed.stats.readOperations < files, 'Unchanged files should still reuse the snapshot')
    return { snapshotBytes: saved.bytes, defaultScoped: baseline.stats, disabledScoped: disabled.stats, trials, visibilityMs, restarted: refreshed.stats }
  } finally {
    await Promise.all(clients.map(client => client.close()))
  }
}

try {
  const roots = windows.map(fixture)
  const same = await measure('same-root', roots)
  const different = await measure('different-roots', roots)
  const control = await measure('single-transport-control', roots)
  const scoped = await scopedReaders(roots[0])
  console.log(JSON.stringify({ command, files, same, different, control, scoped,
    privateReduction: 1 - control.privateBytes / same.privateBytes,
    warmP95Change: control.warmP95Ms / same.warmP95Ms - 1,
  }, null, 2))
} finally {
  rmSync(sandbox, { recursive: true, force: true, maxRetries: 5 })
}
