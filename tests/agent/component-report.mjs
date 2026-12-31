/** Standalone four-factor summaries. No IO, model calls, or report dependencies.
 * tasks is a nonempty array of distinct string IDs. rounds is a positive count
 * (IDs 1..rounds), or an explicit nonempty array of distinct nonnegative IDs.
 * seed is a uint32, default 0x5eed. Unknown identity fields and duplicates throw.
 * Missing measurements produce null totals, never zero imputation.
 */
export const FACTORS = Object.freeze(['mcp', 'sessionStart', 'otherHooks', 'skills'])
const METRICS = ['input', 'cached', 'output', 'uncached', 'cacheWeighted',
  'outputWeighted', 'weighted', 'time', 'calls']
const EFFECT_METRICS = ['weighted', 'time', 'calls', 'uncached', 'cacheWeighted', 'outputWeighted']
const BOOTSTRAP_SAMPLES = 2000
const definitions = Object.freeze({
  design: 'Bit indices are mcp=0, sessionStart=1, otherHooks=2, skills=3. Native=0, full=15. Every observed host requires every configured task, round and mask.',
  attempts: 'All received rows. Successes require valid=true and ok=true. Valid failures retain all measured costs. Invalid rows contribute no trusted measurements.',
  totals: 'A metric total is null unless every expected attempt has a valid measurement. collected and coverage describe available valid measurements. No collected measurements gives null.',
  averages: 'perAttempt divides complete totals by attempts. perSuccess divides all attempt costs, including valid failures, by successes. Zero denominators give null.',
  tokens: 'input includes cached. uncached=input-cached, cacheWeighted=0.1*cached, outputWeighted=5*output, weighted=input-0.9*cached+5*output. Optional reasoning is informational and is never added to output.',
  comparison: 'fullVsNative is full minus native, with totals, perAttempt and perSuccess reported separately. Positive cost differences mean more cost. time uses elapsedMs and calls uses calls.',
  shapley: 'Per-attempt mean marginal differences, averaged over all 24 factor orders. Interactions are shared among participating factors. Values sum to the perAttempt full-minus-native difference within the reported floating-point tolerance. These are descriptive allocations, without a causal interpretation.',
  contrasts: 'All contrasts use per-attempt means. fullMinusOne[i]=v(15)-v(15 without i). mcpOnlyVsNative=v(1)-v(0). interactionResidual=v(15)-v(0)-sum_i(v(1<<i)-v(0)), containing higher-order interactions once. Contrasts overlap with Shapley and each other and must not be added together.',
  bootstrap: 'Exploratory 95% percentile intervals from 2000 task-block resamples, using linear-interpolated 2.5% and 97.5% quantiles. Each sampled task retains every host, configured round and all 16 masks. No significance threshold or causal claim. One task yields degenerate intervals. Intervals are marginal, without multiplicity adjustment.',
  precision: 'Raw Shapley values are unchanged. shapleyPrecision reports residual=sum(phi)-delta and tolerance=64*Number.EPSILON*max(1,abs(delta),sum(abs(phi)),max(abs(coalition values))). Bootstrap reports maxAbsResidual, maxTolerance and maxResidualRatio across every resample. Residuals within tolerance are accepted. Nonfinite arithmetic or residuals exceeding tolerance throw RangeError.'
})

const record = (keys, fn) => Object.fromEntries(keys.map(key => [key, fn(key)]))
const sum = values => values.reduce((total, value) => total + value, 0)
const finite = value => {
  if (!Number.isFinite(value)) throw new RangeError('Nonfinite aggregate')
  return value
}
const divide = (values, denominator) => record(METRICS, key =>
  denominator && values[key] !== null ? finite(values[key] / denominator) : null)
const difference = (full, native) => record(METRICS, key =>
  full[key] === null || native[key] === null ? null : finite(full[key] - native[key]))

function ids(values, name, predicate) {
  if (!Array.isArray(values) || !values.length || !Array.from(values).every(predicate) ||
      new Set(values).size !== values.length) {
    throw new TypeError(name + ' must contain distinct valid IDs')
  }
  return [...values]
}

function measurement(value, name) {
  if (value === undefined || value === null) return null
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) {
    throw new TypeError(name + ' must be a finite nonnegative number or missing')
  }
  return value
}

function normalize(row, taskSet, roundSet) {
  if (!row || typeof row.host !== 'string' || !row.host.trim() ||
      !taskSet.has(row.task) || !roundSet.has(row.round) ||
      !Number.isInteger(row.mask) || row.mask < 0 || row.mask > 15 ||
      typeof row.valid !== 'boolean' || typeof row.ok !== 'boolean') {
    throw new TypeError('Invalid host/task/round/mask/valid/ok identity')
  }
  const usage = row.usage ?? {}
  if (typeof usage !== 'object' || Array.isArray(usage)) throw new TypeError('Invalid usage')
  const input = measurement(usage.input, 'input')
  const cached = measurement(usage.cached, 'cached')
  const output = measurement(usage.output, 'output')
  measurement(usage.reasoning, 'reasoning')
  if (input !== null && cached !== null && cached > input) {
    throw new RangeError('cached exceeds input')
  }
  const uncached = input !== null && cached !== null ? input - cached : null
  const metrics = { input, cached, output, uncached,
    cacheWeighted: cached === null ? null : finite(0.1 * cached),
    outputWeighted: output === null ? null : finite(5 * output),
    weighted: uncached === null || output === null ? null : finite(input - 0.9 * cached + 5 * output),
    time: measurement(row.elapsedMs, 'elapsedMs'), calls: measurement(row.calls, 'calls') }
  const missing = ['input', 'cached', 'output', 'time', 'calls'].filter(key => metrics[key] === null)
  return { host: row.host, task: row.task, round: row.round, mask: row.mask,
    valid: row.valid, ok: row.ok, missing,
    metrics: row.valid ? metrics : record(METRICS, () => null) }
}

function group(rows, expectedAttempts, mask) {
  const coverage = record(METRICS, key => rows.filter(row => row.metrics[key] !== null).length)
  const collected = record(METRICS, key => coverage[key]
    ? finite(sum(rows.filter(row => row.metrics[key] !== null).map(row => row.metrics[key]))) : null)
  const totals = record(METRICS, key => expectedAttempts > 0 && coverage[key] === expectedAttempts
    ? collected[key] : null)
  const successes = rows.filter(row => row.valid && row.ok).length
  return { mask, expectedAttempts, attempts: rows.length, successes,
    validAttempts: rows.filter(row => row.valid).length,
    complete: expectedAttempts > 0 && METRICS.every(key => coverage[key] === expectedAttempts),
    collected, coverage, totals, perAttempt: divide(totals, rows.length),
    perSuccess: divide(totals, successes) }
}

function summary(rows, expectedAttempts) {
  const groups = Array.from({ length: 16 }, (_, mask) =>
    group(rows.filter(row => row.mask === mask), expectedAttempts, mask))
  const native = groups[0]
  const full = groups[15]
  const fullVsNative = record(['totals', 'perAttempt', 'perSuccess'], key =>
    difference(full[key], native[key]))
  return { complete: groups.every(item => item.complete), groups, fullVsNative }
}

// Bound rounding by the coalition scale, including when large marginals cancel.
// The factor 64 covers the fixed, short weighted sums and final subtraction.
function attributionPrecision(values, delta, coalitionValues) {
  const residual = finite(sum(values) - delta)
  const scale = finite(Math.max(1, Math.abs(delta), sum(values.map(Math.abs)),
    ...coalitionValues.map(Math.abs)))
  const tolerance = 64 * Number.EPSILON * scale
  const withinTolerance = Math.abs(residual) <= tolerance
  if (!withinTolerance) throw new RangeError('Shapley residual exceeds floating-point tolerance')
  return { residual, tolerance, withinTolerance }
}

function effects(game) {
  const shapley = {}
  const shapleyPrecision = {}
  const delta = {}
  const fullMinusOne = {}
  const mcpOnlyVsNative = {}
  const interactionResidual = {}
  for (const metric of EFFECT_METRICS) {
    const v = game.map(cell => cell[metric])
    delta[metric] = finite(v[15] - v[0])
    const values = FACTORS.map((_, bit) => {
      let value = 0
      for (let mask = 0; mask < 16; mask++) {
        if (mask & (1 << bit)) continue
        const size = mask.toString(2).replaceAll('0', '').length
        value += (v[mask | (1 << bit)] - v[mask]) * [3, 1, 1, 3][size]
      }
      return finite(value / 12)
    })
    shapleyPrecision[metric] = attributionPrecision(values, delta[metric], v)
    shapley[metric] = record(FACTORS, factor => values[FACTORS.indexOf(factor)])
    fullMinusOne[metric] = record(FACTORS, factor => finite(v[15] - v[15 ^ (1 << FACTORS.indexOf(factor))]))
    mcpOnlyVsNative[metric] = finite(v[1] - v[0])
    interactionResidual[metric] = finite(delta[metric] - sum(FACTORS.map((_, bit) => v[1 << bit] - v[0])))
  }
  return { shapley, shapleyPrecision, delta, contrasts: { fullMinusOne, mcpOnlyVsNative, interactionResidual } }
}

function randomGenerator(seed) {
  let state = seed
  return () => {
    state = (state + 0x6d2b79f5) >>> 0
    let value = state
    value = Math.imul(value ^ (value >>> 15), value | 1)
    value ^= value + Math.imul(value ^ (value >>> 7), value | 61)
    return ((value ^ (value >>> 14)) >>> 0) / 4294967296
  }
}

function interval(values) {
  values.sort((a, b) => a - b)
  const quantile = probability => {
    const index = (values.length - 1) * probability
    const low = Math.floor(index)
    return values[low] + (values[Math.ceil(index)] - values[low]) * (index - low)
  }
  return [quantile(0.025), quantile(0.975)]
}

function bootstrap(blocks, seed) {
  const random = randomGenerator(seed)
  const differences = record(EFFECT_METRICS, () => [])
  const allocations = record(EFFECT_METRICS, () => record(FACTORS, () => []))
  const shapleyPrecision = record(EFFECT_METRICS, () => ({
    maxAbsResidual: 0, maxTolerance: 0, maxResidualRatio: 0, withinTolerance: true }))
  for (let replicate = 0; replicate < BOOTSTRAP_SAMPLES; replicate++) {
    const sample = Array.from({ length: blocks.length }, () => blocks[Math.floor(random() * blocks.length)])
    const game = Array.from({ length: 16 }, (_, mask) => record(EFFECT_METRICS, metric =>
      finite(sum(sample.map(block => block[mask][metric])) / blocks.length)))
    const result = effects(game)
    for (const metric of EFFECT_METRICS) {
      const check = result.shapleyPrecision[metric]
      const precision = shapleyPrecision[metric]
      precision.maxAbsResidual = Math.max(precision.maxAbsResidual, Math.abs(check.residual))
      precision.maxTolerance = Math.max(precision.maxTolerance, check.tolerance)
      precision.maxResidualRatio = Math.max(precision.maxResidualRatio, Math.abs(check.residual) / check.tolerance)
      differences[metric].push(result.delta[metric])
      for (const factor of FACTORS) allocations[metric][factor].push(result.shapley[metric][factor])
    }
  }
  return { method: 'task-block percentile', level: 0.95, exploratory: true,
    samples: BOOTSTRAP_SAMPLES, seed, taskCount: blocks.length, shapleyPrecision,
    fullVsNative: record(EFFECT_METRICS, metric => interval(differences[metric])),
    shapley: record(EFFECT_METRICS, metric => record(FACTORS, factor => interval(allocations[metric][factor]))) }
}

/** Return JSON-serializable summaries and complete-design per-attempt attribution.
 * Structural errors throw. Incomplete data returns summaries and diagnostics,
 * with shapley, contrasts and bootstrap all null. Never mutates rows or options.
 */
export function summarizeComponents(rows, { tasks, rounds, seed = 0x5eed } = {}) {
  tasks = ids(tasks, 'tasks', task => typeof task === 'string' && task.trim().length > 0)
  if (Number.isSafeInteger(rounds) && rounds > 0) {
    rounds = Array.from({ length: rounds }, (_, index) => index + 1)
  }
  rounds = ids(rounds, 'rounds', round => Number.isSafeInteger(round) && round >= 0)
  if (!Number.isInteger(seed) || seed < 0 || seed > 0xffffffff) throw new TypeError('seed must be uint32')
  if (!Array.isArray(rows)) throw new TypeError('rows must be an array')
  const taskSet = new Set(tasks)
  const roundSet = new Set(rounds)
  const index = new Map()
  const issues = []
  const normalized = Array.from(rows, row => {
    const item = normalize(row, taskSet, roundSet)
    const key = JSON.stringify([item.host, item.task, item.round, item.mask])
    if (index.has(key)) throw new Error('Duplicate host/task/round/mask ' + key)
    index.set(key, item)
    const identity = { host: item.host, task: item.task, round: item.round, mask: item.mask }
    if (!item.valid) issues.push({ kind: 'invalid', ...identity })
    if (item.missing.length) issues.push({ kind: 'missing_metrics', ...identity, metrics: item.missing })
    return item
  })
  const hostIds = [...new Set(normalized.map(row => row.host))].sort()
  // Canonical design order also makes bootstrap invariant to input row order.
  const ordered = []
  for (const host of hostIds) for (const task of tasks) for (const round of rounds) {
    for (let mask = 0; mask < 16; mask++) {
      const row = index.get(JSON.stringify([host, task, round, mask]))
      if (row) ordered.push(row)
      else issues.push({ kind: 'missing_row', host, task, round, mask })
    }
  }
  if (!hostIds.length) issues.push({ kind: 'no_rows' })
  const expected = tasks.length * rounds.length
  const hosts = hostIds.map(host => ({ host,
    ...summary(ordered.filter(row => row.host === host), expected) }))
  const overall = summary(ordered, expected * hosts.length)
  const complete = hosts.length > 0 && overall.complete
  const report = { factors: [...FACTORS], design: { tasks, rounds, seed }, definitions,
    complete, issues, hosts, overall, shapley: null, shapleyPrecision: null, contrasts: null, bootstrap: null }
  if (complete) {
    const result = effects(overall.groups.map(item => item.perAttempt))
    report.shapley = result.shapley
    report.shapleyPrecision = result.shapleyPrecision
    report.contrasts = result.contrasts
    const blocks = tasks.map(task => Array.from({ length: 16 }, (_, mask) =>
      record(EFFECT_METRICS, metric => finite(sum(ordered.filter(row => row.task === task && row.mask === mask)
        .map(row => row.metrics[metric])) / (hosts.length * rounds.length)))))
    report.bootstrap = bootstrap(blocks, seed)
  }
  return report
}

export function componentSummary(rows, plan) {
  const options = { tasks: plan.tasks, rounds: plan.rounds, seed: plan.seed }
  const primary = summarizeComponents(rows.filter(row => row.arm !== 'empty'), options)
  if (!Object.values(plan.arms).some(arms => arms.some(arm => arm.id === 'empty'))) return primary
  const adjusted = summarizeComponents(rows.filter(row => row.arm !== 'native')
    .map(row => row.arm === 'empty' ? { ...row, mask: 0 } : row), options)
  adjusted.definitions = { ...adjusted.definitions, design: 'Mask 0 loads the same plugin with all four components off. Other masks are unchanged.' }
  const complete = primary.complete && adjusted.complete
  return { ...primary, complete, pluginOffBaseline: adjusted }
}
