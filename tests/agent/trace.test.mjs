import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { parseEvents } from './events.mjs'
import { tasks } from './fixtures.mjs'
import { surfaceTasks } from './surface-tasks.mjs'
import { promptFor, registration, resetBenchHelp, tools } from './hosts.mjs'
import { report, score } from './trace.mjs'

const cwd = process.cwd()
const model = 'test-model'
const policy = tasks.find(task => task.id === 'dedup')
const eta = tasks.find(task => task.id === 'eta')
function hashes(task) {
  return Object.fromEntries(Object.entries(task.files).map(([name, file]) =>
    [name, createHash('sha256').update(file).digest('hex')]))
}
const source = hashes(policy)
const initial = { host: 'codex', group: 'no-dedup', task: policy.id, cwd, round: 1, source, before: source }
const outcome = { code: 0, inScope: true, timedOut: false, elapsedMs: 1 }
const catalog = { kind: 'list', tools, capabilities: ['task_context', 'pack_context', 'semantic_refs'] }
const answer = '{"changed":false,"delays":[0,3,9,27,81,120]}'
const read = { type: 'command_execution', exit_code: 0, aggregated_output: policy.files['policy.py'].split('\n').slice(1).join('\n') }

function codex(items) {
  return [
    { type: 'thread.started', thread_id: 'trial' },
    ...items.map(item => ({ type: 'item.completed', item })),
    { type: 'item.completed', item: { type: 'agent_message', phase: 'final_answer', text: answer } },
    { type: 'turn.completed', usage: {
      input_tokens: 100, cached_input_tokens: 80, output_tokens: 15, reasoning_output_tokens: 10,
    } },
  ]
}

function agy() {
  return [
    { event: 'init', conversation_id: 'trial', init: { model, cwd } },
    ...['ACTIVE', 'DONE'].map(state => ({ event: 'step_update', step_update: {
      step_type: 'tool', state, tool_name: 'read_file',
      tool_info: { parameters: { Path: join(cwd, 'policy.py'), StartLine: 2, EndLine: 13 }, output: '13 lines, 241 bytes' },
    } })),
    { event: 'result', result: {
      conversation_id: 'trial', status: 'SUCCESS', response: answer,
      usage: { input_tokens: 20, cache_read_tokens: 80, total_tokens: 35, output_tokens: 15, thinking_tokens: 10 },
    } },
  ]
}

test('surface replay checks registered tools independently of edits and terminal denials', () => {
  const task = surfaceTasks.find(t => t.id === 'windows_bom')
  const source = hashes(task)
  const trial = { ...initial, task: task.id, group: 'exec', source, before: source,
    surface: { names: ['exec'], allowed: task.allowed } }
  const list = { kind: 'list', tools: ['exec'], schemaBytes: 321, instructions: 'run' }
  const result = { ...outcome, editPassed: true }
  const edit = { type: 'file_change', changes: [{ path: task.allowed[0] }] }
  const row = score(trial, result, codex([edit]), [list], model)
  assert.equal(row.ok, true)
  const fallback = score(trial, result, codex([
    { type: 'mcp_tool_call', tool: 'exec', server: 'bench', status: 'failed',
      error: { message: 'MCP tool call requires approval, but approval policy is never' } }, edit,
  ]), [list], model)
  assert.equal(fallback.approvalBlocks, 1)
  assert.equal(fallback.ok, true)
  assert.equal(fallback.exposed, false)
  assert.equal(row.schemaBytes, 321)
  assert.equal(row.instructionsBytes, 3)
  assert.equal(score(trial, result, codex([edit]), [catalog], model).valid, false)
  assert.equal(score(trial, outcome, codex([edit]), [list], model).ok, false)
  assert.equal(score(trial, result, codex([{ ...edit, changes: [{ path: 'extra.txt' }] }]), [list], model).valid, false)
  const events = agy()
  events.at(-1).result.denied_actions = [{ action: 'command' }]
  const denied = score({ ...trial, host: 'agy', group: 'native', surface: { names: [], allowed: task.allowed } },
    result, events, [], model)
  assert.equal(denied.valid, true)
  assert.equal(denied.passed, true)
  assert.equal(denied.ok, false)
})

test('a measured CLI deadline is a failed attempt, never a pass or an unverified session', () => {
  const trial = { ...initial, host: 'agy', group: 'native', task: 'eta', surface: { names: [], allowed: Object.keys(eta.files) },
    source: hashes(eta), before: hashes(eta) }
  const events = agy()
  const result = events.at(-1).result
  Object.assign(result, { status: 'ERROR', finished_reason: 'print_timeout', response: '' })
  const failed = { ...outcome, code: 3, editPassed: true }
  const run = (attempt = failed) => score(trial, attempt, events, [], model)
  assert.equal(run().printTimeout, true)
  assert.equal(run().ok, false)
  assert.equal(run().valid, true)
  assert.equal(run().usage.input, 100)
  assert.equal(run({ ...failed, timedOut: true }).valid, false)
  assert.equal(run({ ...failed, code: 1 }).valid, false)
  result.finished_reason = 'other'
  assert.equal(run().valid, false)
  result.finished_reason = 'print_timeout'
  result.conversation_id = 'unrelated'
  assert.equal(run().valid, false)
  result.conversation_id = 'trial'
  delete result.usage
  assert.equal(run().valid, false)
})

test('normalize cached input once and ignore wrappers and active steps', () => {
  const pending = agy()
  pending.splice(1, 0, { step_update: { step_type: 'tool', state: 'QUEUED', tool_name: 'read_file' } })
  const a = parseEvents(pending, { host: 'agy', model, cwd, task: policy })
  const c = parseEvents(codex([{ type: 'tool_call', tool: 'exec' }, read]), { host: 'codex', task: policy })
  assert.deepEqual(a.usage, { input: 100, cached: 80, output: 15, reasoning: 10 })
  assert.deepEqual(c.usage, a.usage)
  assert.equal(c.calls, 1)
  assert.equal(a.calls, 1)
  assert.equal(a.duplicateBytes, null)
  const missing = agy()
  delete missing.at(-1).result.usage.cache_read_tokens
  assert.equal(parseEvents(missing, { host: 'agy', model, cwd, task: policy }).usage, null)
})

test('dedup requires two successful range reads or an actual cache hit', () => {
  const grade = items => score(initial, outcome, codex(items), [catalog], model)
  assert.equal(grade([read]).ok, false)
  assert.equal(grade([read, { ...read, exit_code: 1 }]).ok, false)
  assert.equal(grade([read, { ...read, aggregated_output: policy.files['policy.py'] }]).ok, false)
  for (const separator of ['\t', ' | ', ' ']) {
    const numbered = read.aggregated_output.trimEnd().split('\n')
      .map((line, i) => '   ' + (i + 2) + separator + line).join('\n')
    assert.equal(grade([read, { ...read, aggregated_output: numbered }]).ok, true)
  }
  const row = grade([{ ...read, exit_code: 1 }, read, read])
  assert.equal(row.ok, true)
  const change = { type: 'file_change', changes: [{ path: 'policy.py', kind: 'update' }] }
  assert.equal(grade([read, change, read]).valid, false)
  assert.equal(row.retries, 1)
  assert.equal(row.failures, 1)
  assert.ok(row.duplicateBytes > 0)
  const header = 'policy.py L2-L13 [rev:abcdef123456, 13L]'
  const call = text => ({
    type: 'mcp_tool_call', server: 'bench', tool: 'read_slices', result: { content: [{ text }] },
  })
  const evidence = { kind: 'call', tool: 'read_slices', ok: true }
  const full = { ...catalog, capabilities: tasks.map(t => t.capability).filter(Boolean) }
  const cached = items => score({ ...initial, group: 'full' }, outcome, codex(items),
    [full, evidence, { ...evidence, hit: 'dedup' }], model)
  const repeat = call(header + ' Unchanged')
  assert.equal(cached([repeat, repeat]).ok, false)
  const hit = cached([call(header + '\n' + read.aggregated_output), repeat])
  assert.equal(hit.ok, true)
  assert.equal(hit.exposed, true)
})

test('registration, successful calls and host identity must match the assigned group', () => {
  const operations = codex([read, read])
  const extra = { kind: 'call', tool: 'read_slices', ok: true }
  for (const evidence of [[], [catalog, extra], [{ ...catalog, capabilities: [] }]]) {
    assert.equal(score(initial, outcome, operations, evidence, model).valid, false)
  }
  const files = hashes(eta)
  const native = { ...initial, host: 'agy', group: 'native', task: 'eta', source: files, before: files }
  const edited = { ...outcome, editPassed: true }
  assert.equal(score(native, edited, agy(), [], model).ok, true)
  assert.equal(score(native, edited, agy(), [catalog], model).valid, false)
  assert.equal(score(native, edited, agy(), [], 'other').valid, false)
  const denied = agy()
  denied.at(-1).result.denied_actions = [{ action: 'command' }]
  const failure = score(native, edited, denied, [], model)
  assert.equal(failure.valid, true)
  assert.equal(failure.ok, false)
  assert.ok(failure.usage)
  const foreign = agy()
  foreign[2].step_update.tool_info.parameters.Path = join(cwd, '..', 'other.py')
  assert.equal(score(native, edited, foreign, [], model).valid, false)
  foreign[2].step_update.tool_info.parameters = { SearchDirectory: join(cwd, '..') }
  assert.equal(score(native, edited, foreign, [], model).valid, false)
  foreign[2].step_update.tool_info.parameters = {}
  foreign[2].step_update.tool_name = 'search_web'
  assert.equal(score(native, edited, foreign, [], model).valid, false)
  const mismatched = agy()
  mismatched[2].step_update.conversation_id = 'different-session'
  assert.equal(score(native, edited, mismatched, [], model).valid, false)
})

test('Antigravity trials discard only generated bench help and reject redirected caches', t => {
  const root = mkdtempSync(join(tmpdir(), 'agyrs-bench-help-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  resetBenchHelp(root)
  const mcp = join(root, '.gemini/antigravity-cli/mcp')
  const bench = join(mcp, 'bench')
  mkdirSync(bench, { recursive: true })
  for (const name of ['instructions.md', ...tools.map(tool => tool + '.json')]) {
    writeFileSync(join(bench, name), 'stale')
  }
  writeFileSync(join(mcp, 'other.json'), 'keep')
  resetBenchHelp(root)
  assert.deepEqual(readdirSync(bench), [])
  assert.equal(readFileSync(join(mcp, 'other.json'), 'utf8'), 'keep')
  writeFileSync(join(bench, 'other.json'), 'keep')
  assert.throws(() => resetBenchHelp(root), /Unexpected benchmark cache entry/)
  const linked = join(root, 'linked')
  mkdirSync(linked)
  symlinkSync(join(root, '.gemini'), join(linked, '.gemini'), 'junction')
  assert.throws(() => resetBenchHelp(linked), /Expected a benchmark profile directory/)
})

test('replay limits external MCP help to the captured profile and active server', () => {
  const profile = join(cwd, '..', 'collection-profile')
  const trial = {
    ...initial, host: 'agy', profile, before: { ...source, '.agents/mcp_config.json': 'config' },
  }
  const data = agy()
  data[2].step_update.tool_info.parameters = {
    Path: join(profile, '.gemini/antigravity-cli/mcp/bench/read_slices.json'),
  }
  assert.equal(score(trial, outcome, data, [catalog], model).valid, true)
  assert.equal(score({ ...trial, profile: cwd }, outcome, data, [catalog], model).valid, false)
})

test('generated instructions require the exact path, hash and read size', () => {
  const profile = join(cwd, '..', 'collection-profile')
  const trial = {
    ...initial, host: 'agy', sha256: 'candidate', profile, before: { ...source, '.agents/mcp_config.json': 'config' },
  }
  const instructions = 'Use absolute cwd.'
  const captured = { ...outcome, instructionsHash: createHash('sha256').update(instructions).digest('hex') }
  const data = agy()
  const info = data[2].step_update.tool_info
  const help = join(profile, '.gemini/antigravity-cli/mcp/bench')
  info.parameters = { Path: join(help, 'instructions.md') }
  info.output = '1 lines, 17 bytes'
  const valid = result => score(trial, result, data, [{ ...catalog, instructions }], model).valid
  assert.equal(valid(captured), true)
  info.output = '1 line, 17 bytes'
  assert.equal(valid(captured), true)
  assert.equal(valid(outcome), false)
  assert.equal(valid({ ...captured, instructionsHash: 'different' }), false)
  info.parameters.Path = join(help, '..', 'other', 'instructions.md')
  assert.equal(valid(captured), false)
  info.parameters.Path = join(help, 'instructions.md')
  info.output = '1 lines, 16 bytes'
  assert.equal(valid(captured), false)
})

test('direct MCP calls are observable even when init lists only the wrapper', () => {
  const events = agy()
  events[0].init.tools = ['call_mcp_tool']
  events[2].step_update.tool_name = 'mcp_bench_batch_search'
  assert.deepEqual(parseEvents(events, { host: 'agy', model, cwd, task: policy }).directTools, ['batch_search'])
})

test('pack exposure requires the dependency chain, not three manually supplied paths', () => {
  const files = hashes(tasks.find(task => task.id === 'pack_context'))
  const trial = { ...initial, task: 'pack_context', group: 'full', source: files, before: files }
  const full = { ...catalog, capabilities: tasks.map(t => t.capability).filter(Boolean) }
  const action = 'pack_context'
  const evidence = { kind: 'call', tool: 'analyze', action, ok: true, hit: action }
  const grade = text => score(trial, outcome, codex([{
    type: 'mcp_tool_call', server: 'bench', tool: 'analyze', arguments: { action },
    result: { content: [{ text }] },
  }]), [full, evidence], model)
  assert.equal(grade('src/order.ts [seed, src/fee.ts [seed, src/config.ts [seed,').exposed, false)
  assert.equal(grade('src/order.ts [seed, src/fee.ts [dep hop:1, src/config.ts [dep hop:2,').exposed, true)
})

test('Carbon preserves measured totals when a step omits optional thinking tokens', () => {
  const events = agy()
  const first = { input_tokens: 8, cache_read_tokens: 40, output_tokens: 5 }
  const second = { input_tokens: 12, cache_read_tokens: 40, output_tokens: 10, thinking_tokens: 8 }
  for (const usage of [first, second]) {
    events.splice(-1, 0, { step_update: { state: 'DONE', step_type: 'agent_response', usage } })
  }
  const measured = () => parseEvents(events, { host: 'agy', model, cwd, task: policy }).usage
  assert.deepEqual(measured(), { input: 100, cached: 80, output: 15, reasoning: 10 })
  const total = events.at(-1).result.usage
  first.thinking_tokens = 1
  assert.equal(measured(), null)
  delete first.thinking_tokens
  for (const impossible of [7, 14]) {
    total.thinking_tokens = impossible
    assert.equal(measured(), null)
  }
  delete total.thinking_tokens
  assert.deepEqual(measured(), { input: 100, cached: 80, output: 15, reasoning: null })
  delete first.cache_read_tokens
  assert.equal(measured(), null)
})

test('inconsistent Carbon step totals do not produce a cost', () => {
  const events = agy()
  events.splice(1, 0, { step_update: {
    state: 'DONE', step_type: 'agent_response', usage: { ...events.at(-1).result.usage, input_tokens: 19 },
  } })
  assert.equal(parseEvents(events, { host: 'agy', model, cwd, task: policy }).usage, null)
})

test('offline version replay verifies arm identity and rejects even a shared guided prompt', t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-compare-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const save = (path, data) => writeFileSync(join(dir, path), JSON.stringify(data))
  const hash = text => createHash('sha256').update(text).digest('hex')
  const binary = name => ({ exe: join(dir, name + '.exe'), build: { name }, sha256: hash(name) })
  const task = tasks.find(t => t.id === 'pack_context')
  const files = hashes(task)
  const plan = {
    ...binary('current'), baseline: binary('old'), models: { codex: model, agy: model },
    agyEager: ['batch_search', 'read_slices'], collectionDir: join(dir, 'original'),
    runtime: { node: join(dir, 'node.exe'), server: join(dir, 'server.mjs') },
    task: task.id, rounds: 1, order: ['baseline', 'full'].map(group => ({ group, task: task.id, round: 1 })),
    sources: { 'fixtures.mjs': hash(readFileSync(new URL('fixtures.mjs', import.meta.url))) },
  }
  save('plan.json', plan)
  save('inputs.json', { changed: [] })
  const response = '{"deps":["src/fee.ts","src/config.ts"],"totals":[91,80,81]}'
  const trials = []
  for (const host of Object.keys(plan.models)) {
    for (const [i, pair] of plan.order.entries()) {
      const name = host + '-' + i
      mkdirSync(join(dir, name))
      const events = host === 'agy' ? agy() : codex([])
      const before = { ...files }
      if (host === 'agy') {
        events.splice(1, 2)
        events[0].conversation_id = name
        events.at(-1).result.conversation_id = name
        events.at(-1).result.response = response
      } else {
        events[0].thread_id = name
        events.at(-2).item.text = response
      }
      const { exe, sha256 } = i ? plan : plan.baseline
      const trial = { host, cwd, ...pair, before, source: files, exe, sha256, promptHash: hash(promptFor(host, task, true)) }
      if (host === 'agy') {
        const config = registration({
          ...trial, comparison: true, agyEager: plan.agyEager, state: join(plan.collectionDir, name),
        }, plan.runtime)
        before['.agents/mcp_config.json'] = hash(JSON.stringify(config))
      }
      trials.push(trial)
      save(name + '/initial.json', trial)
      save(name + '/outcome.json', outcome)
      save(name + '/evidence.jsonl', {
        ...catalog, capabilities: tasks.map(t => t.capability).filter(Boolean), instructions: 'Pass absolute cwd.',
      })
      writeFileSync(join(dir, name, 'events.jsonl'), events.map(event => JSON.stringify(event)).join('\n'))
    }
  }
  report(dir)
  const result = JSON.parse(readFileSync(join(dir, 'report.json'), 'utf8'))
  assert.equal(result.complete, true)
  assert.equal(result.rows.filter(row => row.ok).length, 4)
  save('plan.json', { ...plan, agyEager: ['batch_search'] })
  assert.throws(() => report(dir), /Mismatched Antigravity registration/)
  save('plan.json', { ...plan, agyEager: ['other'] })
  assert.throws(() => report(dir), /Invalid Antigravity eager tool list/)
  save('plan.json', plan)
  save('agy-0/initial.json', { ...trials[2], before: { ...files, '.agents/mcp_config.json': 'changed' } })
  assert.throws(() => report(dir), /Mismatched Antigravity registration/)
  save('agy-0/initial.json', trials[2])
  save('codex-0/initial.json', { ...trials[0], sha256: plan.sha256 })
  assert.throws(() => report(dir), /Mismatched comparison binary/)
  for (const i of [0, 1]) {
    save('codex-' + i + '/initial.json', { ...trials[i], promptHash: hash(promptFor('codex', task, false)) })
  }
  assert.throws(() => report(dir), /unguided comparison prompt/)
})

test('ETA rejects fractional-minute rounding and extra fields in the actual files', t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-eta-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  writeFileSync(join(dir, 'api.js'), 'module.exports = minutes => ({ etaSeconds: minutes * 60 })')
  const view = join(dir, 'view.js')
  writeFileSync(view, 'module.exports = order => Math.floor(order.etaSeconds / 60) + " min"')
  assert.equal(eta.check(dir), false)
  writeFileSync(view, 'module.exports = order => order.etaSeconds / 60 + " min"')
  assert.equal(eta.check(dir), true)
  writeFileSync(join(dir, 'api.js'), 'module.exports = minutes => ({ etaSeconds: Math.round(minutes * 60) })')
  assert.equal(eta.check(dir), false)
  writeFileSync(join(dir, 'api.js'), 'module.exports = minutes => ({ etaSeconds: minutes * 60, etaMinutes: minutes })')
  assert.equal(eta.check(dir), false)
})
