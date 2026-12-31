import { createHash } from 'node:crypto'
import { lstatSync, readFileSync, readdirSync } from 'node:fs'
import { isAbsolute, join, relative, resolve, sep } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { parseEvents } from './events.mjs'
import { verifyRepositoryTask } from './repositories.mjs'
import { verifyNativeLogs } from './experiment-logs.mjs'

export const digest = data => createHash('sha256').update(data).digest('hex')
export const readJson = path => JSON.parse(readFileSync(path, 'utf8'))
export const readLines = path => readFileSync(path, 'utf8').split(String.fromCharCode(10)).filter(line => line.trim()).map(JSON.parse)
export const factors = ['mcp', 'sessionStart', 'otherHooks', 'skills']
export const components = mask => Object.fromEntries(factors.map((name, bit) => [name, Boolean(mask & 1 << bit)]))

export function balancedOrder(tasks, arms, rounds, seed) {
  if (!Number.isSafeInteger(rounds) || rounds < 1 || !Number.isInteger(seed) || seed >>> 0 !== seed ||
      !tasks.length || !arms.length || new Set(tasks).size !== tasks.length || new Set(arms).size !== arms.length) {
    throw new Error('Expected unique tasks and arms, positive rounds and a uint32 seed')
  }
  const pairs = tasks.flatMap(task => arms.map(arm => ({ task, arm })))
  const order = []
  for (let round = 1; round <= rounds; round++) {
    if (round % 2) {
      for (let i = pairs.length - 1; i > 0; i--) {
        seed = (Math.imul(1664525, seed) + 1013904223) >>> 0
        const j = Math.floor(seed / 2 ** 32 * (i + 1))
        const swap = pairs[i]
        pairs[i] = pairs[j]
        pairs[j] = swap
      }
    } else pairs.reverse()
    order.push(...pairs.map(pair => ({ round, ...pair })))
  }
  return order
}

export function snapshot(cwd, maxBytes = 4 * 1024 * 1024) {
  const files = Object.create(null)
  function visit(dir) {
    for (const entry of readdirSync(join(cwd, dir), { withFileTypes: true })) {
      const key = dir ? dir + '/' + entry.name : entry.name
      const path = join(cwd, key)
      const stat = lstatSync(path)
      if (stat.isDirectory() && !stat.isSymbolicLink()) visit(key)
      else files[key] = stat.isFile() && stat.size <= maxBytes ? digest(readFileSync(path)) : null
    }
  }
  visit('')
  return { ...files }
}

export function inside(cwd, path) {
  const rel = relative(cwd, resolve(cwd, path))
  return !isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + sep)
}

// Codex emits an outer Code Mode item even when the CLI exposes no inner operation.
// The event does not reveal its JavaScript or establish a one-to-one mapping to model requests.
export function codexBatches(events) {
  let active, firstMcp = Infinity, count = 0, empty = 0, before = 0
  for (const [index, { type, item }] of events.entries()) {
    if (!item) continue
    if (item.type === 'mcp_tool_call') firstMcp = Math.min(index, firstMcp)
    if (item.type !== 'tool_call' || item.tool !== 'exec') {
      if (active && !['agent_message', 'reasoning', 'todo_list'].includes(item.type)) active.inner = true
      continue
    }
    if (type === 'item.started') {
      if (active || !item.id) return null
      active = { id: item.id, inner: false }
    } else if (type === 'item.completed') {
      if (!active || active.id !== item.id) return null
      count++
      if (!active.inner) {
        empty++
        if (index < firstMcp) before++
      }
      active = null
    }
  }
  return active ? null : { count, withoutNestedOperation: empty, beforeFirstMcp: firstMcp < Infinity ? before : 0 }
}
export function scoreTrial({ initial, outcome, events, evidence, task, model, arm, profile, repository, plugins }) {
  const errors = []
  const expected = repository?.source ?? Object.fromEntries(Object.entries(task.files).map(([path, text]) => [path, digest(text)]))
  if (!isDeepStrictEqual(initial.source, expected)) errors.push('Fixture mismatch')
  const service = initial.host === 'agy' ? 'agyrs_agyrs' : 'agyrs'
  const { operations, answer, ...stats } = parseEvents(events, { host: initial.host, model, cwd: initial.cwd, task, service })
  const nativeReads = initial.host === 'agy' && task.expectedNativeLogHash
    ? verifyNativeLogs(operations, stats.session, profile, outcome.nativeLogs, task.expectedNativeLogHash) : new Map()
  const calls = evidence.filter(row => row.kind === 'call')
  const catalogs = evidence.filter(row => row.kind === 'list')
  const ipc = evidence.filter(row => row.kind === 'ipc')
  if (arm.components.mcp) {
    if (!catalogs.length || catalogs.some(row => !isDeepStrictEqual(row.tools, arm.surface.names) ||
        !isDeepStrictEqual(row.eager, arm.surface.eager) || !Number.isSafeInteger(row.schemaBytes) || row.schemaBytes <= 0)) {
      errors.push('Missing or incorrect MCP catalog')
    }
    if (ipc.length !== 1 || !Number.isSafeInteger(ipc[0].pid) || ipc[0].pid <= 0) errors.push('Missing or ambiguous IPC registration')
  } else if (evidence.length || operations.some(op => op.server)) errors.push('MCP in disabled component')
  if (operations.some(op => op.server && op.server !== service)) errors.push('Unexpected MCP service')
  if (operations.some(op => /\bagyrs(?:\.exe)?(?=["'\s]|$)/i.test(op.command ?? ''))) errors.push('Direct agyrs CLI use')
  if (calls.some(call => call.ok && !arm.surface.names.includes(call.tool))) errors.push('Disabled call succeeded')
  const key = item => [item.tool ?? item.name, item.action].join('/')
  if (!isDeepStrictEqual(operations.filter(op => op.server === service && !op.failed).map(key).sort(),
      calls.filter(call => call.ok).map(key).sort())) errors.push('MCP success evidence mismatch')
  const generated = new Map()
  for (const call of calls) {
    for (const read of call.generatedReads ?? []) {
      if (call.tool !== 'read_slices' || !isDeepStrictEqual(generated.get(read.path), read)) errors.push('Unregistered spill read')
    }
    for (const file of call.generatedFiles ?? []) {
      if (!call.ok || call.tool !== 'read_slices' || file.enginePid !== ipc[0]?.pid || generated.has(file.path) ||
          !/^[a-f0-9]{64}$/.test(file.sha256) || !call.output?.includes(file.path)) errors.push('Invalid spill registration')
      generated.set(file.path, file)
    }
  }
  const allowed = task.allowed ?? []
  const changes = [...new Set([...Object.keys(initial.source), ...Object.keys(outcome.after)])]
    .filter(path => initial.source[path] !== outcome.after[path])
  const inScope = changes.every(path => allowed.includes(path) && outcome.after[path] != null)
  if (!isDeepStrictEqual(changes.sort(), [...outcome.changes].sort()) || inScope !== outcome.inScope) errors.push('Inconsistent edit receipt')
  const timeout = stats.printTimeout && outcome.code === 3 && stats.usage
  if (!stats.session || !timeout && (!stats.completed || outcome.code !== 0) || outcome.timedOut) errors.push('Incomplete host run')
  for (const op of operations) {
    if (['web_search', 'web_search_call', 'search_web', 'read_url_content', 'invoke_subagent', 'collab_tool_call', 'open_browser_url', 'browser_subagent'].includes(op.name)) {
      errors.push('Unexpected network or delegated operation')
    }
    if (op.failed) continue
    const paths = (op.changes ?? []).map(change => change.path)
    for (const [key, value] of Object.entries(op.parameters ?? {})) {
      if (/(?:paths?|directory|folder|cwd)$/i.test(key)) {
        for (const path of [value].flat()) if (typeof path === 'string') paths.push(path)
      }
    }
    for (const path of paths) {
      if (['file_change', 'edit_file', 'write_file'].includes(op.name) &&
          !allowed.includes(relative(initial.cwd, resolve(initial.cwd, path)).split(sep).join('/'))) errors.push('Unexpected edit target')
      if (inside(initial.cwd, path)) continue
      if (nativeReads.get(op) === path) continue
      const permitted = initial.host === 'agy' && op.name === 'read_file' && arm.components.mcp && (
        arm.surface.names.some(name => !relative(join(profile, '.gemini/antigravity-cli/mcp/agyrs_agyrs', name + '.json'), resolve(initial.cwd, path))) ||
        Object.keys(plugins.agy.files).some(name => (name.startsWith('skills/') || name === 'rules/AGENTS.md') &&
          !relative(join(plugins.agy.target, name), resolve(initial.cwd, path))) ||
        (!relative(join(profile, '.gemini/antigravity-cli/mcp/agyrs_agyrs/instructions.md'), resolve(initial.cwd, path)) &&
          catalogs.some(row => digest(row.instructions ?? '') === outcome.instructionsHash)))
      if (!permitted) errors.push('Unexpected external file access')
    }
  }
  let passed = repository ? verifyRepositoryTask(task, repository, initial.source, outcome.after, answer)
    : allowed.length ? outcome.editPassed === true : task.check(initial.cwd, answer)
  const finalMatches = passed && inScope
  const evidenceErrors = task.evidenceCheck?.({ operations, evidence, initial, outcome, answer, components: arm.components }) ?? []
  if (evidenceErrors === false || Array.isArray(evidenceErrors) && evidenceErrors.length) passed = false
  const batches = calls.filter(call => call.tool === 'read_slices').map(call => call.parameters?.slices).filter(Array.isArray)
  const selectors = slice => Array.isArray(slice.symbols) ? slice.symbols.length : 1
  return {
    host: initial.host, task: task.id, category: task.category ?? (task.repo ? 'repository' : 'small'), arm: initial.arm,
    ...(arm.mask !== undefined && { mask: arm.mask }), round: initial.round, ...stats, elapsedMs: outcome.elapsedMs,
    valid: !errors.length, errors: [...new Set(errors)], finalMatches, passed, inScope, changes,
    ok: stats.completed && passed && inScope && !stats.denied && !errors.length,
    ...(initial.host === 'codex' ? { codeMode: codexBatches(events) } : {
      responses: events.filter(e => e.step_update?.step_type === 'agent_response' && e.step_update.state === 'DONE').length,
    }),
    evidenceErrors, bench: calls, schemaBytes: catalogs[0]?.schemaBytes ?? 0,
    instructionsBytes: Buffer.byteLength(catalogs[0]?.instructions ?? ''),
    readingBytes: calls.filter(call => call.tool === 'read_slices').reduce((total, call) => total + (call.outputBytes ?? 0), 0),
    mcpBytes: calls.reduce((total, call) => total + (call.outputBytes ?? 0), 0),
    reading: { calls: batches.length, slices: batches.reduce((n, batch) => n + batch.length, 0),
      selectors: batches.reduce((n, batch) => n + batch.reduce((m, slice) => m + selectors(slice), 0), 0),
      single: batches.filter(batch => batch.reduce((n, slice) => n + selectors(slice), 0) === 1).length },
    approvalBlocks: (stats.denied ?? 0) + operations.filter(op => op.approvalBlocked).length + calls.filter(call => call.approvalBlocked).length,
  }
}
