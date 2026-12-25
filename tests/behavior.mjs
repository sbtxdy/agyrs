// Each candidate is a test declaration, not evidence that it ran.
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { run } from 'node:test'
import { isDeepStrictEqual, parseArgs } from 'node:util'
import { fileURLToPath } from 'node:url'
import { parseToolManifest, readToolManifest } from '../scripts/hygiene/manifest.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))
const candidates = {
  atomic: ['unified/behavior', 'atomic edits preserve both files on conflict and failed verification'],
  revision: ['unified/edits', 'read then edit preserves mixed line endings and a newer manual edit'],
  filtered: ['unified/behavior', 'filtered success cannot resolve a previous failing test'],
  stale: ['unified/edits', 'verify_delta exposes incomplete test evidence consistently across CLI and MCP'],
  zero: ['unified/edits', 'inline verification and verify_delta count actual Node TAP cases across files'],
  range: ['unified/behavior', 'dedup requires the full requested range at the current revision'],
  cursor: ['unified/profiles', 'Codex dense pages preserve every line across the wire limit'],
  bytes: ['unified/execution', 'foreground handoff pages both Chinese output streams through the final error'],
  ranking: ['workflow-contracts', 'history ranking reads bilingual and literal queries from real task_context reports'],
  impact: ['unified/behavior', 'pinned impact separates aliased production and test callers from namesakes'],
  approval: ['unified/profiles', 'host profile aligns advertised and actual code and compact shell budgets'],
  fallback: ['unified/profiles', 'search and analysis distinguish lexical, static and partial results'],
  disabled: ['unified/behavior', 'disabled LSP refuses semantic writes without touching source'],
  scan: ['unified/behavior', 'skipped source makes diff impact scan explicitly incomplete'],
  retired: ['unified/profiles', 'retired job_write returns a migration hint'],
  migration: ['unified/behavior', 'retired analysis directs CLI and MCP callers to available replacements'],
}
const fileFor = source => join(root, 'tests', source + '.mjs')
const digest = path => createHash('sha256').update(readFileSync(path)).digest('hex')

async function execute(binary, ids = Object.keys(candidates), sha256 = digest(binary)) {
  const files = new Set()
  const byName = new Map()
  for (const id of ids) {
    const [source, name] = candidates[id]
    files.add(fileFor(source))
    byName.set(name, id)
  }
  const patterns = [...byName.keys()].map(name => new RegExp('^' + name.replace(/[.*+?^$()|[\]\\]/g, '\\$&') + '$'))
  // The existing unified fixtures resolve the binary once at module import.
  process.env.AGYRS_UNIFIED_BIN = binary
  process.env.AGYRS_SHELL_BIN = binary
  const cases = {}
  const errors = []
  const stream = run({ files: [...files], testNamePatterns: patterns, concurrency: 1 })
  for await (const { type, data } of stream) {
    if (type !== 'test:pass' && type !== 'test:fail') continue
    const id = byName.get(data.name)
    const error = data.details.error
    const cause = error?.cause ?? error
    if (!id || typeof data.file !== 'string' || resolve(data.file) !== fileFor(candidates[id][0])) {
      if (type === 'test:fail') errors.push(data.name + ': ' + cause?.message)
      continue
    }
    if (cases[id]) errors.push('duplicate test: ' + data.name)
    const skipped = typeof data.skip === 'string' || data.skip || typeof data.todo === 'string' || data.todo
    const status = skipped ? 'skipped' : type === 'test:pass' ? 'passed' : 'failed'
    cases[id] = { status, line: data.line, code: cause?.code, message: cause?.message }
  }
  for (const id of ids) {
    if (!cases[id]) errors.push('missing test: ' + id)
  }
  if (digest(binary) !== sha256) errors.push('binary changed during execution')
  return { binary, sha256, cases, errors }
}

function passed(result) {
  return !result.errors.length && Object.keys(result.cases).length > 0 &&
    Object.values(result.cases).every(row => row.status === 'passed')
}

async function measure(binary) {
  const sha256 = digest(binary)
  let manifest
  let manifestError
  try {
    manifest = readToolManifest(binary)
    parseToolManifest(manifest)
  } catch (error) {
    // Retain the raw manifest for comparison even if its format has changed.
    manifestError = error.message
  }
  const result = await execute(binary, Object.keys(candidates), sha256)
  if (manifestError) result.errors.push(manifestError)
  return { result, manifest }
}

async function compare(baseline, binary) {
  const { result: previous, manifest: before } = await measure(baseline)
  const { result: current, manifest: after } = await measure(binary)
  if (previous.sha256 === current.sha256) previous.errors.push('identical baseline and current binaries')
  const keys = new Set([...Object.keys(before ?? {}), ...Object.keys(after ?? {})])
  const manifestChanges = [...keys].filter(key => !isDeepStrictEqual(before?.[key], after?.[key]))
    .map(key => ({ key, before: before?.[key], after: after?.[key] }))
  const changes = []
  for (const id of Object.keys(candidates)) {
    const oldStatus = previous.cases[id]?.status ?? 'missing'
    const newStatus = current.cases[id]?.status ?? 'missing'
    if (oldStatus !== newStatus) changes.push({ id, before: oldStatus, after: newStatus })
  }
  const ok = passed(current) && passed(previous) && !manifestChanges.length
  return { baseline: previous, current, changes, manifestChanges, ok }
}

async function main() {
  const { values } = parseArgs({ options: {
    bin: { type: 'string' }, baseline: { type: 'string' }, mutate: { type: 'boolean' },
  } })
  if (values.mutate) {
    if (values.bin !== undefined || values.baseline !== undefined) {
      throw new Error('--mutate builds its own control. Run separately from --bin and --baseline.')
    }
    const { mutate } = await import('./behavior-mutations.mjs')
    return mutate(root, execute, passed)
  }
  const binary = resolve(values.bin ?? process.env.AGYRS_UNIFIED_BIN ?? join(root, 'target/release/agyrs.exe'))
  if (values.baseline !== undefined) return compare(resolve(values.baseline), binary)
  const current = await execute(binary)
  return { current, ok: passed(current) }
}

const report = await main()
console.log(JSON.stringify({ candidates, ...report }, null, 2))
if (!report.ok) process.exitCode = 1
