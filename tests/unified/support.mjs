import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { loadToolManifest } from '../../scripts/hygiene/manifest.mjs'

export const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
export const executable = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target/release/agyrs.exe'))
export const options = { timeout: 45_000 }
export const original = 'original\n'
export const edited = 'edited\n'
export const FULL_TOOLS_ARG = ['--tools', loadToolManifest(executable).allTools.join(',')]

export async function connect(testContext, extraArgs = [], workspaceParent = tmpdir(), envOverrides = {}, clientName = 'unified-cross-engine') {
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
      // Commands verified by the child server run independent Node test suites.
      NODE_TEST_CONTEXT: null,
      ...envOverrides,
    }),
  })
  return { client, dir, state, pluginData: join(state, 'plugin-data'), audit: join(state, 'agyrs-shell', 'audit.jsonl') }
}

export function editRequest(dir, extra = {}) {
  return {
    cwd: dir,
    edits: [{ path: 'subject.txt', hunks: [{ target: 'original', replacement: 'edited' }] }],
    ...extra,
  }
}

export function call(client, name, args) {
  return client.callTool({ name, arguments: args })
}

// The client normally uses numeric IDs. Capture the unmodified JSON-RPC response line.
export async function callWithId(client, id, name, args, limit, version = '2026-07-28') {
  const params = {
    _meta: { 'io.modelcontextprotocol/protocolVersion': version },
    name, arguments: args,
  }
  const reply = once(client.rl, 'line', { signal: AbortSignal.timeout(15000) })
  client.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method: 'tools/call', params }) + '\n')
  const [line] = await reply
  const bytes = Buffer.byteLength(line)
  assert.ok(bytes <= limit, version + ' used ' + bytes + ' bytes on the wire, limit ' + limit)
  const frame = JSON.parse(line)
  if (frame.result) {
    assert.equal(frame.id, id)
    assert.equal(frame.result.resultType, version === '2026-07-28' ? 'complete' : undefined)
  }
  return frame
}

export function text(result) {
  return result.content.map(entry => entry.text || '').join('\n')
}

export async function shell(client, name, args) {
  const result = await call(client, name, args)
  assert.equal(Boolean(result.isError), false, text(result))
  return result.structuredContent || JSON.parse(text(result))
}

export async function until(check, budget, label) {
  const stop = performance.now() + budget
  for (;;) {
    const found = check()
    if (found) return found
    assert.ok(performance.now() < stop, label)
    await delay(10)
  }
}

export function readPids(dir) {
  try { return JSON.parse(readFileSync(join(dir, 'pids.json'), 'utf8')) } catch { return null }
}

export function pidAlive(pid) {
  try {
    process.kill(pid, 0)
    return true
  } catch (err) {
    if (err.code === 'ESRCH') return false
    throw err
  }
}

export function createTreeFixture(dir) {
  writeFileSync(join(dir, 'tree.cjs'), [
    "const fs = require('node:fs')",
    "const { spawn } = require('node:child_process')",
    "const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 60000)'], { stdio: 'ignore', windowsHide: true })",
    "child.once('spawn', () => fs.writeFileSync('pids.json', JSON.stringify([process.pid, child.pid])))",
    "setInterval(() => {}, 60000)",
  ].join('\n'))
}

export async function trackedFixture(t, args = []) {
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
