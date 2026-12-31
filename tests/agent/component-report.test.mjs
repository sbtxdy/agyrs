import assert from 'node:assert/strict'
import test from 'node:test'
import { FACTORS, summarizeComponents } from './component-report.mjs'

const bits = mask => mask.toString(2).replaceAll('0', '').length
const total = values => Object.values(values).reduce((a, b) => a + b, 0)
const close = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-9,
  String(actual) + ' differs from ' + expected)
const defaultTasks = ['a', 'b']
function fixture({ tasks = defaultTasks, rounds = [1, 2], hosts = ['codex'], value = () => 0 } = {}) {
  return hosts.flatMap(host => tasks.flatMap(task => rounds.flatMap(round =>
    Array.from({ length: 16 }, (_, mask) => {
      const cost = 10000 + value(mask, task, round, host)
      return { host, task, round, mask, valid: true, ok: true,
        elapsedMs: cost, calls: cost, usage: { input: cost, cached: 0, output: 0 } }
    }))))
}
const summarize = (rows, options = {}) => summarizeComponents(rows,
  { tasks: defaultTasks, rounds: 2, ...options })
const group = (report, mask) => report.overall.groups[mask]
function additive(report) {
  for (const metric of Object.keys(report.shapley)) {
    const values = Object.values(report.shapley[metric])
    const delta = report.overall.fullVsNative.perAttempt[metric]
    const { residual, tolerance, withinTolerance } = report.shapleyPrecision[metric]
    const scale = Math.max(1, Math.abs(delta),
      values.reduce((value, item) => value + Math.abs(item), 0),
      ...report.overall.groups.map(item => Math.abs(item.perAttempt[metric])))
    assert.equal(residual, total(report.shapley[metric]) - delta, metric)
    assert.equal(tolerance, 64 * Number.EPSILON * scale, metric)
    assert.equal(withinTolerance, true, metric)
    assert.ok(Math.abs(residual) <= tolerance, metric)
  }
}

test('symmetric additive costs give equal Shapley values with exact sums', () => {
  const report = summarize(fixture({ value: mask => 12 * bits(mask) }))
  assert.deepEqual(FACTORS, ['mcp', 'sessionStart', 'otherHooks', 'skills'])
  assert.equal(report.complete, true)
  assert.deepEqual(report.issues, [])
  assert.equal(report.hosts[0].host, 'codex')
  assert.equal(group(report, 15).attempts, 4)
  assert.equal(group(report, 15).successes, 4)
  for (const metric of ['weighted', 'time', 'calls', 'uncached']) {
    assert.deepEqual(Object.values(report.shapley[metric]), [12, 12, 12, 12])
  }
  assert.equal(report.overall.fullVsNative.totals.weighted, 192)
  assert.equal(report.overall.fullVsNative.perAttempt.weighted, 48)
  additive(report)
})

test('pair, triple and four-way interactions are shared among participants', () => {
  const value = mask => ((mask & 3) === 3 ? 24 : 0) +
    ((mask & 14) === 14 ? 12 : 0) + (mask === 15 ? 8 : 0)
  const report = summarize(fixture({ value }))
  assert.deepEqual(Object.values(report.shapley.weighted), [14, 18, 6, 6])
  assert.deepEqual(Object.values(report.contrasts.fullMinusOne.weighted), [32, 44, 20, 20])
  assert.equal(report.contrasts.mcpOnlyVsNative.weighted, 0)
  assert.equal(report.contrasts.interactionResidual.weighted, 44)
  assert.match(report.definitions.contrasts, /must not be added/)
  assert.match(report.definitions.shapley, /without a causal interpretation/)
  additive(report)
})

test('token components, weighted costs, time and calls use their own measurements', () => {
  const rows = fixture()
  for (const row of rows) {
    const n = bits(row.mask)
    row.usage = { input: 200 + 10 * n, cached: 100 + 2 * n,
      output: 20 + 3 * n, reasoning: 10 ** 6 }
    row.elapsedMs = 1000 - 2 * n
    row.calls = 10 + n
  }
  const report = summarize(rows)
  const full = group(report, 15)
  assert.equal(full.totals.input, 960)
  assert.equal(full.totals.cached, 432)
  assert.equal(full.totals.output, 128)
  assert.equal(full.totals.uncached, 528)
  close(full.totals.weighted, 960 - 0.9 * 432 + 5 * 128)
  close(full.perAttempt.cacheWeighted, 10.8)
  assert.equal(full.perAttempt.outputWeighted, 160)
  for (const factor of FACTORS) {
    close(report.shapley.weighted[factor], 23.2)
    close(report.shapley.uncached[factor], 8)
    close(report.shapley.cacheWeighted[factor], 0.2)
    close(report.shapley.outputWeighted[factor], 15)
    close(report.shapley.time[factor], -2)
    close(report.shapley.calls[factor], 1)
  }
  additive(report)
})

test('valid failures retain costs and zero successes give null per-success costs', () => {
  const rows = fixture()
  rows.find(row => row.mask === 0).ok = false
  for (const row of rows.filter(row => row.mask === 15)) row.ok = false
  const report = summarize(rows)
  assert.equal(report.complete, true)
  assert.equal(group(report, 0).successes, 3)
  assert.equal(group(report, 0).totals.weighted, 40000)
  close(group(report, 0).perSuccess.weighted, 40000 / 3)
  assert.equal(group(report, 15).attempts, 4)
  assert.equal(group(report, 15).totals.time, 40000)
  assert.equal(group(report, 15).perAttempt.weighted, 10000)
  assert.ok(Object.values(group(report, 15).perSuccess).every(value => value === null))
  assert.equal(report.overall.fullVsNative.perSuccess.weighted, null)
  additive(report)
})

test('missing usage preserves observed costs and disables all attribution', () => {
  const rows = fixture()
  delete rows.find(row => row.mask === 7).usage
  const report = summarize(rows)
  const missing = group(report, 7)
  assert.equal(report.complete, false)
  assert.equal(missing.attempts, 4)
  assert.equal(missing.totals.weighted, null)
  assert.equal(missing.perAttempt.input, null)
  assert.equal(missing.collected.input, 30000)
  assert.equal(missing.coverage.input, 3)
  assert.equal(missing.totals.time, 40000)
  assert.equal(report.shapley, null)
  assert.equal(report.contrasts, null)
  assert.equal(report.shapleyPrecision, null)
  assert.equal(report.bootstrap, null)
  assert.equal(report.issues[0].kind, 'missing_metrics')
})

test('a missing output leaves known input and cached totals available', () => {
  const rows = fixture()
  rows[0].usage.output = null
  const report = summarize(rows)
  assert.equal(group(report, 0).totals.input, 40000)
  assert.equal(group(report, 0).totals.cached, 0)
  assert.equal(group(report, 0).totals.output, null)
  assert.equal(group(report, 0).totals.weighted, null)
  assert.equal(report.overall.fullVsNative.perAttempt.weighted, null)
  assert.equal(report.shapley, null)
})

test('invalid rows are counted as attempts with no trusted costs or successes', () => {
  const rows = fixture()
  rows.find(row => row.mask === 4).valid = false
  const report = summarize(rows)
  const invalid = group(report, 4)
  assert.equal(report.complete, false)
  assert.equal(invalid.attempts, 4)
  assert.equal(invalid.validAttempts, 3)
  assert.equal(invalid.successes, 3)
  assert.equal(invalid.collected.weighted, 30000)
  assert.equal(invalid.totals.weighted, null)
  assert.equal(invalid.totals.time, null)
  assert.equal(report.shapley, null)
  assert.ok(report.issues.some(issue => issue.kind === 'invalid'))
})

test('missing masks and whole tasks cannot silently change denominators', () => {
  const rows = fixture().filter(row => row.task === 'a' && row.mask !== 3)
  const report = summarize(rows)
  assert.equal(report.complete, false)
  assert.equal(group(report, 0).expectedAttempts, 4)
  assert.equal(group(report, 0).attempts, 2)
  assert.equal(group(report, 0).collected.weighted, 20000)
  assert.equal(group(report, 0).totals.weighted, null)
  assert.equal(group(report, 3).collected.weighted, null)
  assert.equal(group(report, 3).coverage.weighted, 0)
  assert.equal(report.issues.filter(issue => issue.kind === 'missing_row').length, 34)
  assert.equal(report.shapley, null)
})

test('uneven task coverage is detected separately for each host', () => {
  const rows = fixture({ hosts: ['codex-a', 'codex-b'] }).filter(row =>
    !(row.host === 'codex-b' && row.task === 'b' && row.round === 2 && row.mask === 8))
  const report = summarize(rows)
  assert.equal(report.hosts[0].complete, true)
  assert.equal(report.hosts[1].complete, false)
  assert.equal(group(report, 8).expectedAttempts, 8)
  assert.equal(group(report, 8).attempts, 7)
  assert.equal(group(report, 8).collected.input, 70000)
  assert.equal(group(report, 8).perAttempt.input, null)
  assert.equal(report.shapley, null)
  assert.equal(report.bootstrap, null)
})

test('duplicate identities throw even when measurements or extra fields differ', () => {
  const rows = fixture()
  assert.throws(() => summarize([...rows, { ...rows[0], ok: false, extra: true }]), /Duplicate/)
})

test('unexpected task, round, mask and malformed flags are rejected', () => {
  for (const replacement of [{ task: 'unknown' }, { round: 3 }, { mask: 16 },
    { mask: 0.5 }, { host: '' }, { valid: 1 }, { ok: undefined }]) {
    const rows = fixture()
    rows[0] = { ...rows[0], ...replacement }
    assert.throws(() => summarize(rows), /identity/)
  }
})

test('malformed measurements are rejected while absent measurements remain unknown', () => {
  for (const invalid of [NaN, Infinity, -1, '10']) {
    const rows = fixture()
    rows[0].usage.input = invalid
    assert.throws(() => summarize(rows), /finite nonnegative/)
  }
  const rows = fixture()
  rows[0].usage.cached = 10001
  assert.throws(() => summarize(rows), /cached exceeds input/)
  rows[0].usage = []
  assert.throws(() => summarize(rows), /Invalid usage/)
})

test('design IDs and seeds are validated explicitly', () => {
  for (const tasks of [[], ['a', 'a'], [''], 'a', new Array(1)]) {
    assert.throws(() => summarizeComponents([], { tasks, rounds: 2 }), /tasks/)
  }
  for (const rounds of [0, -1, 1.5, [], [0, 0], ['1'], new Array(1)]) {
    assert.throws(() => summarizeComponents([], { tasks: ['a'], rounds }), /rounds/)
  }
  for (const seed of [-1, 1.5, 2 ** 32, 'seed']) {
    assert.throws(() => summarize([], { seed }), /uint32/)
  }
  assert.throws(() => summarize(null), /rows/)
  assert.throws(() => summarize(new Array(1)), /identity/)
})

test('explicit zero-based round IDs and missing optional reasoning are supported', () => {
  const report = summarize(fixture({ rounds: [0, 1] }), { rounds: [0, 1], seed: 0 })
  assert.equal(report.complete, true)
  assert.deepEqual(report.design.rounds, [0, 1])
  assert.equal(report.bootstrap.seed, 0)
  const empty = summarize([])
  assert.equal(empty.complete, false)
  assert.equal(empty.shapley, null)
  assert.equal(group(empty, 0).totals.input, null)
  assert.equal(group(empty, 0).collected.input, null)
  assert.deepEqual(empty.issues, [{ kind: 'no_rows' }])
})

test('seeded bootstrap and summaries are invariant to input row order', () => {
  const tasks = ['a', 'b', 'c', 'd', 'e', 'f']
  const effects = [1, 7, 19, 41, 82, 113]
  const rows = fixture({ tasks, value: (mask, task) => bits(mask) * effects[tasks.indexOf(task)] })
  const original = structuredClone(rows)
  const first = summarize(rows, { tasks, seed: 20261231 })
  const second = summarize([...rows].reverse(), { tasks, seed: 20261231 })
  assert.deepEqual(first, second)
  assert.deepEqual(rows, original)
  const third = summarize(rows, { tasks, seed: 42 })
  assert.notDeepEqual(first.bootstrap.fullVsNative, third.bootstrap.fullVsNative)
  assert.equal(first.bootstrap.samples, 2000)
  assert.equal(first.bootstrap.level, 0.95)
  assert.equal(first.bootstrap.exploratory, true)
  assert.match(first.definitions.bootstrap, /No significance threshold/)
})

test('task-block intervals retain both rounds and every mask together', () => {
  const rows = fixture({ value: (mask, task, round) => (mask & 1)
    ? (task === 'a' ? 0 : 10) + (round === 1 ? -1000 : 1000) : 0 })
  const report = summarize(rows, { seed: 123 })
  assert.equal(report.shapley.weighted.mcp, 5)
  assert.deepEqual(report.bootstrap.fullVsNative.weighted, [0, 10])
  assert.deepEqual(report.bootstrap.shapley.weighted.mcp, [0, 10])
  for (const factor of FACTORS.slice(1)) {
    assert.deepEqual(report.bootstrap.shapley.weighted[factor], [0, 0])
  }
})

test('task resampling retains paired hosts and pooled full-vs-native costs', () => {
  const rows = fixture({ hosts: ['a', 'b'], value: (mask, task, _round, host) =>
    (mask & 1) ? 5 + (task === 'a' ? 100 : -100) * (host === 'a' ? 1 : -1) : 0 })
  const report = summarize(rows)
  assert.equal(report.overall.fullVsNative.totals.weighted, 40)
  assert.equal(report.overall.fullVsNative.perAttempt.weighted, 5)
  assert.deepEqual(report.bootstrap.fullVsNative.weighted, [5, 5])
  assert.deepEqual(report.bootstrap.shapley.weighted.mcp, [5, 5])
})

test('a single task yields explicitly exploratory degenerate intervals', () => {
  const tasks = ['only']
  const report = summarize(fixture({ tasks, value: mask => 3 * bits(mask) }), { tasks })
  assert.equal(report.bootstrap.taskCount, 1)
  assert.deepEqual(report.bootstrap.fullVsNative.weighted, [12, 12])
  for (const factor of FACTORS) assert.deepEqual(report.bootstrap.shapley.weighted[factor], [3, 3])
  additive(report)
})

test('missing time or calls disables attribution even with complete token usage', () => {
  for (const key of ['elapsedMs', 'calls']) {
    const rows = fixture()
    delete rows[0][key]
    const report = summarize(rows)
    assert.equal(report.complete, false)
    assert.equal(group(report, 0).totals.weighted, 40000)
    assert.equal(group(report, 0).totals[key === 'elapsedMs' ? 'time' : 'calls'], null)
    assert.equal(report.shapley, null)
    assert.equal(report.bootstrap, null)
  }
})

test('nonfinite derived costs throw instead of returning misleading totals', () => {
  const rows = fixture()
  rows[0].usage.output = Number.MAX_VALUE
  assert.throws(() => summarize(rows), RangeError)
})
test('all-zero measurements are real zero costs and extra fields are ignored', () => {
  const rows = fixture()
  for (const row of rows) Object.assign(row, { elapsedMs: 0, calls: 0,
    usage: { input: 0, cached: 0, output: 0 }, trace: { unrelated: true } })
  const report = summarize(rows)
  assert.equal(report.complete, true)
  assert.equal(group(report, 0).totals.weighted, 0)
  assert.equal(group(report, 0).perSuccess.weighted, 0)
  assert.equal(report.contrasts.interactionResidual.weighted, 0)
  assert.deepEqual(JSON.parse(JSON.stringify(report)), report)
  additive(report)
})

// Numeric regression fixtures stay within the requested production token range.
function numericFixture(seed, mode) {
  let state = seed >>> 0
  const random = () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0
    return state / 2 ** 32
  }
  const integer = (minimum, maximum) => minimum + Math.floor(random() * (maximum - minimum + 1))
  const tasks = Array.from({ length: 9 }, (_, index) => 'numeric-' + index)
  const rows = fixture({ tasks })
  const native = new Map()
  for (const row of rows) {
    const input = integer(10000, 5000000)
    row.usage = { input, cached: integer(0, input), output: integer(100, 10000) }
    row.elapsedMs = 1000 + random() * 999000
    row.calls = integer(1, 200)
    if (mode === 'cancellation' && (row.mask === 0 || row.mask === 15)) {
      const key = row.task + '/' + row.round
      if (row.mask === 0) {
        const baseInput = integer(10000, 20000)
        row.usage = { input: baseInput, cached: baseInput - integer(1, 100), output: integer(100, 200) }
        row.elapsedMs = 1000 + random() * 100
        row.calls = 2
        native.set(key, row)
      } else {
        const base = native.get(key)
        row.usage = { ...base.usage, cached: base.usage.cached + 1 }
        row.elapsedMs = base.elapsedMs + 0.01
        row.calls = base.calls
      }
    }
    assert.ok(row.usage.input >= 10000 && row.usage.input <= 5000000)
    assert.ok(row.usage.cached >= 0 && row.usage.cached <= row.usage.input)
    assert.ok(row.usage.output >= 100 && row.usage.output <= 10000)
  }
  return { tasks, rows }
}

for (const mode of ['random', 'cancellation']) {
  for (const seed of [1, 7, 42, 123, 20261231, 0x5eed, 0xdeadbeef, 0xffffffff]) {
    test('normal-scale ' + mode + ' completes 2000 bootstrap samples, seed ' + seed, () => {
      const { tasks, rows } = numericFixture(seed, mode)
      assert.equal(rows.length, 9 * 2 * 16)
      const report = summarizeComponents(rows, { tasks, rounds: 2, seed })
      assert.equal(report.complete, true)
      assert.equal(report.bootstrap.samples, 2000)
      assert.equal(report.bootstrap.taskCount, 9)
      additive(report)
      if (mode === 'cancellation') {
        const magnitude = Object.values(report.shapley.weighted).reduce((value, item) => value + Math.abs(item), 0)
        assert.ok(magnitude > 10000 * Math.abs(report.overall.fullVsNative.perAttempt.weighted))
      }
      assert.ok(Object.values(report.bootstrap.shapleyPrecision).some(check => check.maxAbsResidual > 0))
      for (const metric of Object.keys(report.shapley)) {
        const precision = report.bootstrap.shapleyPrecision[metric]
        assert.equal(precision.withinTolerance, true)
        assert.ok(precision.maxAbsResidual >= 0 && precision.maxAbsResidual <= precision.maxTolerance)
        assert.ok(precision.maxResidualRatio >= 0 && precision.maxResidualRatio <= 1)
        const intervals = [report.bootstrap.fullVsNative[metric],
          ...Object.values(report.bootstrap.shapley[metric])]
        for (const [lower, upper] of intervals) {
          assert.ok(Number.isFinite(lower) && Number.isFinite(upper) && lower <= upper)
        }
      }
    })
  }
}
