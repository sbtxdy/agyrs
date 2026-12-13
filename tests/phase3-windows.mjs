// Opt-in Windows benchmark. The single-server control shares a transport too,
// so it measures potential savings only, never session isolation or daemon readiness.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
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
    `ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process -Filter '${ids.map(id => `ProcessId=${id}`).join(' OR ')}' -ErrorAction Stop | Select-Object PrivatePageCount,ReadTransferCount)`
  ], { encoding: 'utf8', windowsHide: true }))
  assert.equal(values.length, clients.length)
  return {
    privateBytes: values.reduce((sum, value) => sum + Number(value.PrivatePageCount), 0),
    readBytes: values.reduce((sum, value) => sum + Number(value.ReadTransferCount), 0),
  }
}

async function snapshot(state) {
  const dir = join(state, 'plugin-data', 'index-cache')
  for (let attempt = 0; attempt < 100; attempt++) {
    const name = existsSync(dir) && readdirSync(dir).find(path => path.endsWith('.v1.bin'))
    if (name) {
      const bytes = readFileSync(join(dir, name))
      assert.equal(bytes.toString('ascii', 0, 8), 'AGYIC001')
      assert.equal(bytes.readUInt32LE(8), files)
      return { hash: createHash('sha256').update(bytes).digest('hex'), bytes: bytes.length }
    }
    await delay(50)
  }
  throw new Error(`Missing complete index snapshot in ${dir}`)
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
      const client = new NativeStdioMcpClient({ name: 'phase3-windows', version: '1' })
      clients.push(client)
      const cwd = roots[separate ? window : 0]
      const state = join(sandbox, mode, String(window))
      states.push(state)
      // Keep the workspace outside the child's temp tree even with a custom LOCALAPPDATA.
      const temp = join(state, 'temp')
      mkdirSync(temp, { recursive: true })
      const env = buildIsolatedEnv(state, { TEMP: temp, TMP: temp, AGYRS_WATCHER_IDLE_SECS: '180',
        AGYRS_LSP_DISABLE: '1', AGYRS_INDEX_DISK_CACHE: '1' })
      const connecting = client.connect({ command, args: ['mcp', '--workspace', cwd, '--profile', 'code', '--read-only'], cwd, env })
      client.proc.once('error', error => console.error(error.message))
      client.proc.stdin.on('error', error => console.error(error.message))
      await connecting
    }
    const before = counters(clients).privateBytes
    const coldMs = await Promise.all(windows.map(window => query(window, 0)))
    const snapshots = await Promise.all(states.map(snapshot))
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

try {
  const roots = windows.map(fixture)
  const same = await measure('same-root', roots)
  const different = await measure('different-roots', roots)
  const control = await measure('single-transport-control', roots)
  console.log(JSON.stringify({ command, files, same, different, control,
    privateReduction: 1 - control.privateBytes / same.privateBytes,
    warmP95Change: control.warmP95Ms / same.warmP95Ms - 1,
  }, null, 2))
} finally {
  rmSync(sandbox, { recursive: true, force: true, maxRetries: 5 })
}
