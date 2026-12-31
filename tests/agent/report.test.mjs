import assert from 'node:assert/strict'
import test from 'node:test'
import { summarize } from './report.mjs'
import { tasks } from './fixtures.mjs'
import { invocation } from './hosts.mjs'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'

function attempt(task, group, overrides = {}) {
  return {
    host: 'codex', task, group, round: 1, valid: true, ok: true,
    usage: { input: 100, cached: 50, output: 20, reasoning: 10 },
    elapsedMs: 300, calls: 1, failures: 0, retries: 0, duplicateBytes: null,
    tools: ['read'], exposed: false, ...overrides,
  }
}

const natural = [
  attempt('callers', 'native'), attempt('eta', 'native'),
  attempt('callers', 'full', { exposed: true }), attempt('eta', 'full', { ok: false }),
]

test('per-success costs include failed attempts and count reasoning only once', () => {
  const { groups, delta, byTask } = summarize(natural, 1).hosts.codex.natural
  assert.equal(groups.full.successes, 1)
  assert.equal(groups.full.exposed, 1)
  assert.equal(groups.full.rawTokensPerSuccess, 240)
  assert.equal(groups.full.proxyCostPerSuccess, 310)
  assert.equal(groups.full.undiscountedCostPerSuccess, 400)
  assert.equal(byTask.callers.groups.full.proxyCostPerSuccess, 155)
  assert.equal(byTask.eta.groups.full.proxyCostPerSuccess, null)
  assert.equal(delta.proxyCostPerSuccess, 155)
  assert.equal(delta.successRate, -0.5)
  assert.equal(delta.duplicateBytes, null)
})

test('a missing measurement or zero successes prevents per-success estimates', () => {
  for (const change of [{ usage: null }, { ok: false }]) {
    const rows = natural.with(2, { ...natural[2], ...change })
    const { groups, delta } = summarize(rows, 1).hosts.codex.natural
    assert.equal(groups.full.proxyCostPerSuccess, null)
    assert.equal(delta.rawTokensPerSuccess, null)
  }
})

test('pairs must match host, task and planned round exactly once and be valid', () => {
  for (const rows of [
    natural.slice(1), natural.with(0, natural[1]),
    natural.with(0, { ...natural[0], host: 'agy' }),
    natural.with(0, { ...natural[0], valid: false }),
  ]) {
    const comparison = summarize(rows, 1).hosts.codex.natural
    assert.equal(comparison.complete, false)
    assert.equal(comparison.delta, null)
  }
  assert.equal(summarize(natural, 2).hosts.codex.natural.delta, null)
})

test('guided exposure requires an effective hit and must be absent in the control', () => {
  const rows = [1, 2].flatMap(round => [
    attempt('dedup', 'full', { round, tools: ['read_slices'], exposed: round === 2 }),
    attempt('dedup', 'no-dedup', { round, tools: ['read_slices'] }),
  ])
  const { groups, complete } = summarize(rows, 2).hosts.codex.ablations.dedup
  assert.equal(complete, true)
  assert.equal(groups.full.tools.read_slices, 2)
  assert.equal(groups.full.exposed, 1)
  assert.equal(groups['no-dedup'].exposed, 0)
  rows[1].exposed = true
  assert.equal(summarize(rows, 2).hosts.codex.ablations.dedup.delta, null)
})

test('example studies keep both arms and reject unrelated attempts', () => {
  const rows = [attempt('pack_context', 'full'), attempt('pack_context', 'no-pack_context')]
  const { hosts } = summarize(rows, 1, { example: 'pack_context' })
  assert.equal(hosts.codex.natural, null)
  assert.deepEqual(Object.keys(hosts.codex.ablations), ['pack_context'])
  assert.equal(hosts.codex.ablations.pack_context.complete, true)
  assert.equal(hosts.agy.ablations.pack_context.complete, false)
  assert.throws(() => summarize([...rows, natural[0]], 1, { example: 'pack_context' }))
  assert.throws(() => summarize([], 1, { example: 'unknown' }))
})

test('inventory studies compare only the selected natural task', () => {
  const inventory = 'callers'
  const rows = natural.filter(row => row.task === inventory)
  const { hosts } = summarize(rows, 1, { inventory })
  assert.equal(hosts.codex.natural.complete, true)
  assert.deepEqual(Object.keys(hosts.codex.natural.byTask), [inventory])
  assert.deepEqual(hosts.codex.ablations, {})
  assert.throws(() => summarize(natural, 1, { inventory }))
  assert.throws(() => summarize(rows, 1, { inventory, example: 'dedup' }))
})

test('version comparisons allow effective exposure on both arms and require exact task pairs', () => {
  const baseline = { exe: 'baseline.exe' }
  const ids = ['callers', 'eta', 'pack_context']
  const rows = ids.flatMap(task => [
    attempt(task, 'baseline', { exposed: true, calls: 3 }), attempt(task, 'full', { exposed: true }),
  ])
  const { hosts } = summarize(rows, 1, { baseline })
  assert.equal(hosts.codex.comparison.complete, true)
  assert.equal(hosts.codex.comparison.delta.calls, -6)
  assert.equal(hosts.agy.comparison.complete, false)
  assert.deepEqual(Object.keys(hosts.codex.comparison.byTask), ids)
  const study = { baseline, task: 'pack_context' }
  assert.equal(summarize(rows.slice(-2), 1, study).hosts.codex.comparison.complete, true)
  assert.equal(summarize(rows.slice(-1), 1, study).hosts.codex.comparison.delta, null)
  assert.throws(() => summarize(rows, 1, study))
  assert.throws(() => summarize([], 1, { baseline, example: 'pack_context' }))
  assert.throws(() => summarize([], 1, { baseline, task: 'dedup' }))
  assert.throws(() => summarize([], 1, { task: 'callers' }))
})

test('comparison arms register the selected executable and use identical unguided questions', t => {
  const task = tasks.find(t => t.id === 'pack_context')
  const prompts = ['baseline', 'full'].map(group => {
    const cwd = mkdtempSync(join(tmpdir(), 'agyrs-compare-'))
    t.after(() => rmSync(cwd, { recursive: true, force: true }))
    const request = invocation({ host: 'agy', task, group, comparison: true, cwd, state: 'state', exe: group + '.exe' })
    const config = JSON.parse(readFileSync(join(cwd, '.agents/mcp_config.json'), 'utf8'))
    assert.deepEqual(config.mcpServers.bench.args.slice(1), [group + '.exe', cwd, 'state', 'agy', 'compare'])
    return request.args.at(-1)
  })
  assert.equal(prompts[0], prompts[1])
  assert.doesNotMatch(prompts[0], /bench|pack_context|from_deps/)
  assert.match(prompts[0], /src\/order\.ts/)
})
