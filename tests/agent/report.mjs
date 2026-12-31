import { tasks } from './fixtures.mjs'
import { groups as surfaceGroups } from './surface.mjs'
import { studyTasks } from './study-tasks.mjs'

// Replay uses the original plan even when one host has no completed trials.
function reportHosts(models) {
  const hosts = models ? Object.keys(models) : ['codex', 'agy']
  if (!hosts.length || hosts.some(host => !['codex', 'agy'].includes(host))) throw new Error('Invalid benchmark hosts')
  return hosts
}
const repositoryIds = new Set(studyTasks.filter(task => task.repo).map(task => task.id))
const natural = tasks.filter(task => !task.capability).map(task => task.id)
const guided = tasks.filter(task => task.capability)
const capabilities = new Set(guided.map(task => task.capability))
const comparisonIds = ['callers', 'eta', 'pack_context']

export function comparisonTasks(task) {
  if (task === undefined) return comparisonIds
  if (!comparisonIds.includes(task)) throw new Error('Expected one of ' + comparisonIds.join(', '))
  return [task]
}

function total(rows, value) {
  if (!rows.length) return null
  let sum = 0
  for (const row of rows) {
    const n = value(row)
    if (!Number.isFinite(n) || n < 0) return null
    sum += n
  }
  return sum
}

function measured({ usage }) {
  if (!usage) return false
  const { input, cached, output } = usage
  return [input, cached, output].every(n => Number.isSafeInteger(n) && n >= 0) &&
    cached <= input && input + output > 0
}

function aggregate(rows, complete) {
  const successes = rows.filter(row => row.valid && row.ok).length
  const input = total(rows, row => row.usage?.input)
  const cached = total(rows, row => row.usage?.cached)
  const output = total(rows, row => row.usage?.output)
  const missingUsage = rows.filter(row => !measured(row)).length
  const hasUsage = rows.length > 0 && !missingUsage
  const rawTokens = hasUsage ? input + output : null
  const proxyCost = hasUsage ? (10 * input - 9 * cached + 50 * output) / 10 : null
  const perSuccess = value => complete && successes && hasUsage ? value / successes : null
  const tools = new Map()
  for (const row of rows) {
    for (const name of row.tools) tools.set(name, (tools.get(name) ?? 0) + 1)
  }
  return {
    attempts: rows.length, successes, invalid: rows.filter(row => !row.valid).length,
    successRate: complete ? successes / rows.length : null,
    exposed: rows.filter(row => row.exposed).length, tools: Object.fromEntries(tools),
    calls: total(rows, row => row.calls), failures: total(rows, row => row.failures),
    retries: total(rows, row => row.retries), elapsedMs: total(rows, row => row.elapsedMs),
    duplicateBytes: total(rows, row => row.duplicateBytes),
    input, cached, output, reasoning: total(rows, row => row.usage?.reasoning),
    cacheShare: hasUsage && input ? cached / input : null,
    missingUsage, rawTokens, proxyCost,
    rawTokensPerSuccess: perSuccess(rawTokens),
    proxyCostPerSuccess: perSuccess(proxyCost),
    undiscountedCostPerSuccess: perSuccess(input + 5 * output),
  }
}

function surfaceAggregate(rows, complete) {
  const stats = aggregate(rows, complete)
  const successes = new Map()
  const trials = new Map()
  for (const row of rows) {
    const used = new Set()
    for (const { tool, ok } of row.bench) {
      if (!ok) continue
      successes.set(tool, (successes.get(tool) ?? 0) + 1)
      used.add(tool)
    }
    for (const tool of used) trials.set(tool, (trials.get(tool) ?? 0) + 1)
  }
  stats.mcpSuccesses = Object.fromEntries(successes)
  stats.mcpTrials = Object.fromEntries(trials)
  stats.approvalBlocks = total(rows, row => row.approvalBlocks)
  stats.blockedTrials = rows.filter(row => row.approvalBlocks > 0).length
  if (!complete) {
    stats.rawTokens = null
    stats.proxyCost = null
  }
  return { ...stats, complete }
}

function surfaceGroup(rows, rounds, taskIds) {
  const byTask = Object.fromEntries(taskIds.map(task => {
    const attempts = rows.filter(row => row.task === task)
    const complete = attempts.length === rounds && attempts.every(row => row.valid) &&
      new Set(attempts.map(row => row.round)).size === rounds
    return [task, surfaceAggregate(attempts, complete)]
  }))
  const complete = taskIds.every(task => byTask[task].complete)
  const subtotal = ids => surfaceAggregate(rows.filter(row => ids.includes(row.task)), ids.every(id => byTask[id].complete))
  const repositories = taskIds.filter(id => repositoryIds.has(id))
  const fixtures = taskIds.filter(id => !repositoryIds.has(id))
  return {
    ...surfaceAggregate(rows, complete), byTask,
    ...(repositories.length && fixtures.length && { byWorkload: {
      repositories: subtotal(repositories), fixtures: subtotal(fixtures),
    } }),
    denied: total(rows, row => row.denied),
    taskPasses: rows.filter(row => row.valid && row.passed && row.inScope).length,
    schemaBytes: total(rows, row => row.schemaBytes),
    instructionsBytes: total(rows, row => row.instructionsBytes),
  }
}

export function summarizeSurface(rows, rounds, taskIds, selected = surfaceGroups, models) {
  const hosts = reportHosts(models)
  if (!Number.isSafeInteger(rounds) || rounds < 1) throw new Error('Expected a positive round count')
  if (!Array.isArray(taskIds) || !taskIds.length || new Set(taskIds).size !== taskIds.length ||
      !taskIds.every(id => typeof id === 'string' && id.trim())) throw new Error('Expected unique surface task IDs')
  for (const row of rows) {
    const { host, group, task, round, bench } = row
    if (!hosts.includes(host) || !selected.includes(group) || !taskIds.includes(task) ||
        !Number.isSafeInteger(round) || round < 1 || round > rounds ||
        typeof row.valid !== 'boolean' || typeof row.ok !== 'boolean' || typeof row.exposed !== 'boolean' ||
        !Array.isArray(row.tools) || !Array.isArray(bench) ||
        !bench.every(call => typeof call?.tool === 'string' && call.tool && typeof call.ok === 'boolean')) {
      throw new Error('Unexpected surface row: ' + [host, task, group, round].join('/'))
    }
  }
  const results = {}
  let complete = true
  for (const host of hosts) {
    const groups = {}
    for (const group of selected) {
      const samples = rows.filter(row => row.host === host && row.group === group)
      groups[group] = surfaceGroup(samples, rounds, taskIds)
      if (!groups[group].complete) complete = false
    }
    results[host] = { groups }
  }
  return { complete, hosts: results }
}

function difference(full, control) {
  const metrics = [
    'successes', 'successRate', 'calls', 'failures', 'retries', 'duplicateBytes', 'elapsedMs',
    'cacheShare', 'rawTokens', 'proxyCost', 'rawTokensPerSuccess', 'proxyCostPerSuccess', 'undiscountedCostPerSuccess',
  ]
  return Object.fromEntries(metrics.map(key => [
    key, full[key] == null || control[key] == null ? null : full[key] - control[key],
  ]))
}

function compare(rows, tasks, control, rounds) {
  const groups = {}
  const issues = []
  for (const group of [control, 'full']) {
    const previousIssues = issues.length
    const attempts = rows.filter(row => row.group === group && tasks.includes(row.task))
    const index = new Map()
    for (const row of attempts) {
      const key = row.task + '/' + row.round
      index.set(key, (index.get(key) ?? 0) + 1)
    }
    for (const task of tasks) {
      for (let round = 1; round <= rounds; round++) {
        const count = index.get(task + '/' + round) ?? 0
        if (count !== 1) issues.push({ group, task, round, count })
      }
    }
    if (group === control && control !== 'baseline') {
      const unexpectedExposure = attempts.filter(row => row.exposed).length
      if (unexpectedExposure) issues.push({ group, unexpectedExposure })
    }
    groups[group] = aggregate(attempts, issues.length === previousIssues && attempts.every(row => row.valid))
  }
  const complete = !issues.length && !groups.full.invalid && !groups[control].invalid
  return {
    control, groups, issues, complete,
    delta: complete ? difference(groups.full, groups[control]) : null,
  }
}

export function summarize(rows, rounds = rows.reduce((max, row) => Math.max(max, row.round), 1), study = {}) {
  const hosts = reportHosts(study.models)
  const { example, inventory, baseline } = study
  if (!Number.isSafeInteger(rounds) || rounds < 1) throw new Error('Expected a positive round count')
  if (example !== undefined && !capabilities.has(example)) throw new Error('Unknown capability example')
  if (inventory !== undefined && (example || !natural.includes(inventory))) throw new Error('Invalid inventory study')
  if (baseline ? example || inventory : study.task !== undefined) throw new Error('Invalid comparison study')
  const selected = baseline ? comparisonTasks(study.task) : null
  const unguided = inventory ? [inventory] : natural
  const targets = inventory ? [] : example ? [example] : capabilities
  for (const row of rows) {
    const { host, task, group, round } = row
    const fixture = tasks.find(item => item.id === task)
    const control = baseline ? 'baseline' : fixture?.capability ? 'no-' + fixture.capability : 'native'
    if (!hosts.includes(host) || !fixture || (example && fixture.capability !== example) || (inventory && task !== inventory) ||
        (selected && !selected.includes(task)) || ![control, 'full'].includes(group) ||
        !Number.isSafeInteger(round) || round < 1 || round > rounds ||
        typeof row.valid !== 'boolean' || typeof row.ok !== 'boolean' || typeof row.exposed !== 'boolean') {
      throw new Error('Unexpected benchmark row: ' + [host, task, group, round].join('/'))
    }
  }
  const results = {}
  for (const host of hosts) {
    const samples = rows.filter(row => row.host === host)
    if (selected) {
      const comparison = compare(samples, selected, 'baseline', rounds)
      comparison.byTask = Object.fromEntries(selected.map(id => [id, compare(samples, [id], 'baseline', rounds)]))
      results[host] = { comparison }
      continue
    }
    const ablations = {}
    for (const capability of targets) {
      const ids = guided.filter(task => task.capability === capability).map(task => task.id)
      ablations[capability] = compare(samples, ids, 'no-' + capability, rounds)
    }
    const overall = example ? null : compare(samples, unguided, 'native', rounds)
    if (overall) {
      overall.byTask = Object.fromEntries(unguided.map(id => [id, compare(samples, [id], 'native', rounds)]))
    }
    results[host] = { natural: overall, ablations }
  }
  return {
    rounds,
    interpretation: 'Small-sample descriptive comparisons within each host. Delta is full minus control. ' +
      'Proxy units = input - 0.9 × cached + 5 × output, including failed attempts. ' +
      'Undiscounted reprices the same input at full weight. Reasoning is part of output. ' +
      (baseline
        ? 'Both binaries expose all four tools. Exposed counts effective dependency packs on pack_context and successful bench calls elsewhere.'
        : 'Exposed counts attempts with a successful bench call (natural) ' +
          'or an effective target hit (guided). Guided deltas measure availability, not actual use.'),
    hosts: results,
  }
}
