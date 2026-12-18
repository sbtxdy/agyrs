// Opt-in companion for phase1-history. The libtest process sees only the
// archived working directory and query. All labels stay in the scorer here.
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { scoreRanking, summarizeRanking } from './phase1-ranking.mjs'

export function buildProbe(root) {
  const result = spawnSync('cargo', [
    'test', '--release', '--locked', '-p', 'agyrs-analyze', '--lib', '--no-run', '--message-format=json-render-diagnostics',
  ], { cwd: root, windowsHide: true, stdio: ['ignore', 'pipe', 'inherit'], encoding: 'utf8', maxBuffer: 64 << 20 })
  assert.ifError(result.error)
  assert.equal(result.status, 0, 'Could not build the task_context test probe')
  const artifacts = result.stdout.trim().split(/\r?\n/).map(line => JSON.parse(line))
  const probe = artifacts.find(row => row.reason === 'compiler-artifact' && row.target.name === 'agyrs_analyze' && row.profile.test)
  assert.ok(probe?.executable, 'Missing agyrs-analyze test executable')
  return probe.executable
}

// Preserve all three slots, including two lines in one file. A matching path
// earns file credit only, independently of the stricter symbol/line oracle.
export function scoreDiagnostics(stdout, runs, targets) {
  // With one libtest thread, the first record shares the test status line.
  const lines = stdout.replace(/^test [\w:]+ \.\.\. /gm, '').split(/\r?\n/)
  const records = prefix => lines.filter(line => line.startsWith(prefix)).map(line => JSON.parse(line.slice(prefix.length)))
  const samples = records('AGYRS_PROFILE ')
  const local = records('AGYRS_LOCAL ')
  assert.equal(local.length, 1, 'Expected one local retrieval per fixture')
  assert.deepEqual(samples.map(row => row.temperature), ['cold', 'warm'])
  const profiles = {}
  for (const [index, sample] of samples.entries()) {
    const { temperature, text, coverage, stagesNs, counts, totalNs } = sample
    const run = runs[index]
    assert.equal(temperature, run.temperature)
    const measured = scoreRanking(text, coverage, targets)
    assert.deepEqual(measured.implementation, run.implementation, 'MCP and test probe disagree on implementation locations')
    assert.equal(coverage.scan_complete, run.scanComplete, 'MCP and test probe disagree on scan coverage')
    assert.equal(coverage.results_omitted, run.resultsOmitted, 'MCP and test probe disagree on omitted results')
    if (run.viewRev) assert.ok(text.includes('[view_rev:' + run.viewRev + ']'), 'MCP and test probe disagree on view_rev')
    for (const name of ['parse', 'setup', 'walk', 'lookup', 'collect', 'score', 'rerank', 'evidence', 'finish']) {
      assert.ok(Object.hasOwn(stagesNs, name), 'Missing stage ' + name)
    }
    assert.ok(Object.values(stagesNs).every(ns => Number.isSafeInteger(ns) && ns >= 0))
    assert.equal(Object.values(stagesNs).reduce((sum, value) => sum + value, 0), totalNs)
    assert.ok(counts.collect <= counts.walk && counts.rerank <= counts.score)
    profiles[temperature] = { stagesNs, totalNs, counts }
  }
  const paths = new Set(targets.map(entry => entry.path))
  const rank = rows => rows.slice(0, 3).findIndex(path => paths.has(path)) + 1 || null
  const [corpus] = local
  for (const paths of [corpus.direct, corpus.related]) {
    assert.ok(Array.isArray(paths) && paths.length <= 3 && paths.every(path => typeof path === 'string'))
  }
  for (const ns of [corpus.buildNs, corpus.queryNs]) assert.ok(Number.isSafeInteger(ns) && ns >= 0)
  const fileRanks = {
    taskContext: rank(runs[0].implementation.map(row => row.path)),
    direct: rank(corpus.direct),
    related: rank(corpus.related),
  }
  return { profiles, corpus, fileRanks }
}

function distribution(values) {
  const sorted = values.toSorted((a, b) => a - b)
  const middle = Math.floor(sorted.length / 2)
  const medianNs = (sorted[middle] + sorted[sorted.length - 1 - middle]) / 2
  return { samples: sorted.length, medianMs: medianNs / 1e6, p95Ms: sorted[Math.ceil(sorted.length * 0.95) - 1] / 1e6 }
}

function profileSummary(samples) {
  // Optional stages are timed only when executed. Keep their own sample counts.
  const stages = Object.groupBy(samples.flatMap(row => Object.entries(row.stagesNs)), ([stage]) => stage)
  return {
    total: distribution(samples.map(row => row.totalNs)),
    ...Object.fromEntries(Object.entries(stages).map(([key, rows]) => [key, distribution(rows.map(([, ns]) => ns))])),
  }
}

function groupSummary(tasks) {
  const diagnostics = tasks.map(task => task.diagnostics)
  const ranking = key => {
    const rows = diagnostics.map(({ fileRanks }) => ({ rank: fileRanks[key], missReasons: [] }))
    const { hitAt1, hitAt3, mrrAt3 } = summarizeRanking(rows)
    return { hitAt1, hitAt3, mrrAt3 }
  }
  return {
    fixtures: tasks.length,
    cold: profileSummary(diagnostics.map(row => row.profiles.cold)),
    warm: profileSummary(diagnostics.map(row => row.profiles.warm)),
    build: distribution(diagnostics.map(row => row.corpus.buildNs)),
    query: distribution(diagnostics.map(row => row.corpus.queryNs)),
    fileRanking: { taskContext: ranking('taskContext'), direct: ranking('direct'), related: ranking('related') },
    relatedGains: diagnostics.filter(({ fileRanks }) => !fileRanks.taskContext && fileRanks.related).length,
    relatedLosses: diagnostics.filter(({ fileRanks }) => fileRanks.taskContext && !fileRanks.related).length,
    relatedOnly: diagnostics.filter(({ fileRanks }) => !fileRanks.taskContext && !fileRanks.direct && fileRanks.related).length,
  }
}

export function summarizeDiagnostics(results) {
  const groups = Object.groupBy(results.filter(task => task.diagnostics), task => task.group)
  return Object.fromEntries(Object.entries(groups).map(([group, tasks]) => [group, groupSummary(tasks)]))
}
