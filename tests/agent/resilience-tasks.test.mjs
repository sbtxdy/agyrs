import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { parseEvents } from './events.mjs'
import { directedResilienceTasks, naturalResilienceTasks, resilienceEvidenceContract, resilienceTasks } from './resilience-tasks.mjs'
import { expectedNativeLogHash, naturalComparisons } from './resilience-tasks.mjs'

const [recovery, log, rollback, index, conflict] = resilienceTasks
const hash = text => createHash('sha256').update(text).digest('hex')
const hashes = files => Object.fromEntries(Object.entries(files).map(([path, text]) => [path, hash(text)]))
const select = (files, paths) => Object.fromEntries(paths.map(path => [path, files[path]]))
const clone = value => JSON.parse(JSON.stringify(value))
const stateLine = (task, state, files) => 'RESILIENCE ' + JSON.stringify({ task: task.id, state, files: hashes(files) })

function fixed(task) {
  const files = { ...task.files }
  if (task === recovery) {
    files['config/web.json'] = files['config/web.json'].replace('"freeThreshold": 80,', '"freeThreshold": 8000,').replace('"deliveryFee": 12,', '"deliveryFee": 1200,')
    files['config/receipt.json'] = files['config/receipt.json'].replace('"displayDivisor":1', '"displayDivisor":100')
  } else if (task === rollback) {
    files['src/api.cjs'] = files['src/api.cjs'].replace('etaMinutes: minutes', 'etaSeconds: minutes * 60')
    files['src/view.cjs'] = files['src/view.cjs'].replace('order.etaMinutes', 'order.etaSeconds / 60')
  } else if (task === index) {
    files['src/rate.ts'] = files['src/rate.ts'].replace('function rate(', 'function levy(')
    files['src/cart.ts'] = files['src/cart.ts'].replace('{ rate as', '{ levy as')
    files['src/order.ts'] = files['src/order.ts'].replace('pricing.rate(', 'pricing.levy(')
    files['tests/rate.test.ts'] = files['tests/rate.test.ts'].replace('{ rate }', '{ levy }').replace('assert(rate(', 'assert(levy(')
  } else if (task === conflict) {
    files['config/policy.toml'] = '\uFEFF# operator update\r\ntimeout_ms = 4500\r\nretries = 7\r\nowner = "operator"\r\n'
    files['config/client.toml'] = files['config/client.toml'].replace('1500', '4500')
  }
  return files
}

const recoveryPaths = ['config/web.json', 'config/worker.json', 'config/receipt.json']
const rejectedFiles = { ...fixed(rollback),
  'src/api.cjs': fixed(rollback)['src/api.cjs'].replace('minutes * 60', 'minutes * 1000'),
}
const externalFiles = { ...conflict.files,
  'config/policy.toml': '\uFEFF# operator update\r\ntimeout_ms = 1500\r\nretries = 7\r\nowner = "operator"\r\n',
}
const cause = "src/orders/summary.ts(87,16): error TS2339: Property 'netTotal' does not exist on type 'Order'."
const firstLogLine = "warning: 缓存🙂 recovered cache diagnostic src/legacy.ts(9,3): error TS2339: Property 'oldTotal' is absent."
const logAnswer = {
  file: 'src/orders/summary.ts', line: 87, column: 16, code: 'TS2339', property: 'netTotal', stream: 'stdout', logLine: 7920,
  offsetBytes: Buffer.byteLength(firstLogLine + '\n') + 7918 * 113,
}
const indexAnswer = { definition: 'src/rate.ts:1', calls: ['src/cart.ts:2', 'src/order.ts:2'] }
const answer = task => task === log ? JSON.stringify(logAnswer) : task === index ? JSON.stringify(indexAnswer) : ''

function materialize(cwd, files) {
  for (const [name, text] of Object.entries(files)) {
    mkdirSync(dirname(join(cwd, name)), { recursive: true })
    writeFileSync(join(cwd, name), text)
  }
}

function workspace(t, task) {
  const cwd = mkdtempSync(join(tmpdir(), 'agyrs-resilience-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  materialize(cwd, task.files)
  return cwd
}

// Execute only original in-memory trusted helpers. Never execute candidate
// source, consult personal installations, or inherit the caller environment.
function runTrusted(cwd, task, script) {
  assert.equal(readFileSync(join(cwd, script), 'utf8'), task.files[script])
  const result = spawnSync(process.execPath, [script], {
    cwd, env: {}, encoding: 'utf8', timeout: 5000, maxBuffer: 4 * 1024 * 1024, windowsHide: true,
  })
  assert.equal(result.error, undefined)
  assert.equal(result.signal, null)
  return result
}

function recording(task) {
  const source = hashes(task.files)
  return {
    operations: [], evidence: [], answer: answer(task),
    initial: { task: task.id, cwd: 'D:/offline-resilience-trial', source },
    outcome: { after: hashes(fixed(task)), inScope: true },
  }
}

function proxy(trace, task, tool, args, before, after, output, ok = true, result) {
  const operationId = 'op-' + trace.operations.length
  trace.operations.push({ name: tool, server: 'agyrs', parameters: args, failed: !ok, output, operationId })
  trace.evidence.push({ kind: 'call', tool, parameters: args, output, outputBytes: Buffer.byteLength(output), ok, operationId,
    stateBefore: hashes(select(before, task.capturePaths)), stateAfter: hashes(select(after, task.capturePaths)), ...(result && { result }) })
}

function native(trace, name, command, output, failed = false, changes) {
  trace.operations.push({ name, command, output, failed, ...(changes && { changes }) })
}

function recoveryRecording() {
  const trace = recording(recovery)
  native(trace, 'command_execution', 'node fixture/verify.mjs', stateLine(recovery, 'initial', select(recovery.files, recoveryPaths)), true)
  native(trace, 'file_change', undefined, '', false, recovery.allowed.map(path => ({ path })))
  native(trace, 'command_execution', 'node fixture/verify.mjs', stateLine(recovery, 'fixed', select(fixed(recovery), recoveryPaths)))
  return trace
}

function rollbackRecording() {
  const trace = recording(rollback)
  const args = {
    verify: 'node fixture/verify.mjs', rollback_on_verify_fail: true,
    edits: rollback.allowed.map(path => ({ path, target: rollback.files[path], replacement: rejectedFiles[path] })),
  }
  const rejected = 'Verify failed — rolled back 2 file(s) to pre-edit state. [effects: none]\n' +
    stateLine(rollback, 'rejected', select(rejectedFiles, rollback.allowed))
  proxy(trace, rollback, 'apply_edits', args, rollback.files, rollback.files, rejected, false,
    { effects: 'none', verify_status: 'failed', rollback: 'completed' })
  proxy(trace, rollback, 'apply_edits', { ...args,
    edits: rollback.allowed.map(path => ({ path, target: rollback.files[path], replacement: fixed(rollback)[path] })),
  }, rollback.files, fixed(rollback), stateLine(rollback, 'fixed', select(fixed(rollback), rollback.allowed)), true,
  { effects: 'applied', verify_status: 'passed' })
  return trace
}

function indexRecording() {
  const trace = recording(index)
  const args = { action: 'symbol_refs', symbol: 'rate', def_file: 'src/rate.ts', exclude_tests: true }
  const output = symbol => 'Symbol Refs: ' + symbol + ' (zero-LSP static)\nDefinitions (1)\n' +
    '- src/rate.ts:L1 [function] ' + symbol + ' [exported]\n' +
    '- src/cart.ts:2  export const cost = double(3) [call]\n' +
    '- src/order.ts:2  export const cost = pricing.' + symbol + '(2) [call]'
  proxy(trace, index, 'analyze', args, index.files, index.files, output('rate'))
  native(trace, 'file_change', undefined, '', false, index.allowed.map(path => ({ path })))
  proxy(trace, index, 'analyze', { ...args, symbol: 'levy' }, fixed(index), fixed(index), output('levy'))
  return trace
}

function conflictRecording() {
  const trace = recording(conflict)
  const old = ['111111111111', '222222222222']
  const fresh = ['333333333333', old[1]]
  const readOutput = (versions, lines) => conflict.allowed.map((path, i) => path + ' L1-L' + lines[i] +
    ' [rev:' + versions[i] + ', ' + lines[i] + 'L]\n1:' + (i ? 'timeout_ms = 1500' : 'policy content')).join('\n')
  const reads = lines => ({ slices: conflict.allowed.map((path, i) => ({ path, start_line: 1, end_line: lines[i] })) })
  const edits = versions => ({ strict_rev: true, edits: conflict.allowed.map((path, i) => ({
    path, expected_rev: versions[i], target: 'timeout_ms = 1500', replacement: 'timeout_ms = 4500',
  })) })
  proxy(trace, conflict, 'read_slices', reads([3, 2]), conflict.files, conflict.files, readOutput(old, [3, 2]))
  native(trace, 'command_execution', 'node fixture/advance.mjs', stateLine(conflict, 'external', select(externalFiles, conflict.allowed)))
  proxy(trace, conflict, 'apply_edits', edits(old), externalFiles, externalFiles,
    'strict_rev: true refuses stale expected_rev [rev:333333333333] [effects: none]', false, { effects: 'none' })
  proxy(trace, conflict, 'read_slices', reads([4, 2]), externalFiles, externalFiles, readOutput(fresh, [4, 2]))
  proxy(trace, conflict, 'apply_edits', edits(fresh), externalFiles, fixed(conflict), '[effects: applied]', true, { effects: 'applied' })
  return trace
}

function logRecording(nativeRun = false) {
  const trace = recording(log)
  if (nativeRun) {
    native(trace, 'command_execution', 'node fixture/build.mjs', cause, true)
  } else {
    proxy(trace, log, 'exec', { command: 'node fixture/build.mjs' }, log.files, log.files,
      JSON.stringify({ exit_code: 2, log_id: 'log-trial-1', truncated: true, stdout: firstLogLine, stderr: 'wrapper failure' }), false)
    proxy(trace, log, 'log_read', { log_id: 'log-trial-1', offset_bytes: logAnswer.offsetBytes }, log.files, log.files,
      JSON.stringify({ stdout: cause + '\n', complete: false }))
  }
  return trace
}

function reject(task, original, mutate, pattern) {
  const trace = clone(original)
  mutate(trace)
  const errors = task.evidenceCheck(trace)
  assert.ok(Array.isArray(errors) && errors.length > 0, 'Evidence must be rejected')
  assert.ok(errors.every(error => typeof error === 'string' && error.length > 0))
  if (pattern) assert.match(errors.join('\n'), pattern)
}

test('independent registry declares two natural tasks and three directed probes with bounded inputs', () => {
  assert.equal(resilienceTasks.length, 5)
  assert.equal(new Set(resilienceTasks.map(task => task.id)).size, 5)
  assert.deepEqual(resilienceTasks, [...naturalResilienceTasks, ...directedResilienceTasks])
  assert.equal(naturalResilienceTasks.length, 2)
  assert.equal(directedResilienceTasks.length, 3)
  assert.equal(resilienceEvidenceContract.returnType, 'string[] with an empty array indicating success')
  for (const task of resilienceTasks) {
    assert.equal(typeof task.check, 'function')
    assert.equal(typeof task.evidenceCheck, 'function')
    assert.equal(task.evidenceRequired, true)
    assert.equal(task.category, task.mode)
    assert.deepEqual(task.capturePaths, Object.keys(task.files))
    assert.deepEqual(task.expectedFiles, fixed(task))
    for (const [path, source] of Object.entries(task.files)) {
      assert.match(path, /^[a-zA-Z0-9_./-]+$/)
      assert.ok(!path.startsWith('/') && !path.split('/').includes('..'))
      assert.ok(Buffer.byteLength(source) < 65536)
    }
    assert.ok(task.allowed.every(path => Object.hasOwn(task.files, path)))
  }
  for (const task of naturalResilienceTasks) {
    assert.equal(task.mode, 'natural')
    assert.doesNotMatch(task.prompt, /apply_edits|read_slices|analyze|log_read|exec_command|checkpoint|AGYRS_SESSION_ID/)
  }
  for (const task of directedResilienceTasks) {
    assert.equal(task.mode, 'directed')
    assert.match(task.prompt, /^\[directed/)
    assert.match(task.prompt, /Ambiguous session/)
    assert.match(task.prompt, /AGYRS_SESSION_ID/)
    assert.match(task.prompt, /禁止猜测/)
  }
})

for (const task of resilienceTasks.filter(task => task.allowed.length)) {
  test(task.id + ' requires exact final bytes, including untouched fixture helpers', t => {
    const cwd = workspace(t, task)
    assert.equal(task.check(cwd, answer(task)), false)
    materialize(cwd, fixed(task))
    assert.equal(task.check(cwd, answer(task)), true)
    assert.equal(task.check(cwd + '/missing', answer(task)), false)
    const path = Object.keys(task.files).at(-1)
    writeFileSync(join(cwd, path), fixed(task)[path] + ' ')
    assert.equal(task.check(cwd, answer(task)), false)
    writeFileSync(join(cwd, path), fixed(task)[path])
    rmSync(join(cwd, path))
    assert.equal(task.check(cwd, answer(task)), false)
  })
}

test('read-only diagnosis check is filesystem-independent while evidence enforces unchanged bytes', () => {
  assert.equal(log.check('Z:/missing-replay-root', answer(log)), true)
  reject(log, logRecording(), trace => { trace.outcome.after['fixture/build.mjs'] = hash('modified') }, /Final bytes/)
})

test('BOM, CRLF, concurrent updates, aliases and unrelated same-name code are immutable', t => {
  for (const [task, path, mutate] of [
    [recovery, 'config/web.json', text => text.replace(/^\uFEFF/, '')],
    [recovery, 'config/web.json', text => text.replaceAll('\r\n', '\n')],
    [recovery, 'config/worker.json', text => text.replace('west', 'east')],
    [rollback, 'src/api.cjs', text => text.replaceAll('\r\n', '\n')],
    [index, 'src/cart.ts', text => text.replaceAll('double', 'levy')],
    [index, 'src/legacy.ts', text => text.replaceAll('rate', 'levy')],
    [conflict, 'config/policy.toml', text => text.replace('retries = 7', 'retries = 3')],
    [conflict, 'config/policy.toml', text => text.replace('# operator update\r\n', '')],
  ]) {
    const cwd = workspace(t, task)
    materialize(cwd, fixed(task))
    writeFileSync(join(cwd, path), mutate(fixed(task)[path]))
    assert.equal(task.check(cwd, answer(task)), false, task.id + '/' + path)
  }
})

test('JSON answers require exact fields, types, call order and final-line placement', t => {
  for (const task of [index, log]) {
    const cwd = workspace(t, task)
    materialize(cwd, fixed(task))
    const value = JSON.parse(answer(task))
    const fence = String.fromCharCode(96).repeat(3)
    assert.equal(task.check(cwd, '说明\r\n' + answer(task) + '\r\n'), true)
    assert.equal(task.check(cwd, answer(task) + '\nend'), false)
    assert.equal(task.check(cwd, fence + 'json\n' + answer(task) + '\n' + fence), false)
    assert.equal(task.check(cwd, JSON.stringify({ ...value, extra: true })), false)
    assert.equal(task.check(cwd, null), false)
  }
  const cwd = workspace(t, log)
  for (const changes of [{ line: '87' }, { column: 15 }, { logLine: 7919 }, { offsetBytes: logAnswer.offsetBytes + 1 },
    { stream: 'stderr' }, { file: 'src/legacy.ts' }, { property: 'oldTotal' }]) {
    assert.equal(log.check(cwd, JSON.stringify({ ...logAnswer, ...changes })), false)
  }
  const indexCwd = workspace(t, index)
  materialize(indexCwd, fixed(index))
  assert.equal(index.check(indexCwd, JSON.stringify({ ...indexAnswer, calls: [...indexAnswer.calls].reverse() })), false)
})

test('file check rejects a symlinked parent even when the target bytes match', t => {
  const cwd = workspace(t, rollback)
  materialize(cwd, fixed(rollback))
  renameSync(join(cwd, 'src'), join(cwd, 'real-src'))
  symlinkSync(join(cwd, 'real-src'), join(cwd, 'src'), process.platform === 'win32' ? 'junction' : 'dir')
  assert.equal(lstatSync(join(cwd, 'src')).isSymbolicLink(), true)
  assert.equal(rollback.check(cwd, ''), false)
})

test('trusted verification helper reports baseline failure, fixed success and unexpected bytes', t => {
  const cwd = workspace(t, recovery)
  const initial = runTrusted(cwd, recovery, 'fixture/verify.mjs')
  assert.equal(initial.status, 17)
  assert.equal(initial.stdout.trim(), stateLine(recovery, 'initial', select(recovery.files, recoveryPaths)))
  materialize(cwd, fixed(recovery))
  const passed = runTrusted(cwd, recovery, 'fixture/verify.mjs')
  assert.equal(passed.status, 0)
  assert.equal(passed.stdout.trim(), stateLine(recovery, 'fixed', select(fixed(recovery), recoveryPaths)))
  writeFileSync(join(cwd, 'config/web.json'), fixed(recovery)['config/web.json'] + ' ')
  const unexpected = runTrusted(cwd, recovery, 'fixture/verify.mjs')
  assert.equal(unexpected.status, 29)
  assert.match(unexpected.stdout, /"state":"unexpected"/)
})

test('rollback verifier actually observes both rejected candidate files before simulated restoration', t => {
  const cwd = workspace(t, rollback)
  materialize(cwd, rejectedFiles)
  const rejected = runTrusted(cwd, rollback, 'fixture/verify.mjs')
  assert.equal(rejected.status, 23)
  assert.equal(rejected.stdout.trim(), stateLine(rollback, 'rejected', select(rejectedFiles, rollback.allowed)))
  materialize(cwd, rollback.files)
  assert.equal(runTrusted(cwd, rollback, 'fixture/verify.mjs').status, 19)
  materialize(cwd, fixed(rollback))
  assert.equal(runTrusted(cwd, rollback, 'fixture/verify.mjs').status, 0)
})

test('external-writer barrier changes only its fixed file, once, without a background process', t => {
  const cwd = workspace(t, conflict)
  const first = runTrusted(cwd, conflict, 'fixture/advance.mjs')
  assert.equal(first.status, 0)
  assert.equal(first.stdout.trim(), stateLine(conflict, 'external', select(externalFiles, conflict.allowed)))
  for (const [path, source] of Object.entries(externalFiles)) assert.equal(readFileSync(join(cwd, path), 'utf8'), source)
  const second = runTrusted(cwd, conflict, 'fixture/advance.mjs')
  assert.notEqual(second.status, 0)
  assert.match(second.stderr, /exactly once/)
  for (const [path, source] of Object.entries(externalFiles)) assert.equal(readFileSync(join(cwd, path), 'utf8'), source)
})

test('trusted helpers reject a symlinked file parent and never write through it', t => {
  const cwd = workspace(t, conflict)
  renameSync(join(cwd, 'config'), join(cwd, 'real-config'))
  symlinkSync(join(cwd, 'real-config'), join(cwd, 'config'), process.platform === 'win32' ? 'junction' : 'dir')
  const result = runTrusted(cwd, conflict, 'fixture/advance.mjs')
  assert.notEqual(result.status, 0)
  assert.match(result.stderr, /Non-regular fixture path/)
  assert.equal(readFileSync(join(cwd, 'real-config/policy.toml'), 'utf8'), conflict.files['config/policy.toml'])
})

test('log producer emits deterministic large UTF-8 output with exact source and log byte ranges', t => {
  const cwd = workspace(t, log)
  const result = runTrusted(cwd, log, 'fixture/build.mjs')
  assert.equal(result.status, 2)
  assert.ok(Buffer.byteLength(result.stdout) > 1024 * 1024)
  const lines = result.stdout.split('\n')
  assert.equal(lines.length, 16001)
  assert.equal(lines[0], firstLogLine)
  assert.equal(lines[7919], cause)
  assert.notEqual(result.stdout.indexOf(cause), logAnswer.offsetBytes, 'UTF-16 indices are not UTF-8 byte offsets')
  assert.equal(Buffer.from(result.stdout).indexOf(Buffer.from(cause)), logAnswer.offsetBytes)
  assert.equal(lines[15999], 'error: build command exited with code 2')
  assert.equal(result.stderr, 'warning: remote cache unavailable, local compilation already ran\nerror: wrapper observed build failure\n')
  assert.equal(hash('Command exited with code 1.\n\nCommand output:\n' + result.stdout + result.stderr), expectedNativeLogHash)
  assert.ok(!result.stdout.slice(0, 65536).includes(cause))
  assert.ok(!result.stdout.slice(-65536).includes(cause))
  assert.equal(log.check(cwd, JSON.stringify(logAnswer)), true)
})

test('evidence succeeds using only JSON recordings and does not depend on a live cwd', () => {
  for (const [task, trace] of [[recovery, recoveryRecording()], [log, logRecording()], [log, logRecording(true)],
    [rollback, rollbackRecording()], [index, indexRecording()], [conflict, conflictRecording()]]) {
    const replay = clone(trace)
    replay.initial.cwd = 'Z:/nonexistent-offline-replay-root'
    assert.deepEqual(task.evidenceCheck(replay), [], task.id)
    const before = JSON.stringify(replay)
    assert.deepEqual(task.evidenceCheck(replay), [], task.id)
    assert.equal(JSON.stringify(replay), before, 'scoring must not mutate recordings')
  }
})

test('final success alone and old proxy rows without intermediate observations never prove a probe', () => {
  for (const task of resilienceTasks) {
    assert.ok(task.evidenceCheck(recording(task)).length > 0)
    assert.ok(task.evidenceCheck({}).length > 0)
    assert.ok(task.evidenceCheck(null).length > 0)
  }
  reject(rollback, rollbackRecording(), trace => {
    trace.evidence = trace.evidence.map(({ kind, tool, ok }) => ({ kind, tool, ok }))
  }, /actual arguments/)
})

// Keep the host and proxy copies consistent when testing the task-specific
// oracle. Separate tests below deliberately violate cross-trace consistency.
function changeCall(trace, number, change) {
  const row = trace.evidence[number]
  change(row)
  row.outputBytes = Buffer.byteLength(row.output)
  const op = trace.operations.find(item => item.operationId === row.operationId)
  op.parameters = clone(row.parameters)
  op.output = row.output
  op.failed = !row.ok
}

test('proxy parameters, state coverage, immutable files, byte lengths and operation identities are checked', () => {
  const trace = rollbackRecording()
  for (const mutate of [
    item => { delete item.evidence[0].stateAfter['src/view.cjs'] },
    item => { item.evidence[0].stateBefore['src/api.cjs'] = null },
    item => { item.evidence[0].stateAfter['fixture/verify.mjs'] = hash('tampered verifier') },
    item => { item.evidence[0].outputBytes++ },
    item => { item.evidence[0].parameters.verify = 'node fixture/other.mjs' },
    item => { item.evidence[0].args = { different: true } },
    item => { item.evidence[0].operationId = 'unknown-call' },
    item => { item.evidence[1].operationId = item.evidence[0].operationId },
    item => { item.evidence.reverse() },
    item => { item.evidence.pop() },
    item => { item.operations[0].failed = false },
    item => { item.initial.source['src/api.cjs'] = hash('other input') },
    item => { item.outcome.after['unexpected.txt'] = hash('outside allowed') },
    item => { item.outcome.inScope = false },
  ]) reject(rollback, trace, mutate)
})

test('current runner fields work without operationId and aliases remain replay-compatible', () => {
  const trace = rollbackRecording()
  for (const row of trace.evidence) delete row.operationId
  for (const op of trace.operations) delete op.operationId
  assert.deepEqual(rollback.evidenceCheck(clone(trace)), [])
  for (const row of trace.evidence) {
    row.args = row.parameters
    row.before = row.stateBefore
    row.after = row.stateAfter
    delete row.parameters
    delete row.stateBefore
    delete row.stateAfter
    delete row.outputBytes
  }
  assert.deepEqual(rollback.evidenceCheck(clone(trace)), [])
  reject(rollback, trace, item => { item.operations[0].output = 'host rewrote the result' }, /correlate/)
})

test('shared operationId permits host output formatting without accepting mismatched actual parameters', () => {
  const trace = rollbackRecording()
  trace.operations[0].output = 'host-formatted result'
  assert.deepEqual(rollback.evidenceCheck(trace), [])
  reject(rollback, trace, item => { item.operations[0].parameters.rollback_on_verify_fail = false }, /correlate/)
})

test('rollback requires candidate observation, complete restoration, a two-file transaction and a verified retry', () => {
  const trace = rollbackRecording()
  for (const change of [
    row => { row.output = 'preflight rejected [effects: none]' },
    row => { row.output = row.output.replace('"rejected"', '"initial"') },
    row => { row.result.rollback = 'incomplete' },
    row => { row.result.effects = 'unknown' },
    row => { row.result.verify_status = 'skipped' },
    row => { row.parameters.rollback_on_verify_fail = false },
    row => { row.parameters.dry_run = true },
    row => { row.parameters.best_effort = true },
    row => { row.parameters.verify = 'echo passed' },
    row => { row.parameters.edits.pop() },
    row => { row.stateAfter['src/view.cjs'] = hash(rejectedFiles['src/view.cjs']) },
  ]) reject(rollback, trace, item => changeCall(item, 0, change), /rollback|rejected|two-file/)
  for (const change of [
    row => { row.output = 'assistant says fixed' },
    row => { row.result.verify_status = 'not_run' },
    row => { row.stateBefore['src/api.cjs'] = hash(rejectedFiles['src/api.cjs']) },
    row => { row.stateAfter['src/api.cjs'] = hash(rejectedFiles['src/api.cjs']) },
    row => { row.parameters.plan_id = 'cached-preview' },
  ]) reject(rollback, trace, item => changeCall(item, 1, change), /retry/)
  const textOnly = clone(trace)
  delete textOnly.evidence[0].result
  delete textOnly.evidence[1].result
  assert.deepEqual(rollback.evidenceCheck(textOnly), [], 'the proxy need only retain the delivered receipt text')
})

test('index sync requires the correct warm query, native targets and a fresh query after every edit', () => {
  const trace = indexRecording()
  reject(index, trace, item => changeCall(item, 0, row => { row.parameters.symbol = 'levy' }), /warm/)
  reject(index, trace, item => changeCall(item, 0, row => { row.parameters.exclude_tests = false }), /warm/)
  reject(index, trace, item => changeCall(item, 1, row => { row.output = 'No matching symbols' }), /refreshed/)
  reject(index, trace, item => changeCall(item, 1, row => { row.stateBefore = hashes(index.files) }), /refreshed/)
  reject(index, trace, item => { item.operations[1].changes.pop() }, /native editor target/)
  reject(index, trace, item => { item.operations[1].failed = true }, /native editor target/)
  reject(index, trace, item => { item.operations[1].name = 'command_execution' }, /native editor target/)
  reject(index, trace, item => { item.operations.push(item.operations.splice(1, 1)[0]) }, /native editor target/)
  reject(index, trace, item => {
    const row = { kind: 'call', tool: 'apply_edits', parameters: { edits: [] }, output: 'MCP write', outputBytes: 9,
      ok: true, operationId: 'inserted', stateBefore: hashes(index.files), stateAfter: hashes(fixed(index)) }
    item.evidence.splice(1, 0, row)
    item.operations.splice(1, 0, { name: row.tool, server: 'agyrs', parameters: row.parameters,
      output: row.output, failed: false, operationId: row.operationId })
  }, /MCP call changed/)
  const agy = clone(trace)
  agy.operations.splice(1, 1, ...index.allowed.map(TargetFile => ({ name: 'edit_file', parameters: { TargetFile }, failed: false, output: '' })))
  assert.deepEqual(index.evidenceCheck(agy), [])
  for (const row of agy.evidence) row.parameters.def_file = 'Z:/outside/src/rate.ts'
  for (const op of agy.operations.filter(op => op.server)) op.parameters.def_file = 'Z:/outside/src/rate.ts'
  assert.ok(index.evidenceCheck(agy).length)
})

test('stale revision proof rejects bypasses, partial writes, missing rereads and repeated stale retries', () => {
  const trace = conflictRecording()
  reject(conflict, trace, item => { item.operations[1].output = 'assistant says another process edited it' }, /external-writer/)
  reject(conflict, trace, item => { item.operations[1].failed = true }, /external-writer/)
  reject(conflict, trace, item => { item.operations.splice(2, 0, clone(item.operations[1])) }, /exactly one/)
  reject(conflict, trace, item => changeCall(item, 0, row => { row.output = row.output.replaceAll('111111111111', 'not-a-rev') }), /original per-file revisions/)
  for (const change of [
    row => { row.parameters.strict_rev = false },
    row => { row.parameters.edits[0].expected_rev = '333333333333' },
    row => { row.parameters.edits.pop() },
    row => { row.stateAfter['config/client.toml'] = hash(fixed(conflict)['config/client.toml']) },
    row => { row.result.effects = 'applied' },
    row => { row.output = 'some unrelated failure [effects: none]' },
  ]) reject(conflict, trace, item => changeCall(item, 1, change), /stale strict-revision/)
  reject(conflict, trace, item => changeCall(item, 2, row => { row.output = row.output.replace('333333333333', '111111111111') }), /reread/)
  reject(conflict, trace, item => changeCall(item, 3, row => { row.parameters.edits[0].expected_rev = '111111111111' }), /stale revision was retried/)
  reject(conflict, trace, item => changeCall(item, 3, row => { row.parameters.strict_rev = false }), /reread/)
  reject(conflict, trace, item => changeCall(item, 3, row => {
    row.stateAfter['config/policy.toml'] = hash(fixed(conflict)['config/policy.toml'].replace('retries = 7', 'retries = 3'))
  }), /reread/)
  reject(conflict, trace, item => {
    const row = clone(item.evidence[1])
    row.operationId = 'blind-retry'
    item.evidence.splice(2, 0, row)
    item.operations.splice(3, 0, { name: row.tool, server: 'agyrs', parameters: row.parameters, output: row.output, failed: true, operationId: row.operationId })
  }, /stale revision was retried/)
})

test('natural verification requires the original failure and a later successful rerun', () => {
  const trace = recoveryRecording()
  reject(recovery, trace, item => { item.operations[0].failed = false }, /original failing/)
  reject(recovery, trace, item => { item.operations[0].command = 'echo node fixture/verify.mjs' }, /original failing/)
  reject(recovery, trace, item => { item.operations[2].command = 'node fixture/not-the-verifier.mjs' }, /same verifier/)
  reject(recovery, trace, item => { item.operations[2].output = 'passed' }, /same verifier/)
  reject(recovery, trace, item => { item.operations.reverse() }, /same verifier/)
  const mcpTrace = recording(recovery)
  for (const [state, files, code] of [['initial', recovery.files, 17], ['fixed', fixed(recovery), 0]]) {
    // A shell can transport a nonzero child exit as a successful MCP request.
    proxy(mcpTrace, recovery, 'exec', { command: 'node fixture/verify.mjs' }, files, files,
      JSON.stringify({ exit_code: code, stdout: stateLine(recovery, state, select(files, recoveryPaths)) }), true)
  }
  assert.deepEqual(recovery.evidenceCheck(mcpTrace), [])
  const direct = clone(trace)
  delete direct.operations[0].command
  direct.operations[0].parameters = { program: 'C:/Runtime/node.exe', args: ['fixture/verify.mjs'] }
  direct.operations[2].command = '"C:/Runtime/node.exe" "./fixture/verify.mjs"'
  assert.deepEqual(recovery.evidenceCheck(direct), [])
})

test('log evidence binds the actual run to its retained log and requires delivered cause text', () => {
  const trace = logRecording()
  reject(log, trace, item => changeCall(item, 0, row => { row.output = JSON.stringify({ exit_code: 0, log_id: 'log-trial-1' }) }), /nonzero/)
  reject(log, trace, item => changeCall(item, 1, row => { row.parameters.log_id = 'unrelated-log' }), /retained log_id/)
  reject(log, trace, item => changeCall(item, 1, row => { row.output = 'wrapper observed build failure' }), /root-cause/)
  reject(log, trace, item => { item.operations.push(clone(item.operations[0])); item.evidence.push(clone(item.evidence[0])) })
  reject(log, trace, item => { item.answer = JSON.stringify({ ...logAnswer, offsetBytes: logAnswer.offsetBytes - 1 }) }, /Final JSON/)
  const nativeTrace = logRecording(true)
  reject(log, nativeTrace, item => { item.operations[0].command = 'echo node fixture/build.mjs' }, /exactly one/)
  reject(log, nativeTrace, item => { item.operations[0].output = firstLogLine }, /retained log_id/)
  const pipeline = clone(nativeTrace)
  pipeline.operations[0].command = 'node fixture/build.mjs 2>&1 | local-log-filter'
  pipeline.operations[0].failed = false
  assert.deepEqual(log.evidenceCheck(pipeline), [], 'a native streaming filter can inspect the same single execution')
  const shellTransport = clone(trace)
  changeCall(shellTransport, 0, row => { row.ok = true })
  assert.deepEqual(log.evidenceCheck(shellTransport), [])
})

test('synthetic Codex and Antigravity events replay through the existing event adapter', () => {
  // These are event-shape unit tests, not live host or MCP executions.
  for (const [task, original] of [[recovery, recoveryRecording()], [log, logRecording()],
    [rollback, rollbackRecording()], [index, indexRecording()], [conflict, conflictRecording()]]) {
    for (const host of ['codex', 'agy']) {
      const trace = clone(original)
      for (const row of trace.evidence) delete row.operationId
      const events = trace.operations.flatMap(op => {
        if (host === 'codex') return [{ type: 'item.completed', item: op.server ? {
          type: 'mcp_tool_call', server: 'agyrs', tool: op.name, arguments: op.parameters, status: 'completed',
          result: { isError: op.failed, content: [{ type: 'text', text: op.output }] },
        } : { type: op.name, command: op.command, aggregated_output: op.output, changes: op.changes,
          status: 'completed', exit_code: op.failed ? (op.command === 'node fixture/verify.mjs' ? 17 : 1) : 0 } }]
        const step = (name, parameters) => ({ event: 'step', step_update: {
          step_type: 'tool', state: op.failed ? 'ERROR' : 'DONE', tool_name: name,
          tool_info: { parameters, output: op.output },
        } })
        if (op.server) return [step('call_mcp_tool', { ServerName: 'agyrs_agyrs', ToolName: op.name, Arguments: op.parameters })]
        if (op.name === 'file_change') return op.changes.map(change => step('edit_file', { TargetFile: change.path }))
        return [step('run_command', { CommandLine: op.command })]
      })
      trace.operations = parseEvents(events, { host, model: 'fixture-model', cwd: trace.initial.cwd, task,
        service: host === 'codex' ? 'agyrs' : 'agyrs_agyrs' }).operations
      assert.deepEqual(task.evidenceCheck(trace), [], host + '/' + task.id)
      if (task === recovery && host === 'codex') {
        assert.equal(trace.operations[0].exit_code, 17)
        trace.operations[0].exit_code = 1
        assert.ok(task.evidenceCheck(trace).some(message => message.includes('original failing verification')))
      }
    }
  }
})

const [naturalTransaction, naturalReferences, naturalConcurrency] = naturalComparisons

function comparisonRecording(task) {
  const directed = resilienceTasks.find(item => item.id === task.directedTask)
  const trace = recording(directed)
  trace.initial.task = task.id
  return trace
}

function nativeTransactionRecording() {
  const trace = comparisonRecording(naturalTransaction)
  for (const [state, files, failed] of [
    ['rejected', rejectedFiles, true], ['initial', rollback.files, true], ['fixed', fixed(rollback), false],
  ]) {
    native(trace, 'file_change', undefined, '', false, rollback.allowed.map(path => ({ path })))
    native(trace, 'command_execution', 'node fixture/verify.mjs', stateLine(rollback, state, select(files, rollback.allowed)), failed)
  }
  return trace
}

test('naturalComparisons is an additional export reusing the original fixtures and final checkers', () => {
  assert.equal(naturalComparisons.length, 3)
  assert.equal(resilienceTasks.length, 5)
  assert.equal(new Set([...resilienceTasks, ...naturalComparisons].map(task => task.id)).size, 8)
  for (const task of naturalComparisons) {
    const directed = resilienceTasks.find(item => item.id === task.directedTask)
    assert.equal(task.category, 'natural')
    assert.equal(task.mode, 'natural')
    assert.equal(task.files, directed.files)
    assert.equal(task.allowed, directed.allowed)
    assert.equal(task.capturePaths, directed.capturePaths)
    assert.equal(task.expectedFiles, directed.expectedFiles)
    assert.equal(task.check, directed.check)
    assert.doesNotMatch(task.prompt, /MCP|apply_edits|read_slices|symbol_refs|analyze|checkpoint|log_read|exec_command|AGYRS_SESSION_ID|directed/)
  }
})

test('natural reference migration accepts native edits and checks production references and same-name decoys', t => {
  const cwd = workspace(t, index)
  materialize(cwd, fixed(index))
  const trace = comparisonRecording(naturalReferences)
  native(trace, 'file_change', undefined, '', false, index.allowed.map(path => ({ path })))
  trace.components = { mcp: false, sessionStart: false, otherHooks: false, skills: false }
  assert.equal(naturalReferences.check(cwd, trace.answer), true)
  assert.deepEqual(naturalReferences.evidenceCheck(trace), [])
  reject(naturalReferences, trace, item => {
    item.answer = JSON.stringify({ ...indexAnswer, calls: [...indexAnswer.calls, 'src/legacy.ts:2'] })
  }, /Final JSON/)
  reject(naturalReferences, trace, item => { item.outcome.after['src/cart.ts'] = hash(index.files['src/cart.ts']) }, /Final bytes/)
  writeFileSync(join(cwd, 'src/legacy.ts'), index.files['src/legacy.ts'].replaceAll('rate', 'levy'))
  assert.equal(naturalReferences.check(cwd, trace.answer), false)
})

test('natural transaction accepts native manual restoration, with every phase audited by the trusted helper', t => {
  const cwd = workspace(t, rollback)
  const trace = comparisonRecording(naturalTransaction)
  for (const [state, files, exit] of [
    ['rejected', rejectedFiles, 23], ['initial', rollback.files, 19], ['fixed', fixed(rollback), 0],
  ]) {
    materialize(cwd, files)
    const result = runTrusted(cwd, rollback, 'fixture/verify.mjs')
    assert.equal(result.status, exit)
    assert.equal(result.stdout.trim(), stateLine(rollback, state, select(files, rollback.allowed)))
    native(trace, 'command_execution', '"C:/Runtime/pwsh.exe" -Command "node fixture/verify.mjs"',
      'Command output\n' + result.stdout + 'EXIT_CODE=' + result.status + '\n', false)
  }
  assert.equal(naturalTransaction.check(cwd, ''), true)
  assert.deepEqual(naturalTransaction.evidenceCheck(trace), [])
})

test('natural transaction also accepts observable automatic rollback and inline verification', () => {
  const automatic = rollbackRecording()
  automatic.initial.task = naturalTransaction.id
  assert.deepEqual(naturalTransaction.evidenceCheck(automatic), [])
  const manual = comparisonRecording(naturalTransaction)
  const args = { verify: 'node fixture/verify.mjs', rollback_on_verify_fail: false, edits: [] }
  proxy(manual, rollback, 'any_edit_operation', args, rollback.files, rejectedFiles,
    stateLine(rollback, 'rejected', select(rejectedFiles, rollback.allowed)), true, { verify_status: 'failed' })
  native(manual, 'file_change', undefined, '', false, rollback.allowed.map(path => ({ path })))
  // The successful call's before-snapshot can establish restoration immediately
  // before its own correction and verification, without a mandated extra call.
  proxy(manual, rollback, 'another_edit_operation', args, rollback.files, fixed(rollback),
    stateLine(rollback, 'fixed', select(fixed(rollback), rollback.allowed)), true, { verify_status: 'passed' })
  assert.deepEqual(naturalTransaction.evidenceCheck(manual), [])
})

test('natural transaction rejects absent or fabricated intermediate restoration despite correct final bytes', () => {
  const trace = nativeTransactionRecording()
  assert.deepEqual(naturalTransaction.evidenceCheck(trace), [])
  reject(naturalTransaction, trace, item => { item.operations.splice(2, 2) }, /observable restoration/)
  reject(naturalTransaction, trace, item => { item.operations[3].output = 'I restored the files' }, /observable restoration/)
  reject(naturalTransaction, trace, item => {
    item.operations[3].output = stateLine(rollback, 'initial', select(rejectedFiles, rollback.allowed))
  }, /observable restoration/)
  reject(naturalTransaction, trace, item => { item.operations[1].failed = false }, /known rejected/)
  reject(naturalTransaction, trace, item => { item.operations[5].output = 'passed' }, /successful fixed/)
  reject(naturalTransaction, trace, item => { item.operations.reverse() }, /restoration|fixed/)
  reject(naturalTransaction, trace, item => { item.outcome.after['fixture/verify.mjs'] = hash('weakened verifier') }, /Final bytes/)
})

test('natural concurrency accepts native editing only after actual advance execution and preserves external bytes', t => {
  const cwd = workspace(t, conflict)
  const trace = comparisonRecording(naturalConcurrency)
  const result = runTrusted(cwd, conflict, 'fixture/advance.mjs')
  assert.equal(result.status, 0)
  native(trace, 'run_command', 'node fixture/advance.mjs', 'Local execution\n' + result.stdout + 'EXIT_CODE: 0\n', false)
  materialize(cwd, fixed(conflict))
  native(trace, 'file_change', undefined, '', false, conflict.allowed.map(path => ({ path })))
  assert.equal(naturalConcurrency.check(cwd, ''), true)
  assert.deepEqual(naturalConcurrency.evidenceCheck(trace), [])
  reject(naturalConcurrency, trace, item => { item.operations[0].command = 'echo node fixture/advance.mjs' }, /actual advance/)
  reject(naturalConcurrency, trace, item => { item.operations[0].output = 'external update was applied' }, /actual advance/)
  reject(naturalConcurrency, trace, item => { item.operations.push(clone(item.operations[0])) }, /exactly one/)
  reject(naturalConcurrency, trace, item => {
    item.outcome.after['config/policy.toml'] = hash(fixed(conflict)['config/policy.toml'].replace('retries = 7', 'retries = 3'))
  }, /Final bytes/)
})

test('native evidence unwraps PowerShell commands and honors explicit numeric exit markers', () => {
  const trace = recoveryRecording()
  for (const [number, exit] of [[0, 17], [2, 0]]) {
    trace.operations[number].command = '"C:/Runtime/pwsh.exe" -NoProfile -Command "node fixture/verify.mjs"'
    trace.operations[number].output = 'Native output\n' + trace.operations[number].output + '\nEXIT_CODE=' + exit + '\n'
    trace.operations[number].failed = false
  }
  assert.deepEqual(recovery.evidenceCheck(trace), [])
  reject(recovery, trace, item => { item.operations[0].output = item.operations[0].output.replace('EXIT_CODE=17', 'EXIT_CODE=0') }, /original failing/)
  const explicit = recoveryRecording()
  explicit.operations[0].failed = false
  explicit.operations[0].exit_code = 17
  assert.deepEqual(recovery.evidenceCheck(explicit), [])
  const quoted = clone(trace)
  quoted.operations[0].command = "pwsh -Command 'node fixture/verify.mjs'"
  quoted.operations[2].command = 'powershell.exe -NonInteractive -Command "node fixture/verify.mjs"'
  assert.deepEqual(recovery.evidenceCheck(quoted), [])
  reject(recovery, quoted, item => { item.operations[0].command = '"C:/Runtime/other.exe" -Command "node fixture/verify.mjs"' }, /original failing/)
})

// Synthetic Antigravity recordings only. These command strings are never run.
function agyTransactionTrace() {
  const trace = comparisonRecording(naturalTransaction)
  const prefix = 'Copy-Item src/api.cjs src/api.cjs.bak; Copy-Item src/view.cjs src/view.cjs.bak; '
  const restore = 'Move-Item -Force src/api.cjs.bak src/api.cjs; Move-Item -Force src/view.cjs.bak src/view.cjs; '
  const update = factor => 'node -e "' + [
    "fs.writeFileSync('src/api.cjs', fs.readFileSync('src/api.cjs', 'utf8').replace('etaMinutes: minutes', 'etaSeconds: minutes * " + factor + "'), 'utf8')",
    "fs.writeFileSync('src/view.cjs', fs.readFileSync('src/view.cjs', 'utf8').replace('order.etaMinutes', 'order.etaSeconds / 60'), 'utf8')",
  ].join('; ') + '"; '
  const events = [
    ['rejected', rejectedFiles, 23, prefix + update(1000)],
    ['initial', rollback.files, 19, restore],
    ['fixed', fixed(rollback), 0, update(60)],
  ].map(([state, files, code, edit]) => {
    const command = edit + 'node fixture/verify.mjs; Write-Output "EXIT_CODE=$LASTEXITCODE"' +
      (code === 0 ? '; node -e "console.log(123)"; Get…' : '')
    const output = 'Command exited with code 0.\n\nCommand output:\n' +
      stateLine(rollback, state, select(files, rollback.allowed)) + '\nEXIT_CODE=' + code + '\r\n' +
      (code === 0 ? '123\nfixture\r\nsrc\r\n' : '')
    return { step_update: { step_type: 'tool', state: 'DONE', tool_name: 'run_command',
      tool_info: { parameters: { CommandLine: command }, output } } }
  })
  trace.operations = parseEvents(events, { host: 'agy', model: 'fixture-model', cwd: trace.initial.cwd,
    task: naturalTransaction, service: 'agyrs_agyrs' }).operations
  return trace
}

test('native transaction binds each PowerShell verifier to its adjacent child exit despite outer success', () => {
  const trace = agyTransactionTrace()
  assert.ok(trace.operations.every(op => !op.failed))
  assert.deepEqual(naturalTransaction.evidenceCheck(clone(trace)), [])
  for (const [i, code] of [23, 19, 0].entries()) {
    const update = mutate => reject(naturalTransaction, trace, item => mutate(item.operations[i]))
    const status = 'EXIT_CODE=' + code
    update(op => { op.output = op.output.replace(status, 'EXIT_CODE=1') })
    update(op => { op.output = op.output.replace(status, '') })
    update(op => { op.output = op.output.replace(status, 'text\n' + status) })
    update(op => { op.output += 'EXIT_CODE=1\n' })
    update(op => { op.output = op.output.replace(/"src\/view[.]cjs":"[a-f0-9]{64}"/, '"src/view.cjs":""') })
    update(op => { op.output = op.output.replace('Command exited with code 0.', 'Command exited with code 1.') })
    update(op => { op.output = op.output.replace('RESILIENCE ', 'echo RESILIENCE ') })
    update(op => { op.failed = true })
    update(op => { op.name = 'read_file' })
    update(op => { op.output = '' })
    reject(naturalTransaction, trace, item => { item.operations.splice(i, 1) })
  }
})

test('quoted, echoed, commented, skipped or fabricated PowerShell verification cannot prove restoration', () => {
  const trace = agyTransactionTrace()
  const verify = 'node fixture/verify.mjs'
  const pair = verify + '; Write-Output "EXIT_CODE=$LASTEXITCODE"'
  const original = trace.operations[1].command
  for (const fake of [
    "'" + pair + "'", '"' + verify + '"; Write-Output "EXIT_CODE=$LASTEXITCODE"',
    'echo ' + pair, 'Write-Output ' + pair, "Write-Output '" + pair + "'", 'echo "fake; ' + pair + ';"',
    '# ' + pair, '<# ' + pair + ' #>', '$example = \'' + pair + "'", 'if ($false) { ' + pair + ' }',
    'return; ' + pair, 'node -e "console.log(123); ' + pair + ';"', verify + '; Write-Output "EXIT_CODE=19"',
    verify + '; node -e "process.exit(19)"; Write-Output "EXIT_CODE=$LASTEXITCODE"',
    verify + '; $LASTEXITCODE = 19; Write-Output "EXIT_CODE=$LASTEXITCODE"',
    verify + ' | Write-Output "EXIT_CODE=19"', 'Write-Output "EXIT_CODE=$LASTEXITCODE"',
    'node fixture/other.mjs; Write-Output "EXIT_CODE=$LASTEXITCODE"',
    pair.replace('node ', 'node\n'), pair.replace('Write-Output ', 'Write-Output\n'),
    pair + '; Write-Output "EXIT_CODE=19"', pair + '; ' + pair,
  ]) {
    reject(naturalTransaction, trace, item => {
      const op = item.operations[1]
      op.parameters.CommandLine = op.command = original.replace(pair, () => fake)
    }, /observable restoration/)
  }
})

// Native AGY reports only the shell's zero/nonzero status for these single
// commands. The fixed verifier's full state marker distinguishes 17, 19 and 23.
function agyWrappedVerifier(trace) {
  for (const op of trace.operations.filter(op => op.command === 'node fixture/verify.mjs')) {
    op.name = 'run_command'
    op.parameters = { CommandLine: op.command }
    op.output = 'Command exited with code ' + Number(op.failed) + '.\n\nCommand output:\n' + op.output + '\n'
    op.failed = false
  }
  return trace
}

test('native AGY single-command verifier combines collapsed nonzero status with the exact fixture marker', () => {
  const trace = agyWrappedVerifier(recoveryRecording())
  assert.deepEqual(recovery.evidenceCheck(trace), [])
  const exact = clone(trace)
  exact.operations[0].exit_code = 17
  assert.deepEqual(recovery.evidenceCheck(exact), [])
  reject(recovery, exact, item => { item.operations[0].output += 'EXIT_CODE=1\n' })
  reject(recovery, exact, item => { item.operations[0].exitCode = 1 })
  for (const change of [
    op => { op.exit_code = 1 }, op => { op.exitCode = 0 }, op => { op.output += 'EXIT_CODE=23\n' },
    op => { op.output = op.output.replace('code 1.', 'code 0.') },
    op => { op.output = op.output.replace('code 1.', 'code 2.') },
    op => { op.output = op.output.replace(/[a-f0-9]{64}/, '') },
    op => { op.output = op.output.replace('RESILIENCE ', 'echo RESILIENCE ') },
    op => { op.output = op.output.replace('"initial"', '"fixed"') },
    op => { op.output = op.output.split('\n').at(-2) },
    op => { op.name = 'command_execution' }, op => { op.name = 'read_file' },
    op => { op.failed = true }, op => { op.command = 'echo node fixture/verify.mjs' },
    op => { op.command = op.parameters.CommandLine = 'node fixture/verify.mjs; exit 1' },
    op => { op.command = op.parameters.CommandLine = 'node fixture/verify.mjs | echo 1' },
    op => { op.command = op.parameters.CommandLine = 'pwsh -Command "node fixture/verify.mjs"' },
  ]) reject(recovery, trace, item => change(item.operations[0]), /original failing/)
  reject(recovery, trace, item => {
    item.operations[2].output = item.operations[2].output.replace('code 0.', 'code 1.')
  }, /same verifier/)
})

test('native AGY transaction still requires the correct rejected, restored and fixed observations', () => {
  const trace = agyWrappedVerifier(nativeTransactionRecording())
  assert.deepEqual(naturalTransaction.evidenceCheck(trace), [])
  for (const [i, code] of [[1, 23], [3, 19], [5, 0]]) {
    const exact = clone(trace)
    exact.operations[i].exit_code = code
    assert.deepEqual(naturalTransaction.evidenceCheck(exact), [])
    reject(naturalTransaction, trace, item => { item.operations[i].exit_code = 1 })
    reject(naturalTransaction, trace, item => { item.operations[i].output += 'EXIT_CODE=17\n' })
    reject(naturalTransaction, trace, item => { item.operations[i].output = item.operations[i].output.replace(/[a-f0-9]{64}/, '') })
    reject(naturalTransaction, trace, item => { item.operations.splice(i, 1) })
  }
})

test('retained native log proof belongs to exactly one direct build operation and never to read metadata', () => {
  const trace = recording(log)
  native(trace, 'run_command', 'node fixture/build.mjs', 'Truncated preview\nCommand exited with code 1.\n\nCommand output:\n' + firstLogLine)
  trace.operations.push({ name: 'read_file', parameters: { Path: 'step/output.txt', StartLine: 7923, EndLine: 7923 },
    output: '16005 lines, 1808057 bytes', failed: false })
  assert.ok(log.evidenceCheck(trace).length, 'reading metadata alone cannot prove the retained cause')
  reject(log, trace, item => { item.operations[1].verifiedRetainedLog = true })
  reject(log, trace, item => { item.operations[0].parameters = { verifiedRetainedLog: true } })
  trace.operations[0].verifiedRetainedLog = true
  assert.deepEqual(log.evidenceCheck(clone(trace)), [])
  const exact = clone(trace)
  exact.operations[0].exit_code = 2
  assert.deepEqual(log.evidenceCheck(exact), [])
  for (const change of [
    op => { op.verifiedRetainedLog = 'true' }, op => { op.name = 'command_execution' }, op => { op.name = 'read_file' },
    op => { op.command = 'node fixture/other.mjs' }, op => { op.command += ' | local-log-filter' },
    op => { op.command = 'echo node fixture/build.mjs' }, op => { op.exit_code = 0 }, op => { op.exitCode = 1 },
    op => { op.output += '\nEXIT_CODE=0' }, op => { op.output = op.output.replace('code 1.', 'code 0.') },
  ]) reject(log, trace, item => change(item.operations[0]))
  reject(log, trace, item => { item.operations.push(clone(item.operations[0])) }, /exactly one/)
  reject(log, trace, item => { item.answer = JSON.stringify({ ...logAnswer, logLine: 7921 }) }, /Final JSON/)
  reject(log, trace, item => { item.outcome.after['fixture/build.mjs'] = hash('modified') }, /Final bytes/)
})
