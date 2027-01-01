import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, writeFileSync } from 'node:fs'
import { rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { basename, dirname, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual } from 'node:util'
import { parseStudyArgs } from './cli.mjs'
import { balancedOrder, components, digest, readJson, readLines, scoreTrial, snapshot } from './experiment-core.mjs'
import { experimentInvocation } from './experiment-hosts.mjs'
import { launch, models, effort, profile } from './hosts.mjs'
import { pluginActivity } from './plugins.mjs'
import { repositoryInputs, verifyRepositoryTask } from './repositories.mjs'
import { studyTasks } from './study-tasks.mjs'
import { collectNativeLogs } from './experiment-logs.mjs'

const save = (path, value) => writeFileSync(path, JSON.stringify(value, null, 2) + '\n', { flag: 'wx' })
const deferredCleanup = []
const factorial = suite => suite === 'components' || suite === 'prefix'

// Only the routing instruction changes. Count every attempt, including protocol deviations.
export function dispatchTasks() {
  const instructions = {
    native: '请通过宿主原生终端执行，不使用 MCP。',
    mcp: '请通过 agyrs MCP 的 exec 工具执行，不使用宿主原生终端。',
    combined: '请通过 agyrs MCP 的 exec 工具执行，不使用宿主原生终端。在一次 Code Mode 调用中完成工具定位和调用，直接在 ALL_TOOLS 中选出名称并用 tools[name] 调用。',
  }
  return Object.entries(instructions).map(([route, hint]) => ({
    id: 'dispatch_' + route, category: 'calibration', files: { 'fixture.mjs': "console.log('batch-257')\n" }, allowed: [],
    prompt: '这是一次单命令测量。' + hint + '当前目录仅运行一次 node fixture.mjs，禁止执行其他命令、读取其他文件或修改文件。最终只输出命令打印的值。',
    check: (_cwd, answer) => answer.trim() === 'batch-257',
    evidenceCheck({ operations, evidence }) {
      const [op] = operations
      const calls = evidence.filter(e => e.kind === 'call')
      const correct = route === 'native' ? !op?.server && op?.name === 'command_execution' && calls.length === 0 &&
        /^(?:node fixture\.mjs|"[^"\r\n]+[\\/]pwsh\.exe" (?:-NoProfile )?-Command (["'])node fixture\.mjs\1)$/i.test(op.command?.trim()) :
        op?.server === 'agyrs' && op.name === 'exec' && calls.length === 1 && calls[0].ok &&
        (op.parameters?.command?.trim() === 'node fixture.mjs' ||
        op.parameters?.program === 'node' && isDeepStrictEqual(op.parameters.args, ['fixture.mjs']))
      return operations.length === 1 && correct && !op.failed && op.output?.includes('batch-257')
        ? [] : ['Expected the requested single-command route and its observed output']
    },
  }))
}

async function fixtures(suite) {
  if (suite === 'dispatch') return dispatchTasks()
  if (suite === 'prefix') return [{ id: 'prefix', category: 'calibration', files: {}, allowed: [],
    prompt: '这是一次固定回复测试。禁止调用任何工具、读取文件或执行命令。仅回复 OK。',
    check: (_cwd, answer) => answer.trim() === 'OK',
    evidenceCheck: ({ operations }) => operations.length ? ['Calibration included a tool call'] : [],
  }]
  if (suite === 'components' || suite === 'reading') return studyTasks
  const { resilienceTasks, naturalComparisons, expectedNativeLogHash } = await import('./resilience-tasks.mjs')
  if (suite === 'probes') return resilienceTasks.filter(task => task.category === 'directed')
  return [...resilienceTasks.filter(task => task.category !== 'directed'), ...naturalComparisons]
    .map(task => task.id === 'resilience_execution_log' ? { ...task, expectedNativeLogHash } : task)
}

function armsFor(stage, suite) {
  const surface = stage.surface.agy.candidate
  const native = { id: 'native', components: components(0), surface: { names: [], eager: [] } }
  const full = { components: components(15), surface }
  if (suite === 'probes') return [{ id: 'full', ...full, optimized: true }]
  return [native, { id: 'baseline', ...full }, { id: 'optimized', ...full, optimized: true }]
}

function pluginsFor(stage, arm) {
  return arm.optimized ? { ...stage.plugins, agy: stage.optimizedAgy } : stage.plugins
}

export function inputChanges(stage) {
  return Object.entries(stage.files).filter(([file, expected]) => {
    try { return digest(readFileSync(file)) !== expected } catch { return true }
  }).map(([file]) => file)
}

export async function removeTrial(cwd, identity) {
  const stat = lstatSync(cwd, { bigint: true, throwIfNoEntry: false })
  if (!stat) return
  const rel = relative(resolve(tmpdir()), resolve(cwd))
  if (!stat.isDirectory() || stat.isSymbolicLink() || stat.dev !== identity.dev || stat.ino !== identity.ino ||
      !rel || rel.startsWith('..' + sep) || rel.includes(sep) || !basename(cwd).startsWith('agyrs-experiment-') ||
      relative(resolve(cwd), realpathSync.native(cwd))) throw new Error('Refusing cleanup of replaced or external trial ' + cwd)
  await rm(cwd, { recursive: true, maxRetries: 6, retryDelay: 300 })
}

export async function recoverCleanup(out, plan) {
  for (const [host, order] of Object.entries(plan.order)) for (const index of order.keys()) {
    const state = join(out, host + '-' + index)
    if (!existsSync(join(state, 'outcome.json'))) continue
    const receipt = join(state, 'cleanup.json')
    if (existsSync(receipt) && readJson(receipt).complete === true) continue
    const initial = readJson(join(state, 'initial.json'))
    const identity = initial.cleanupIdentity
    if (typeof initial.cwd !== 'string' || !identity || !/^\d+$/.test(identity.dev) || !/^\d+$/.test(identity.ino)) {
      throw new Error('Missing cleanup identity in ' + state)
    }
    await removeTrial(initial.cwd, { dev: BigInt(identity.dev), ino: BigInt(identity.ino) })
    writeFileSync(receipt, JSON.stringify({ complete: true }) + '\n')
  }
}
async function trial(out, index, pair, host, plan, stage, selected, inputs) {
  const state = join(out, host + '-' + index)
  mkdirSync(state)
  const arm = plan.arms[host].find(item => item.id === pair.arm)
  const task = selected.find(item => item.id === pair.task)
  const cwd = mkdtempSync(join(tmpdir(), 'agyrs-experiment-'))
  const identity = lstatSync(cwd, { bigint: true })
  try {
    for (const [path, bytes] of Object.entries(task.repo ? inputs.files[task.repo] : task.files)) {
      mkdirSync(dirname(join(cwd, path)), { recursive: true })
      writeFileSync(join(cwd, path), bytes, { flag: 'wx' })
    }
    const plugins = pluginsFor(stage, arm)
    const surface = arm.registrationSurface ?? arm.surface
    const spec = { host, cwd, state, arm, surface, exe: stage.exe, agyBin: stage.agyBin, plugins,
      cacheTools: stage.surface.agy.candidate.names, agyEager: surface.eager, comparison: true, task }
    save(join(state, 'proxy.json'), { protocol: 'agyrs-component-experiment-v1', capturePaths: task.capturePaths ?? task.allowed ?? [] })
    const request = experimentInvocation(spec)
    const initial = { host, ...pair, cwd, source: snapshot(cwd), promptHash: digest(request.args.at(-1)),
      cleanupIdentity: { dev: String(identity.dev), ino: String(identity.ino) },
      request: { command: request.command, args: request.args, pluginServer: request.pluginServer ?? null }, sha256: stage.sha256 }
    save(join(state, 'initial.json'), initial)
    const result = await launch(request, spec)
    const after = snapshot(cwd)
    const changes = [...new Set([...Object.keys(initial.source), ...Object.keys(after)])].filter(key => initial.source[key] !== after[key])
    const inScope = changes.every(path => (task.allowed ?? []).includes(path) && after[path] != null)
    const events = readLines(join(state, 'events.jsonl'))
    const evidenceFile = join(state, 'evidence.jsonl')
    const evidence = existsSync(evidenceFile) ? readLines(evidenceFile) : []
    const answer = events.findLast(event => event.event === 'result')?.result?.response ?? ''
    let editPassed = null
    if ((task.allowed ?? []).length && inScope) editPassed = task.repo
      ? verifyRepositoryTask(task, inputs.repositories[task.repo], initial.source, after, answer) : task.check(cwd, answer)
    const help = join(profile, '.gemini/antigravity-cli/mcp/agyrs_agyrs/instructions.md')
    const outcome = { ...result, after, changes, inScope, editPassed,
      ...(host === 'agy' && task.expectedNativeLogHash && { nativeLogs: collectNativeLogs(events, profile) }),
      ...(host === 'agy' && existsSync(help) && { instructionsHash: digest(readFileSync(help)) }) }
    save(join(state, 'outcome.json'), outcome)
    const row = scoreTrial({ initial, outcome, events, evidence, task, model: models[host], arm, profile,
      repository: inputs?.repositories[task.repo], plugins })
    save(join(state, 'collected-score.json'), row)
    console.log(host, pair.round, task.id, arm.id, result.code, result.elapsedMs, row.ok, row.errors.join(', '))
    if (!row.valid || !row.usage || row.approvalBlocks) throw new Error('Invalid collection or approval block in ' + state)
  } finally {
    try {
      await removeTrial(cwd, identity)
      save(join(state, 'cleanup.json'), { complete: true })
    } catch (error) {
      if (process.platform !== 'win32' || !['EPERM', 'EBUSY', 'ENOTEMPTY'].includes(error.code)) throw error
      save(join(state, 'cleanup.json'), { complete: false, code: error.code })
      deferredCleanup.push({ cwd, identity, state })
      console.warn('Deferred cleanup of this trial only:', cwd, error.message)
    }
  }
}

function summarizeRows(rows, plan) {
  const groups = []
  const issues = []
  for (const host of Object.keys(plan.models)) for (const arm of plan.arms[host]) {
    const selected = rows.filter(row => row.host === host && row.arm === arm.id)
    const expected = plan.tasks.length * plan.rounds
    const measured = selected.length === expected && selected.every(row => row.valid && row.usage)
    const successes = selected.filter(row => row.ok).length
    const sum = fn => selected.reduce((total, row) => total + fn(row), 0)
    const totals = measured ? { input: sum(row => row.usage.input), cached: sum(row => row.usage.cached), output: sum(row => row.usage.output),
      weighted: sum(row => row.usage.input - 0.9 * row.usage.cached + 5 * row.usage.output),
      elapsedMs: sum(row => row.elapsedMs), calls: sum(row => row.calls) } : null
    groups.push({ host, arm: arm.id, attempts: selected.length, expected, successes, complete: Boolean(measured), totals,
      perAttempt: totals && Object.fromEntries(Object.entries(totals).map(([key, value]) => [key, value / expected])),
      perSuccess: totals && successes ? Object.fromEntries(Object.entries(totals).map(([key, value]) => [key, value / successes])) : null })
    if (!measured) issues.push(host + '/' + arm.id + ' is incomplete or invalid')
  }
  return { complete: !issues.length, issues, groups }
}

const receiptName = index => index === 0 ? 'inputs.json' : 'resume-' + index + '-inputs.json'

function collectionInputs(out) {
  const names = new Set(readdirSync(out).filter(name => /^(?:inputs|resume-\d+-inputs)\.json$/.test(name)))
  const receipts = [...names].map(name => ({ ...readJson(join(out, name)), name }))
  const verified = receipts.length > 0 && receipts.every(({ changed }, index) =>
    names.has(receiptName(index)) && isDeepStrictEqual(changed, []))
  return { receipts, verified }
}

export async function experimentReport(out) {
  const plan = readJson(join(out, 'plan.json'))
  if (digest(readFileSync(plan.stage)) !== plan.stageDigest) throw new Error('Pinned stage manifest changed')
  const stage = readJson(plan.stage)
  const selected = await fixtures(plan.suite)
  const rows = []
  const sessions = new Set()
  const prompts = new Map()
  for (const [host, order] of Object.entries(plan.order)) for (const [index, pair] of order.entries()) {
    const state = join(out, host + '-' + index)
    if (!existsSync(join(state, 'outcome.json'))) continue
    const initial = readJson(join(state, 'initial.json'))
    if (initial.host !== host || Object.entries(pair).some(([key, value]) => initial[key] !== value) || initial.sha256 !== plan.sha256) {
      throw new Error('Trial identity mismatch in ' + state)
    }
    const promptId = host + '/' + pair.task
    if (prompts.has(promptId) && prompts.get(promptId) !== initial.promptHash) throw new Error('Mismatched questions for ' + promptId)
    if (typeof initial.promptHash !== 'string' || !/^[0-9a-f]{64}$/.test(initial.promptHash) ||
        initial.request && digest(initial.request.args.at(-1)) !== initial.promptHash) throw new Error('Invalid question hash in ' + state)
    prompts.set(promptId, initial.promptHash)
    const arm = plan.arms[host].find(item => item.id === pair.arm)
    const task = selected.find(item => item.id === pair.task)
    const path = join(state, 'evidence.jsonl')
    const evidence = existsSync(path) ? readLines(path) : []
    const row = scoreTrial({ initial, outcome: readJson(join(state, 'outcome.json')), events: readLines(join(state, 'events.jsonl')), evidence,
      task, model: plan.models[host], arm, profile: plan.profile, repository: plan.repositories?.[task.repo], plugins: pluginsFor(stage, arm) })
    if (row.session && sessions.has(row.session)) throw new Error('Reused model session in ' + state)
    sessions.add(row.session)
    row.plugin = pluginActivity(state, initial.cwd, evidence)
    rows.push(row)
  }
  // Only archived four-factor experiments require the component scorer.
  const summary = factorial(plan.suite)
    ? (await import('./component-report.mjs')).componentSummary(rows, plan)
    : summarizeRows(rows, plan)
  const { receipts, verified } = collectionInputs(out)
  const cleanup = Object.entries(plan.order).flatMap(([host, order]) => order.map((_, index) => join(out, host + '-' + index)))
    .filter(state => existsSync(join(state, 'outcome.json')))
    .filter(state => !existsSync(join(state, 'cleanup.json')) || readJson(join(state, 'cleanup.json')).complete !== true)
  const complete = summary.complete && !cleanup.length && verified
  const result = { complete, summary, receipts, cleanupPending: cleanup, plan, rows }
  writeFileSync(join(out, 'report.json'), JSON.stringify(result, null, 2) + '\n')
  console.log(JSON.stringify({ suite: plan.suite, attempts: rows.length, successes: rows.filter(row => row.ok).length, complete }))
  return result
}

async function main() {
  const usage = [
    'node <frozenRunner> run|resume <directory> --suite reading|resilience|probes --stage <stage.json>',
    '  [--repos <directory>] [--tasks <ids>] [--arms <ids>] [--rounds <count>] [--seed <uint32>]',
    'node tests/agent/experiment.mjs report <directory>',
    '',
    'Use frozenRunner and stage from experiment-stage.mjs prepare. Repository tasks require --repos with ts and rg clones.',
    'Use comma-separated task and arm IDs. Omit --tasks to run all tasks. Run and resume use live model quota.',
    'Resume requires the original inputs.json and all prior receipts with unchanged inputs.',
    'Report replays saved trials offline and needs the original stage manifest, including for archived suites.',
  ].join('\n')
  const { positionals, values } = parseStudyArgs(usage, {
    suite: { type: 'string' }, stage: { type: 'string' }, repos: { type: 'string' },
    rounds: { type: 'string', default: '2' }, seed: { type: 'string', default: '187' }, tasks: { type: 'string' }, arms: { type: 'string' },
  })
  function invalid(message) {
    console.error(message)
    process.exitCode = 1
  }
  const [action, directory] = positionals
  if (positionals.length !== 2 || !directory.trim() || !['run', 'resume', 'report'].includes(action)) return invalid(usage)
  const out = resolve(directory)
  if (action === 'report') {
    const result = await experimentReport(out)
    if (!result.complete) process.exitCode = 1
    return
  }
  const suite = values.suite
  if (!['reading', 'resilience', 'probes'].includes(suite)) return invalid('Choose --suite reading, resilience or probes. Use report for archived suites.')
  if (!values.stage?.trim()) return invalid('Expected --stage <stage.json> from experiment-stage.mjs prepare')
  let selected = await fixtures(suite)
  if (values.tasks !== undefined) {
    const ids = values.tasks.split(',')
    if (new Set(ids).size !== ids.length || ids.some(id => !selected.some(task => task.id === id))) {
      return invalid('Expected nonempty, unique --tasks IDs from the chosen suite. Omit --tasks for all tasks.')
    }
    selected = ids.map(id => selected.find(task => task.id === id))
  }
  if (!selected.length) throw new Error('No selected tasks')
  const needsRepos = selected.some(task => task.repo)
  if (needsRepos && !values.repos?.trim()) return invalid('Repository tasks require --repos <directory> containing the ts and rg clones')
  const stagePath = resolve(values.stage)
  const stage = readJson(stagePath)
  if (typeof stage.frozenRunner !== 'string' || !stage.files?.[stage.frozenRunner] ||
      relative(fileURLToPath(import.meta.url), stage.frozenRunner)) {
    return invalid('Use the pinned frozenRunner from experiment-stage.mjs prepare with its matching --stage manifest.')
  }
  const rounds = Number(values.rounds)
  const seed = Number(values.seed)
  const hosts = Object.keys(models)
  const requested = values.arms?.split(',')
  const arms = Object.fromEntries(hosts.map(host => [host, armsFor(stage, suite).filter(arm => !requested || requested.includes(arm.id))]))
  if (requested && (new Set(requested).size !== requested.length || requested.some(id =>
    !Object.values(arms).some(group => group.some(arm => arm.id === id))))) return invalid('Expected nonempty, unique --arms IDs from the chosen suite.')
  const order = Object.fromEntries(hosts.map(host => [host, balancedOrder(selected.map(task => task.id), arms[host].map(arm => arm.id), rounds, seed)]))
  const inputs = needsRepos ? repositoryInputs(resolve(values.repos), studyTasks) : undefined
  const versions = stage.versions
  if (inputChanges(stage).length) throw new Error('Pinned experiment inputs changed')
  const plan = { suite, stage: stagePath, rounds, seed, tasks: selected.map(task => task.id), arms, order,
    models, effort, versions, profile,
    sha256: stage.sha256, repositories: inputs?.repositories, stageDigest: digest(readFileSync(stagePath)) }
  let receipt = receiptName(0)
  if (action === 'run') {
    mkdirSync(out)
    save(join(out, 'plan.json'), plan)
  } else {
    if (!isDeepStrictEqual(readJson(join(out, 'plan.json')), JSON.parse(JSON.stringify(plan)))) throw new Error('Resume plan differs from collection')
    const { receipts, verified } = collectionInputs(out)
    if (!verified) return invalid('Resume requires inputs.json and consecutive resume receipts with unchanged inputs. Check the original collection with report.')
    await recoverCleanup(out, plan)
    receipt = receiptName(receipts.length)
  }
  const results = await Promise.allSettled(hosts.map(async host => {
    for (const [index, pair] of order[host].entries()) {
      const state = join(out, host + '-' + index)
      if (existsSync(join(state, 'outcome.json'))) continue
      if (existsSync(state)) throw new Error('Incomplete trial retained in ' + state)
      await trial(out, index, pair, host, plan, stage, selected, inputs)
    }
  }))
  const cleanup = await Promise.allSettled(deferredCleanup.map(async ({ cwd, identity, state }) => {
    await removeTrial(cwd, identity)
    writeFileSync(join(state, 'cleanup.json'), JSON.stringify({ complete: true }) + String.fromCharCode(10))
  }))
  save(join(out, receipt), { changed: [...inputChanges(stage), ...(digest(readFileSync(stagePath)) === plan.stageDigest ? [] : [stagePath])] })
  const errors = [...results, ...cleanup].filter(result => result.status === 'rejected').map(result => result.reason)
  if (errors.length) throw new AggregateError(errors, 'Experiment collection failed')
  const result = await experimentReport(out)
  if (!result.complete) process.exitCode = 1
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main()
