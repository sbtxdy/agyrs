import assert from 'node:assert/strict'
import test from 'node:test'
import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, renameSync,
  rmSync, statSync, symlinkSync, utimesSync, writeFileSync } from 'node:fs'
import { rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { balancedOrder, components, digest } from './experiment-core.mjs'
import { experimentReport, inputChanges, recoverCleanup, removeTrial } from './experiment.mjs'
import { effort, models, profile } from './hosts.mjs'
import { studyTasks } from './study-tasks.mjs'

// Synthetic local receipts only. Every task deliberately fails. No model is run,
// and complete means collection completeness, never an experimental success.
const runner = fileURLToPath(new URL('./experiment.mjs', import.meta.url))
const json = path => JSON.parse(readFileSync(path, 'utf8'))
const save = (path, value) => writeFileSync(path, JSON.stringify(value, null, 2) + '\n')
function temporary(t, prefix = 'agyrs-runner-test-') {
  const path = mkdtempSync(join(tmpdir(), prefix))
  t.after(() => rm(path, { recursive: true, force: true, maxRetries: 4, retryDelay: 50 }))
  return path
}
function trialDirectory(t) {
  const cwd = temporary(t, 'agyrs-experiment-')
  writeFileSync(join(cwd, 'owned.txt'), 'test-owned temporary trial')
  const identity = lstatSync(cwd, { bigint: true })
  return { cwd, identity, cleanupIdentity: { dev: String(identity.dev), ino: String(identity.ino) } }
}
function recoveryState(t, { outcome = true, cleanup, trial = trialDirectory(t) } = {}) {
  const out = temporary(t)
  const state = join(out, 'codex-0')
  mkdirSync(state)
  save(join(state, 'initial.json'), { cwd: trial.cwd, cleanupIdentity: trial.cleanupIdentity })
  if (outcome) save(join(state, 'outcome.json'), { synthetic: true })
  if (cleanup !== undefined) save(join(state, 'cleanup.json'), cleanup)
  return { out, state, trial, plan: { order: { codex: [{ task: 'local', arm: 'native', round: 1 }] } } }
}
function reportFixture(t, host = 'codex') {
  const root = temporary(t)
  const out = join(root, 'collection')
  mkdirSync(out)
  const pinned = join(root, 'pinned.bin')
  writeFileSync(pinned, Buffer.from([0xef, 0xbb, 0xbf, 0x41, 0x0d, 0x0a]))
  const task = studyTasks.find(item => item.id === 'eta')
  assert.ok(task && task.allowed.length)
  const surface = { names: ['analyze'], eager: [] }
  const codexArms = Array.from({ length: 16 }, (_, mask) => ({
    id: mask ? 'mask-' + mask : 'native', mask, components: components(mask), config: [] }))
  const current = host === 'agy'
  const plugin = { files: {}, target: join(root, host + '-plugin') }
  const stage = { sha256: digest('synthetic local artifact, no model or executable'),
    files: { [pinned]: digest(readFileSync(pinned)) }, versions: { [host]: 'synthetic-test' },
    surface: { [host]: { candidate: surface } }, plugins: { [host]: plugin },
    ...(current ? { optimizedAgy: plugin, frozenRunner: runner } : { codexArms }) }
  if (current) stage.files[runner] = digest(readFileSync(runner))
  const stagePath = join(root, 'stage.json')
  save(stagePath, stage)
  const arms = current ? [{ id: 'native', components: components(0), surface: { names: [], eager: [] } },
    { id: 'baseline', components: components(15), surface }, { id: 'optimized', components: components(15), surface, optimized: true }] : codexArms.map(arm => ({ ...arm,
    surface: arm.components.mcp ? surface : { names: [], eager: [] }, registrationSurface: surface }))
  const plan = { suite: current ? 'reading' : 'components', stage: stagePath, rounds: 2, seed: 187,
    tasks: [task.id], arms: { [host]: arms },
    order: { [host]: balancedOrder([task.id], arms.map(arm => arm.id), 2, 187) },
    models: current ? models : { codex: 'archived' }, effort, versions: stage.versions, profile,
    sha256: stage.sha256, stageDigest: digest(readFileSync(stagePath)) }
  save(join(out, 'plan.json'), plan)
  save(join(out, 'inputs.json'), { changed: [] })
  const source = Object.fromEntries(Object.entries(task.files).map(([path, bytes]) => [path, digest(bytes)]))
  const states = plan.order[host].map((pair, index) => {
    const state = join(out, host + '-' + index)
    mkdirSync(state)
    const arm = arms.find(item => item.id === pair.arm)
    const initial = { host, ...pair, cwd: join(root, 'synthetic-worktree-' + index),
      source, promptHash: digest('synthetic identical local question'), sha256: plan.sha256 }
    const conversation_id = 'synthetic-local-session-' + index
    const events = current ? [
      { event: 'init', conversation_id, init: { model: models.agy, cwd: initial.cwd } },
      { event: 'result', result: { conversation_id, status: 'SUCCESS', response: 'Synthetic failure',
        usage: { input_tokens: 9000, cache_read_tokens: 1000, output_tokens: 100 } } },
    ] : [
      { type: 'thread.started', thread_id: 'synthetic-local-session-' + index },
      { type: 'item.completed', item: { id: 'synthetic-answer', type: 'agent_message',
        phase: 'final_answer', text: 'Synthetic fixture deliberately fails the task.' } },
      { type: 'turn.completed', usage: { input_tokens: 10000 + arm.mask + pair.round,
        cached_input_tokens: 1000, output_tokens: 100 } },
    ]
    save(join(state, 'initial.json'), initial)
    save(join(state, 'outcome.json'), { code: 0, timedOut: false, elapsedMs: 123 + (arm.mask ?? 0),
      after: source, changes: [], inScope: true, editPassed: false })
    writeFileSync(join(state, 'events.jsonl'), events.map(event => JSON.stringify(event)).join('\n') + '\n')
    if (arm.components.mcp) writeFileSync(join(state, 'evidence.jsonl'), [
      { kind: 'list', tools: surface.names, eager: surface.eager, schemaBytes: 100 },
      { kind: 'ipc', pid: 12345 },
    ].map(event => JSON.stringify(event)).join('\n') + '\n')
    save(join(state, 'cleanup.json'), { complete: true })
    return state
  })
  return { root, out, pinned, stage, stagePath, plan, states }
}
function artifacts(fixture) {
  const paths = [join(fixture.out, 'plan.json'), join(fixture.out, 'inputs.json'), fixture.stagePath, fixture.pinned,
    ...fixture.states.flatMap(state => ['initial.json', 'outcome.json', 'events.jsonl', 'evidence.jsonl', 'cleanup.json']
      .map(name => join(state, name)).filter(existsSync))]
  return paths.map(path => [path, readFileSync(path)])
}
function unchanged(snapshot) {
  for (const [path, bytes] of snapshot) assert.deepEqual(readFileSync(path), bytes, path)
}
function resume(fixture, writable = []) {
  // The child can replay files but cannot create a model host or any subprocess.
  return execFileSync(process.execPath, ['--permission', '--allow-fs-read=*',
    ...[fixture.root, ...writable].map(path => '--allow-fs-write=' + path), runner,
    'resume', fixture.out, '--suite', fixture.plan.suite, '--stage', fixture.stagePath,
    '--rounds', '2', '--seed', '187', '--tasks', fixture.plan.tasks.join(','),
    '--arms', fixture.plan.arms.agy.map(arm => arm.id).join(',')],
  { cwd: fixture.root, encoding: 'utf8', windowsHide: true, timeout: 15000, stdio: 'pipe' })
}
function pendingTrial(t, state, cleanup) {
  const trial = trialDirectory(t)
  const initial = json(join(state, 'initial.json'))
  save(join(state, 'initial.json'), { ...initial, cwd: trial.cwd, cleanupIdentity: trial.cleanupIdentity })
  if (initial.host === 'agy') {
    const path = join(state, 'events.jsonl')
    const events = readFileSync(path, 'utf8').trim().split('\n').map(line => JSON.parse(line))
    events[0].init.cwd = trial.cwd
    writeFileSync(path, events.map(event => JSON.stringify(event)).join('\n') + '\n')
  }
  if (cleanup === undefined) rmSync(join(state, 'cleanup.json'))
  else save(join(state, 'cleanup.json'), cleanup)
  return trial
}

test('agent CLI help and missing inputs are diagnosed without writes or model processes', () => {
  function cli(script, ...args) {
    const file = fileURLToPath(new URL('./' + script + '.mjs', import.meta.url))
    const result = spawnSync(process.execPath, ['--permission', '--allow-fs-read=*', file, ...args],
      { encoding: 'utf8', windowsHide: true, timeout: 15000 })
    assert.ifError(result.error)
    return result
  }
  for (const [script, expected] of [['benchmark', /resume .*--surface --repos/],
    ['experiment-stage', /prepare .*--baseline .*--agy-bin .*\nUse agy 1\.6\.7/],
    ['experiment', /node <frozenRunner> run\|resume .*--suite reading\|resilience\|probes .*--stage/]]) {
    const help = cli(script, '--help')
    assert.equal(help.status, 0, help.stderr)
    assert.match(help.stdout, expected)
  }
  for (const [args, expected] of [
    [['benchmark', 'resume', 'output'], /resume .*--surface --repos/],
    [['experiment', 'run', 'output', '--suite', 'reading'], /--stage .*experiment-stage\.mjs prepare/],
    [['experiment', 'run', 'output', '--suite', 'reading', '--stage', 'stage.json', '--tasks='], /nonempty, unique --tasks/],
    [['experiment', 'resume', 'output', '--suite', 'reading', '--stage', 'stage.json', '--tasks=eta,'], /nonempty, unique --tasks/],
    [['experiment', 'resume', 'output', '--suite', 'reading', '--stage', 'stage.json'], /--repos .*ts and rg/],
    [['benchmark', 'resume', 'output', '--surface', '--repos'], /--repos .*argument missing/],
    [['experiment-stage', 'prepare', 'output', '--baseline'], /--baseline .*argument missing/],
    [['experiment', 'run', 'output', '--stage'], /--stage .*argument missing/],
    [['benchmark', '--invalid-study'], /Unknown option .*--invalid-study/],
  ]) {
    const result = cli(...args)
    assert.equal(result.status, 1)
    assert.match(result.stderr, expected)
    assert.doesNotMatch(result.stderr, /node:internal|\n\s+at /)
  }
})

test('inputChanges compares exact frozen bytes, including BOM and unchanged timestamps', t => {
  const fixture = reportFixture(t)
  const bytes = readFileSync(fixture.pinned)
  const before = statSync(fixture.pinned)
  assert.deepEqual(inputChanges(fixture.stage), [])
  const changed = Buffer.from(bytes)
  changed[3] = 0x42
  writeFileSync(fixture.pinned, changed)
  utimesSync(fixture.pinned, before.atime, before.mtime)
  assert.deepEqual(inputChanges(fixture.stage), [fixture.pinned])
  writeFileSync(fixture.pinned, bytes)
  assert.deepEqual(inputChanges(fixture.stage), [])
})

test('missing frozen files and directories replacing files are reported without mutation', t => {
  const fixture = reportFixture(t)
  const moved = fixture.pinned + '.moved'
  renameSync(fixture.pinned, moved)
  assert.deepEqual(inputChanges(fixture.stage), [fixture.pinned])
  mkdirSync(fixture.pinned)
  assert.deepEqual(inputChanges(fixture.stage), [fixture.pinned])
  assert.equal(existsSync(moved), true)
})

test('removeTrial removes only its matching private temporary directory and is idempotent', async t => {
  const trial = trialDirectory(t)
  const sibling = temporary(t)
  const sentinel = join(sibling, 'keep.txt')
  writeFileSync(sentinel, 'keep')
  await removeTrial(trial.cwd, trial.identity)
  assert.equal(existsSync(trial.cwd), false)
  await removeTrial(trial.cwd, trial.identity)
  assert.equal(readFileSync(sentinel, 'utf8'), 'keep')
})

test('removeTrial rejects mismatched device or inode identities', async t => {
  const trial = trialDirectory(t)
  for (const identity of [{ dev: trial.identity.dev + 1n, ino: trial.identity.ino },
    { dev: trial.identity.dev, ino: trial.identity.ino + 1n }]) {
    await assert.rejects(removeTrial(trial.cwd, identity), /Refusing cleanup/)
    assert.equal(existsSync(join(trial.cwd, 'owned.txt')), true)
  }
})

test('removeTrial preserves a replacement directory and the retained original', async t => {
  const trial = trialDirectory(t)
  const original = trial.cwd + '-retained'
  renameSync(trial.cwd, original)
  t.after(() => rm(original, { recursive: true, force: true }))
  mkdirSync(trial.cwd)
  writeFileSync(join(trial.cwd, 'replacement.txt'), 'keep replacement')
  await assert.rejects(removeTrial(trial.cwd, trial.identity), /Refusing cleanup/)
  assert.equal(existsSync(join(original, 'owned.txt')), true)
  assert.equal(readFileSync(join(trial.cwd, 'replacement.txt'), 'utf8'), 'keep replacement')
})

test('removeTrial rejects nested paths, unexpected names and linked directories', async t => {
  const root = temporary(t)
  const nested = join(root, 'agyrs-experiment-nested')
  mkdirSync(nested)
  for (const path of [root, nested]) {
    await assert.rejects(removeTrial(path, lstatSync(path, { bigint: true })), /Refusing cleanup/)
    assert.equal(existsSync(path), true)
  }
  const link = temporary(t, 'agyrs-experiment-')
  rmSync(link, { recursive: true })
  symlinkSync(root, link, process.platform === 'win32' ? 'junction' : 'dir')
  await assert.rejects(removeTrial(link, lstatSync(link, { bigint: true })), /Refusing cleanup/)
  assert.equal(existsSync(root), true)
})

test('recoverCleanup converts stored identities and repairs missing or deferred receipts', async t => {
  for (const cleanup of [undefined, { complete: false, code: 'EBUSY' }]) {
    const fixture = recoveryState(t, { cleanup })
    const initial = readFileSync(join(fixture.state, 'initial.json'))
    const outcome = readFileSync(join(fixture.state, 'outcome.json'))
    await recoverCleanup(fixture.out, fixture.plan)
    assert.equal(existsSync(fixture.trial.cwd), false)
    assert.equal(json(join(fixture.state, 'cleanup.json')).complete, true)
    assert.deepEqual(readFileSync(join(fixture.state, 'initial.json')), initial)
    assert.deepEqual(readFileSync(join(fixture.state, 'outcome.json')), outcome)
    await recoverCleanup(fixture.out, fixture.plan)
  }
})

test('recoverCleanup leaves interrupted trials, completed receipts and unplanned states alone', async t => {
  const interrupted = recoveryState(t, { outcome: false })
  await recoverCleanup(interrupted.out, interrupted.plan)
  assert.equal(existsSync(interrupted.trial.cwd), true)
  assert.equal(existsSync(join(interrupted.state, 'cleanup.json')), false)
  const finished = recoveryState(t, { cleanup: { complete: true } })
  rmSync(join(finished.state, 'initial.json'))
  await recoverCleanup(finished.out, finished.plan)
  assert.equal(existsSync(finished.trial.cwd), true)
  const unplanned = recoveryState(t)
  await recoverCleanup(unplanned.out, { order: { codex: [] } })
  assert.equal(existsSync(unplanned.trial.cwd), true)
  assert.equal(existsSync(join(unplanned.state, 'cleanup.json')), false)
})

test('recoverCleanup refuses stale identities without claiming successful cleanup', async t => {
  const fixture = recoveryState(t, { cleanup: { complete: false, code: 'EBUSY' } })
  const initial = json(join(fixture.state, 'initial.json'))
  initial.cleanupIdentity.ino = String(fixture.trial.identity.ino + 1n)
  save(join(fixture.state, 'initial.json'), initial)
  await assert.rejects(recoverCleanup(fixture.out, fixture.plan), /Refusing cleanup/)
  assert.equal(existsSync(join(fixture.trial.cwd, 'owned.txt')), true)
  assert.deepEqual(json(join(fixture.state, 'cleanup.json')), { complete: false, code: 'EBUSY' })
})

test('recoverCleanup rejects missing or malformed stored identities before deleting anything', async t => {
  for (const cleanupIdentity of [undefined, {}, { dev: 'bad', ino: '1' }, { dev: '1', ino: '-1' }]) {
    const fixture = recoveryState(t)
    save(join(fixture.state, 'initial.json'), { cwd: fixture.trial.cwd, cleanupIdentity })
    await assert.rejects(recoverCleanup(fixture.out, fixture.plan), /cleanup identity/)
    assert.equal(existsSync(fixture.trial.cwd), true)
    assert.equal(existsSync(join(fixture.state, 'cleanup.json')), false)
  }
})

test('recoverCleanup records success when the original directory is already absent', async t => {
  const fixture = recoveryState(t)
  await rm(fixture.trial.cwd, { recursive: true })
  await recoverCleanup(fixture.out, fixture.plan)
  assert.equal(json(join(fixture.state, 'cleanup.json')).complete, true)
})

test('report replay recomputes synthetic failed trials and ignores saved scores or previous reports', async t => {
  const fixture = reportFixture(t)
  save(join(fixture.states[0], 'collected-score.json'), { ok: true, usage: { input: 0, cached: 0, output: 0 } })
  save(join(fixture.out, 'report.json'), { complete: true, rows: [{ ok: true }] })
  const frozen = artifacts(fixture)
  const first = await experimentReport(fixture.out)
  const second = await experimentReport(fixture.out)
  assert.deepEqual(first, second)
  assert.equal(first.complete, true)
  assert.equal(first.rows.length, 32)
  assert.ok(first.rows.every(row => row.valid && !row.ok && !row.passed))
  assert.equal(first.summary.overall.groups[0].totals.input, 20003)
  assert.equal(first.summary.overall.groups[0].totals.weighted, 19203)
  assert.equal(first.summary.overall.groups[0].perSuccess.weighted, null)
  assert.deepEqual(json(join(fixture.out, 'report.json')), first)
  unchanged(frozen)
})

test('report preserves partial collection and refuses to invent a missing outcome', async t => {
  const fixture = reportFixture(t)
  rmSync(join(fixture.states[0], 'outcome.json'))
  save(join(fixture.states[0], 'collected-score.json'), { valid: true, ok: true })
  const initial = readFileSync(join(fixture.states[0], 'initial.json'))
  const result = await experimentReport(fixture.out)
  assert.equal(result.complete, false)
  assert.equal(result.rows.length, 31)
  assert.equal(result.summary.shapley, null)
  assert.deepEqual(readFileSync(join(fixture.states[0], 'initial.json')), initial)
  assert.equal(existsSync(join(fixture.states[0], 'outcome.json')), false)
})

test('report remains incomplete without input receipts or after a changed-input receipt', async t => {
  const fixture = reportFixture(t)
  rmSync(join(fixture.out, 'inputs.json'))
  const missing = await experimentReport(fixture.out)
  assert.equal(missing.summary.complete, true)
  assert.equal(missing.complete, false)
  save(join(fixture.out, 'resume-1-inputs.json'), { changed: [], name: 'inputs.json' })
  const resumed = await experimentReport(fixture.out)
  assert.equal(resumed.complete, false)
  assert.equal(resumed.receipts[0].name, 'resume-1-inputs.json')
  save(join(fixture.out, 'inputs.json'), { changed: [] })
  save(join(fixture.out, 'resume-1-inputs.json'), { changed: [fixture.pinned] })
  const changed = await experimentReport(fixture.out)
  assert.equal(changed.summary.complete, true)
  assert.equal(changed.complete, false)
  assert.equal(changed.receipts.length, 2)
})

test('report becomes complete only after the same deferred trials are safely cleaned', async t => {
  const fixture = reportFixture(t)
  const trials = [pendingTrial(t, fixture.states[0]),
    pendingTrial(t, fixture.states[1], { complete: false, code: 'EBUSY' })]
  const before = await experimentReport(fixture.out)
  assert.equal(before.complete, false)
  assert.equal(before.cleanupPending.length, 2)
  await recoverCleanup(fixture.out, fixture.plan)
  const after = await experimentReport(fixture.out)
  assert.equal(after.complete, true)
  assert.deepEqual(after.rows, before.rows)
  assert.deepEqual(after.cleanupPending, [])
  for (const trial of trials) assert.equal(existsSync(trial.cwd), false)
})

test('report rejects a changed stage manifest before replacing an existing report', async t => {
  const fixture = reportFixture(t)
  const sentinel = Buffer.from('previous local report must stay unchanged')
  writeFileSync(join(fixture.out, 'report.json'), sentinel)
  writeFileSync(fixture.stagePath, readFileSync(fixture.stagePath, 'utf8') + ' ')
  await assert.rejects(experimentReport(fixture.out), /stage manifest changed/)
  assert.deepEqual(readFileSync(join(fixture.out, 'report.json')), sentinel)
})

for (const complete of ['true', 1]) {
  test('report requires boolean cleanup completion, rejecting ' + typeof complete, async t => {
    const fixture = reportFixture(t)
    save(join(fixture.states[0], 'cleanup.json'), { complete })
    const result = await experimentReport(fixture.out)
    assert.equal(result.summary.complete, true)
    assert.equal(result.complete, false)
    assert.ok(result.cleanupPending.includes(fixture.states[0]))
  })
}

test('report rejects missing question hashes instead of treating them as matching', async t => {
  const fixture = reportFixture(t)
  for (const state of fixture.states) {
    const path = join(state, 'initial.json')
    const initial = json(path)
    delete initial.promptHash
    save(path, initial)
  }
  await assert.rejects(experimentReport(fixture.out), /question|prompt|identity/i)
})

test('report rejects mismatched trial host, task, round, arm and source identity', async t => {
  for (const mutation of [{ host: 'agy' }, { task: 'another-task' }, { round: 99 },
    { arm: 'another-arm' }, { sha256: 'changed-source-identity' }]) {
    const fixture = reportFixture(t)
    const path = join(fixture.states[0], 'initial.json')
    save(path, { ...json(path), ...mutation })
    await assert.rejects(experimentReport(fixture.out), /Trial identity mismatch/)
  }
})

test('report rejects changed questions and reused sessions across trials', async t => {
  const questions = reportFixture(t)
  const initial = join(questions.states[1], 'initial.json')
  save(initial, { ...json(initial), promptHash: 'different-question' })
  await assert.rejects(experimentReport(questions.out), /Mismatched questions/)
  const sessions = reportFixture(t)
  const eventsPath = join(sessions.states[1], 'events.jsonl')
  writeFileSync(eventsPath, readFileSync(eventsPath, 'utf8').replace('synthetic-local-session-1', 'synthetic-local-session-0'))
  await assert.rejects(experimentReport(sessions.out), /Reused model session/)
})

test('report fails on truncated event JSON and leaves unknown usage unmeasured', async t => {
  const malformed = reportFixture(t)
  writeFileSync(join(malformed.states[0], 'events.jsonl'), '{"type":')
  await assert.rejects(experimentReport(malformed.out), SyntaxError)
  const missing = reportFixture(t)
  const path = join(missing.states[0], 'events.jsonl')
  const events = readFileSync(path, 'utf8').trim().split('\n').map(line => JSON.parse(line))
  delete events.at(-1).usage
  writeFileSync(path, events.map(event => JSON.stringify(event)).join('\n') + '\n')
  const result = await experimentReport(missing.out)
  assert.equal(result.complete, false)
  assert.equal(result.rows[0].usage, null)
  assert.equal(result.summary.shapley, null)
})

test('resume replays completed trials with child process creation disabled and appends receipts', t => {
  const fixture = reportFixture(t, 'agy')
  const frozen = artifacts(fixture)
  resume(fixture)
  resume(fixture)
  assert.deepEqual(json(join(fixture.out, 'resume-1-inputs.json')), { changed: [] })
  assert.deepEqual(json(join(fixture.out, 'resume-2-inputs.json')), { changed: [] })
  const result = json(join(fixture.out, 'report.json'))
  assert.equal(result.complete, true)
  assert.equal(result.rows.length, 6)
  assert.ok(result.rows.every(row => !row.ok))
  unchanged(frozen)
})

test('resume recovers deferred cleanup before skipping completed trial outcomes', t => {
  const fixture = reportFixture(t, 'agy')
  const trial = pendingTrial(t, fixture.states[0], { complete: false, code: 'EBUSY' })
  const outcome = readFileSync(join(fixture.states[0], 'outcome.json'))
  resume(fixture, [trial.cwd])
  assert.equal(existsSync(trial.cwd), false)
  assert.equal(json(join(fixture.states[0], 'cleanup.json')).complete, true)
  assert.equal(json(join(fixture.out, 'report.json')).complete, true)
  assert.deepEqual(readFileSync(join(fixture.states[0], 'outcome.json')), outcome)
})

test('resume refuses changed pinned inputs and changed plans before collecting anything', t => {
  const inputs = reportFixture(t, 'agy')
  writeFileSync(inputs.pinned, 'different bytes')
  assert.throws(() => resume(inputs), error => /Pinned experiment inputs changed/.test(String(error.stderr)))
  assert.equal(existsSync(join(inputs.out, 'resume-1-inputs.json')), false)
  const plan = reportFixture(t, 'agy')
  const path = join(plan.out, 'plan.json')
  save(path, { ...plan.plan, seed: 188 })
  assert.throws(() => resume(plan), error => /Resume plan differs/.test(String(error.stderr)))
  assert.equal(existsSync(join(plan.out, 'resume-1-inputs.json')), false)
})

test('resume requires the pinned runner and the original, continuous series of verified input receipts', t => {
  const other = reportFixture(t, 'agy')
  save(other.stagePath, { ...other.stage, frozenRunner: other.pinned })
  assert.throws(() => resume(other), error => /pinned frozenRunner/.test(String(error.stderr)))
  for (const issue of ['missing initial', 'missing continuation', 'changed']) {
    const fixture = reportFixture(t, 'agy')
    const original = join(fixture.out, 'inputs.json')
    if (issue === 'missing initial') rmSync(original)
    if (issue === 'missing continuation') save(join(fixture.out, 'resume-2-inputs.json'), { changed: [] })
    if (issue === 'changed') save(original, { changed: [fixture.pinned] })
    const trial = pendingTrial(t, fixture.states[0])
    assert.throws(() => resume(fixture, [trial.cwd]), error => /Resume requires inputs\.json/.test(String(error.stderr)))
    assert.equal(existsSync(join(fixture.out, 'resume-1-inputs.json')), false)
    assert.equal(existsSync(trial.cwd), true)
  }
})

test('resume retains an interrupted trial without launching or overwriting it', t => {
  const fixture = reportFixture(t, 'agy')
  const state = fixture.states[0]
  rmSync(join(state, 'outcome.json'))
  const initial = readFileSync(join(state, 'initial.json'))
  const events = readFileSync(join(state, 'events.jsonl'))
  assert.throws(() => resume(fixture), error => /Incomplete trial retained/.test(String(error.stderr)))
  assert.deepEqual(readFileSync(join(state, 'initial.json')), initial)
  assert.deepEqual(readFileSync(join(state, 'events.jsonl')), events)
  assert.equal(existsSync(join(state, 'outcome.json')), false)
})
