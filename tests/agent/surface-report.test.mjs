import assert from 'node:assert/strict'
import test from 'node:test'
import { summarizeSurface } from './report.mjs'

const groups = ['native', 'full', 'exec', 'search', 'core']
const tasks = ['callers', 'build_log']
const rows = ['codex', 'agy'].flatMap(host => groups.flatMap(group =>
  tasks.flatMap(task => [1, 2].map(round => ({
    host, group, task, round, valid: true, ok: true, exposed: false,
    usage: { input: 100, cached: 50, output: 20, reasoning: 10 },
    elapsedMs: 300, calls: 1, failures: 0, retries: 0, duplicateBytes: null,
    tools: ['read'], bench: [], denied: host === 'agy' ? 0 : null,
    schemaBytes: group === 'native' ? 0 : 100, instructionsBytes: group === 'native' ? 0 : 25,
  })))))

test('a new single-host plan needs only Antigravity while archived plans still require every host', () => {
  const agy = rows.filter(row => row.host === 'agy')
  const result = summarizeSurface(agy, 2, tasks, groups, { agy: 'test' })
  assert.equal(result.complete, true)
  assert.deepEqual(Object.keys(result.hosts), ['agy'])
  assert.equal(summarizeSurface(agy, 2, tasks, groups, { agy: 'test', codex: 'test' }).complete, false)
  assert.throws(() => summarizeSurface(rows, 2, tasks, groups, { agy: 'test' }), /Unexpected surface row/)
})

test('both hosts report every group, including failed attempts and successful MCP calls', () => {
  const samples = rows.map(row => row.host === 'agy' && row.group === 'full' && row.task === 'callers'
    ? { ...row, ok: row.round === 1, denied: row.round - 1, exposed: true, bench: [
      { tool: 'analyze', ok: true }, { tool: 'exec', ok: row.round === 1 }, { tool: 'read_slices', ok: false },
    ] }
    : row)
  const result = summarizeSurface(samples, 2, tasks)
  assert.equal(result.complete, true)
  for (const host of ['codex', 'agy']) assert.deepEqual(Object.keys(result.hosts[host].groups), groups)
  const { full, native } = result.hosts.agy.groups
  assert.equal(full.attempts, 4)
  assert.equal(full.successRate, 0.75)
  assert.equal(full.proxyCostPerSuccess, 620 / 3)
  assert.equal(full.byTask.callers.proxyCostPerSuccess, 310)
  assert.equal(full.byTask.build_log.proxyCostPerSuccess, 155)
  assert.equal(full.denied, 1)
  assert.deepEqual(full.mcpSuccesses, { analyze: 2, exec: 1 })
  assert.equal(full.schemaBytes, 400)
  assert.equal(full.instructionsBytes, 100)
  assert.equal(native.schemaBytes, 0)
  assert.equal(native.denied, 0)
  assert.equal(result.hosts.codex.groups.full.denied, null)
  assert.deepEqual(result.hosts.codex.groups.full.mcpSuccesses, {})
})

test('repository totals separate calls from trials and include the cost of a measured failure', () => {
  const id = 'rg_nul_summary_trace'
  const samples = rows.map(row => row.task === 'build_log' ? row : {
    ...row, task: id, ok: row.round === 2, exposed: row.group === 'full' && row.round === 2,
    bench: row.group === 'full' ? [
      { tool: 'exec', ok: false }, { tool: 'batch_search', ok: row.round === 2 },
      { tool: 'batch_search', ok: row.round === 2 },
    ] : [],
  })
  const report = input => summarizeSurface(input, 2, [id, 'build_log']).hosts.codex.groups.full.byWorkload
  const { repositories, fixtures } = report(samples)
  assert.equal(repositories.proxyCostPerSuccess, 310)
  assert.equal(fixtures.proxyCostPerSuccess, 155)
  assert.deepEqual(repositories.mcpSuccesses, { batch_search: 2 })
  assert.deepEqual(repositories.mcpTrials, { batch_search: 1 })
  const incomplete = report(samples.filter(row => row.task !== id || row.round !== 1))
  assert.equal(incomplete.repositories.proxyCostPerSuccess, null)
  assert.equal(incomplete.fixtures.proxyCostPerSuccess, 155)
})

test('missing, duplicate and invalid attempts suppress costs for the affected task and group', () => {
  for (const samples of [rows.slice(1), [...rows, rows[0]], rows.with(0, rows[1]),
    rows.with(0, { ...rows[0], valid: false })]) {
    const result = summarizeSurface(samples, 2, tasks)
    assert.equal(result.complete, false)
    const { native } = result.hosts.codex.groups
    for (const stats of [native, native.byTask.callers]) {
      assert.equal(stats.complete, false)
      assert.equal(stats.successRate, null)
      assert.equal(stats.rawTokens, null)
      assert.equal(stats.proxyCost, null)
      assert.equal(stats.rawTokensPerSuccess, null)
      assert.equal(stats.proxyCostPerSuccess, null)
      assert.equal(stats.undiscountedCostPerSuccess, null)
    }
    assert.equal(native.byTask.build_log.proxyCostPerSuccess, 155)
    assert.equal(result.hosts.agy.groups.native.proxyCostPerSuccess, 155)
  }
})

test('missing measurements are visible independently of round coverage', () => {
  const samples = rows.with(-1, { ...rows.at(-1), usage: null, denied: undefined, schemaBytes: null })
  const result = summarizeSurface(samples, 2, tasks)
  assert.equal(result.complete, true)
  const { core } = result.hosts.agy.groups
  assert.equal(core.denied, null)
  assert.equal(core.schemaBytes, null)
  assert.equal(core.missingUsage, 1)
  assert.equal(core.byTask.build_log.missingUsage, 1)
  assert.equal(core.proxyCostPerSuccess, null)
  assert.equal(core.byTask.build_log.rawTokens, null)
})

test('rejects ambiguous plans and out-of-plan or malformed rows', () => {
  assert.throws(() => summarizeSurface([], 0, tasks))
  assert.throws(() => summarizeSurface([], 1, []))
  assert.throws(() => summarizeSurface([], 1, ['x', 'x']))
  for (const change of [{ host: 'other' }, { group: 'baseline' }, { task: 'other' }, { round: 0 },
    { round: 3 }, { round: 1.5 }, { valid: 1 }, { bench: [{ tool: 'exec', ok: 'false' }] }]) {
    assert.throws(() => summarizeSurface([{ ...rows[0], ...change }], 2, tasks), /Unexpected surface row/)
  }
})
