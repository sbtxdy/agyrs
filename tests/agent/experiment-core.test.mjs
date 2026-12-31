import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { parseEvents } from './events.mjs'
import { componentSummary } from './component-report.mjs'
import { experimentInvocation } from './experiment-hosts.mjs'
import { dispatchTasks } from './experiment.mjs'

test('Antigravity experiments register only the staged proxy and selected tools', () => {
  const surface = { names: ['read_slices'], eager: ['read_slices'] }
  const spec = { host: 'agy', agyBin: 'agy.exe', task: { prompt: 'fixture' }, comparison: true,
    surface, agyEager: surface.eager, cwd: 'work', state: 'state', exe: 'engine', plugins: { agy: {} } }
  const request = experimentInvocation({ ...spec, arm: { components: components(15) } })
  assert.equal(request.command, spec.agyBin)
  assert.deepEqual(request.pluginServer.args.slice(1), ['engine', 'work', 'state', 'agy', 'experiment'])
  assert.deepEqual(request.pluginServer.tools, { read_slices: { eager: true } })
  assert.ok(request.args.includes('--sandbox'))
  assert.deepEqual(JSON.parse(request.args[request.args.indexOf('--settings') + 1]).permissions.allow,
    ['mcp(agyrs_agyrs/read_slices)'])
  assert.equal(experimentInvocation({ ...spec, arm: { components: components(0) } }).pluginServer, undefined)
})

test('dispatch calibration requires the same observed command and its intended transport', () => {
  const [native, mcp, combined] = dispatchTasks()
  assert.deepEqual(native.files, mcp.files)
  assert.deepEqual(mcp.files, combined.files)
  const output = 'batch-257'
  const local = { operations: [{ name: 'command_execution', command: '"C:/tools/pwsh.exe" -Command "node fixture.mjs"', output }], evidence: [] }
  const remote = { operations: [{ name: 'exec', server: 'agyrs', parameters: { command: 'node fixture.mjs' }, output }],
    evidence: [{ kind: 'call', tool: 'exec', ok: true }] }
  assert.deepEqual(native.evidenceCheck(local), [])
  const pwsh = "\"C:/tools/pwsh.exe\" -NoProfile -Command 'node fixture.mjs'"
  const withCommand = command => native.evidenceCheck({ ...local, operations: [{ ...local.operations[0], command }] })
  assert.deepEqual(withCommand(pwsh), [])
  assert.ok(withCommand(pwsh + ' && extra').length)
  assert.ok(withCommand(pwsh.replace('pwsh.exe', 'other.exe')).length)
  assert.ok(native.evidenceCheck(remote).length)
  for (const task of [mcp, combined]) {
    assert.deepEqual(task.evidenceCheck(remote), [])
    assert.ok(task.evidenceCheck(local).length)
    assert.ok(task.evidenceCheck({ ...remote, evidence: [] }).length)
    assert.ok(task.evidenceCheck({ ...remote, operations: [...remote.operations, ...remote.operations] }).length)
  }
})
import { balancedOrder, codexBatches, components, digest, inside, scoreTrial, snapshot } from './experiment-core.mjs'

const usage = { input_tokens: 100, cached_input_tokens: 60, output_tokens: 5 }
const events = [
  { type: 'thread.started', thread_id: 'unique-session' },
  { type: 'item.completed', item: { type: 'agent_message', phase: 'final_answer', text: 'answer' } },
  { type: 'turn.completed', usage },
]
const task = { id: 'fixture', files: { 'one.txt': 'first' + String.fromCharCode(10) }, allowed: [], check: (_cwd, answer) => answer === 'answer' }
const native = { components: components(0), surface: { names: [], eager: [] } }
const source = { 'one.txt': digest('first' + String.fromCharCode(10)) }
const initial = { host: 'codex', task: task.id, cwd: process.cwd(), source, round: 1, arm: 'native' }
const outcome = { code: 0, timedOut: false, elapsedMs: 100, after: source, changes: [], inScope: true }
const score = overrides => scoreTrial({ initial, outcome, events, evidence: [], task, model: 'model', arm: native, ...overrides })

test('balanced experiment order keeps every pair and reverses the second block', () => {
  const order = balancedOrder(['one', 'two'], ['native', 'full'], 2, 18)
  assert.deepEqual(order, balancedOrder(['one', 'two'], ['native', 'full'], 2, 18))
  assert.deepEqual(order.slice(4).map(({ round, ...pair }) => pair), order.slice(0, 4).reverse().map(({ round, ...pair }) => pair))
  assert.equal(new Set(order.map(row => [row.round, row.task, row.arm].join('/'))).size, 8)
  assert.throws(() => balancedOrder(['one'], ['a', 'a'], 2, 0))
  assert.throws(() => balancedOrder(['one'], ['a'], 0, 0))
  assert.deepEqual(components(9), { mcp: true, sessionStart: false, otherHooks: false, skills: true })
})

test('snapshot hashes original BOM and line endings and contains special object keys', () => {
  const cwd = mkdtempSync(join(tmpdir(), 'agyrs-experiment-test-'))
  try {
    const bytes = Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from('value'), Buffer.from([13, 10])])
    writeFileSync(join(cwd, '__proto__'), bytes)
    assert.deepEqual(snapshot(cwd), { ['__proto__']: digest(bytes) })
    assert.equal(snapshot(cwd, 1).__proto__, null)
    assert.equal(inside(cwd, 'source/file'), true)
    assert.equal(inside(cwd, '../other'), false)
  } finally { rmSync(cwd, { recursive: true, force: true }) }
})

test('Codex wrapper counts separate missing nested operations from known MCP and native calls', () => {
  const batch = (id, children = []) => {
    const item = { id, type: 'tool_call', tool: 'exec' }
    return [{ type: 'item.started', item }, ...children, { type: 'item.completed', item }]
  }
  const mcp = { type: 'item.started', item: { type: 'mcp_tool_call' } }
  const shell = { type: 'item.completed', item: { type: 'command_execution' } }
  assert.deepEqual(codexBatches([...batch('a'), ...batch('b', [mcp, shell]), ...batch('c')]),
    { count: 3, withoutNestedOperation: 2, beforeFirstMcp: 1 })
  assert.deepEqual(codexBatches(batch('a')), { count: 1, withoutNestedOperation: 1, beforeFirstMcp: 0 })
  assert.equal(codexBatches(batch('a', batch('b'))), null)
  assert.equal(codexBatches(batch('a').slice(0, 1)), null)
})

test('Antigravity response count is independent of call count and ignores in-progress steps', () => {
  const host = 'agy'
  const step = state => ({ step_update: { step_type: 'agent_response', state, usage: {
    input_tokens: 100, output_tokens: 2, cache_read_tokens: 50,
  } } })
  const result = score({ initial: { ...initial, host }, events: [
    { event: 'init', conversation_id: 's', init: { model: 'model', cwd: initial.cwd } },
    step('RUNNING'), step('DONE'), step('DONE'),
    { event: 'result', result: { conversation_id: 's', status: 'SUCCESS', response: 'answer', usage: {
      input_tokens: 200, output_tokens: 4, cache_read_tokens: 100,
    } } },
  ] })
  assert.equal(result.ok, true)
  assert.equal(result.responses, 2)
  assert.equal(result.calls, 0)
})
test('native scoring checks all file hashes, answer, identity and forbidden capabilities', () => {
  assert.equal(score().ok, true)
  assert.equal(score({ initial: { ...initial, source: { 'one.txt': 'wrong' } } }).valid, false)
  const changed = { ...outcome, after: { ...source, 'other.txt': digest('extra') }, changes: ['other.txt'], inScope: false }
  assert.equal(score({ outcome: changed }).ok, false)
  assert.equal(score({ outcome: { ...outcome, timedOut: true } }).valid, false)
  const net = [...events.slice(0, 1), { type: 'item.completed', item: { type: 'web_search_call' } }, ...events.slice(1)]
  assert.equal(score({ events: net }).valid, false)
  assert.equal(score({ evidence: [{ kind: 'ipc', pid: 1 }] }).valid, false)
})

test('proxy evidence proves the advertised tools, session and successful host calls', () => {
  const arm = { components: components(1), surface: { names: ['read_slices'], eager: [] } }
  const item = { type: 'item.completed', item: { type: 'mcp_tool_call', server: 'agyrs', tool: 'read_slices', arguments: {}, result: { content: [] } } }
  const evidence = [
    { kind: 'list', tools: ['read_slices'], eager: [], schemaBytes: 1 },
    { kind: 'ipc', pid: 20 },
    { kind: 'call', tool: 'read_slices', ok: true, parameters: { slices: [{ path: 'one.txt' }, { path: 'two.txt', symbols: ['one', 'two'] }] } },
  ]
  const spec = { arm, evidence, events: [events[0], item, ...events.slice(1)] }
  assert.equal(score(spec).ok, true)
  assert.deepEqual(score(spec).reading, { calls: 1, slices: 2, selectors: 3, single: 0 })
  assert.equal(score({ ...spec, evidence: evidence.slice(1) }).valid, false)
  assert.equal(score({ ...spec, evidence: evidence.slice(0, 2) }).valid, false)
})

test('intermediate capability checks cannot be replaced with a correct final answer', () => {
  assert.equal(score({ task: { ...task, evidenceCheck: () => ['Missing intermediate state'] } }).ok, false)
  assert.equal(score({ task: { ...task, evidenceCheck: () => false } }).ok, false)
})

test('retain native Codex structured receipts and Antigravity failure text for rollback evidence', () => {
  const codex = parseEvents([{ type: 'item.completed', item: {
    type: 'mcp_tool_call', server: 'agyrs', tool: 'apply_edits', arguments: { edits: [] },
    result: { content: [{ text: 'See structuredContent.text' }], structured_content: { text: 'verified' } },
  } }], { host: 'codex', task }).operations[0]
  assert.equal(codex.output, 'verified')
  assert.deepEqual(codex.parameters, { edits: [] })
  const agy = parseEvents([{ step_update: { step_type: 'tool', tool_name: 'mcp_agyrs_agyrs_apply_edits', state: 'ERROR',
    tool_info: { parameters: { edits: [] }, error: { type: 'TOOL_ERROR', message: 'rolled back' } } } }],
  { host: 'agy', service: 'agyrs_agyrs', task }).operations[0]
  assert.equal(agy.failed, true)
  assert.equal(agy.output, 'rolled back')
  assert.deepEqual(agy.parameters, { edits: [] })
})

test('the plugin with four disabled components is a distinct baseline and never another native observation', () => {
  const rows = Array.from({ length: 16 }, (_, mask) => ({ host: 'codex', task: 't', arm: mask ? 'c' + mask : 'native',
    round: 1, mask, valid: true, ok: true, elapsedMs: 1000, calls: 1, usage: { input: 100 + mask, cached: 0, output: 0 } }))
  const empty = { ...rows[0], arm: 'empty', mask: undefined, usage: { input: 105, cached: 0, output: 0 } }
  const plan = { tasks: ['t'], rounds: 1, seed: 17, arms: { codex: [{ id: 'empty' }] } }
  const result = componentSummary([...rows, empty], plan)
  assert.equal(result.complete, true)
  assert.equal(result.overall.groups[0].perAttempt.weighted, 100)
  assert.equal(result.pluginOffBaseline.overall.groups[0].perAttempt.weighted, 105)
  assert.equal(componentSummary(rows, plan).complete, false)
  const single = componentSummary(rows.map(row => ({ ...row, host: 'agy' })), { ...plan, arms: { agy: [] } })
  assert.equal(single.complete, true)
  assert.equal(single.pluginOffBaseline, undefined)
})
