import assert from 'node:assert/strict'
import { homedir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { antigravityEnv, parseHostArgs, parseOracle, verifyHostEvents, verifyWorkflowOutputs, workflowRequests } from '../scripts/verify-antigravity.mjs'
import { boundaryResults, controlResults, mixedContinuation } from '../scripts/antigravity-boundary.mjs'

const workspace = resolve('workspace-源码')
const definitionsDir = join(homedir(), '.gemini', 'antigravity-cli', 'mcp', 'agyrs_agyrs')
const expected = {
  batch_search: { inputs: { queries: [{ type: 'text', pattern: '入口' }] }, output: 'file.rs\n  1: 入口' },
  quick_outline: { inputs: { paths: ['file.rs'] }, output: 'file.rs\n  L1: fn main' },
  read_slices: { inputs: { slices: [{ path: 'file.rs', symbol: 'main' }] }, output: '1:fn main() {}' },
  analyze: { inputs: { action: 'task_context', query: 'file' }, output: '## Task Context\nfile.rs' },
}
const args = name => ({ cwd: workspace, ...expected[name].inputs })
const event = (tool_name, parameters, output) => ({
  event: 'step_update', step_update: {
    step_type: 'tool', state: 'DONE', tool_name, tool_info: { parameters, output },
  },
})
function lazyEvents(name, request, dir = definitionsDir) {
  return [
    event('read_file', { Path: join(dir, name + '.json') }, 'lazy schema'),
    event('call_mcp_tool', {
      ServerName: 'agyrs_agyrs', ToolName: name, Arguments: { cwd: workspace, ...request.inputs },
    }, request.output),
  ]
}
function successfulEvents(dir = definitionsDir) {
  return [
    event('mcp_agyrs_agyrs_batch_search', args('batch_search'), expected.batch_search.output),
    ...lazyEvents('quick_outline', expected.quick_outline, dir),
    event('mcp_agyrs_agyrs_read_slices', args('read_slices'), expected.read_slices.output),
    ...lazyEvents('analyze', expected.analyze, dir),
    { event: 'result', result: { status: 'SUCCESS', response: '已完成' } },
  ]
}

test('workflow launch isolates inherited Codex rendering and session settings', () => {
  const env = antigravityEnv({}, {
    agyrs_host_profile: 'codex', AGYRS_OUTPUT_PROFILE: 'adaptive', AGYRS_MAX_INLINE_BYTES: '32768',
    AGYRS_IPC_DIR: 'other', CODEX_THREAD_ID: 'other', Path: 'system',
  })
  assert.equal(env.AGYRS_HOST_PROFILE, 'antigravity')
  assert.equal(env.Path, 'system')
  for (const key of ['agyrs_host_profile', 'AGYRS_OUTPUT_PROFILE', 'AGYRS_MAX_INLINE_BYTES', 'AGYRS_IPC_DIR', 'CODEX_THREAD_ID']) {
    assert.ok(!Object.hasOwn(env, key), key)
  }
})

test('workflow selection ignores obsolete environment filters and respects registration flags', () => {
  const env = { AGYRS_TOOL_PROFILE: 'code', AGYRS_TOOLS: 'trace', AGYRS_READ_ONLY: '1' }
  const defaults = workflowRequests({ env })
  assert.deepEqual(Object.keys(defaults.requests), ['batch_search', 'read_slices', 'apply_edits', 'exec_batch'])
  assert.deepEqual(defaults.skipped, [])
  assert.equal(defaults.requests.apply_edits.inputs.dry_run, true)
  const readOnly = workflowRequests({ args: ['mcp', '--workspace', '.', '--ipc', '--read-only'] })
  assert.deepEqual(Object.keys(readOnly.requests), ['batch_search', 'read_slices'])
  assert.deepEqual(readOnly.skipped, ['apply_edits (--read-only)', 'exec_batch (--read-only)'])
  const code = workflowRequests({ args: ['--profile', 'code+verify', '--tools', 'exec_batch, apply_edits'] })
  assert.deepEqual(Object.keys(code.requests), ['apply_edits'])
  assert.ok(code.skipped.includes('exec_batch (--profile code+verify)'))
  assert.throws(() => workflowRequests({ args: ['--profile', 'code+verify', '--tools', 'exec_batch,trace'] }),
    /No enabled workflows.*exec_batch.*--profile code\+verify/)
  const shell = workflowRequests({ args: ['--profile=shell'] })
  assert.deepEqual(Object.keys(shell.requests), ['exec_batch'])
  assert.throws(() => shell.requests.exec_batch.validate('{"ok":true}'), /both successful stdout/)
})

test('disabled workflows are reported and excluded from allowed host calls regardless of eager loading', () => {
  const { requests, skipped } = workflowRequests({
    args: ['--tools=batch_search,apply_edits,exec_batch'],
    tools: { batch_search: { eager: false }, apply_edits: { enabled: false, eager: true }, exec_batch: { enabled: false } },
  })
  assert.deepEqual(Object.keys(requests), ['batch_search'])
  assert.deepEqual(skipped, ['read_slices (excluded by --tools)', 'apply_edits (disabled in mcp_config.json)',
    'exec_batch (disabled in mcp_config.json)'])
  const success = successfulEvents().at(-1)
  assert.throws(() => verifyHostEvents([success], workspace, requests), /Missing completed host call: batch_search/)
  assert.throws(() => verifyHostEvents([event('mcp_agyrs_agyrs_apply_edits', {}, ''), success], workspace, requests),
    /Unexpected agyrs tool: apply_edits/)
})

test('the read workflow fits the registered schema and checks coverage before a host call', () => {
  const env = { AGYRS_MAX_INLINE_BYTES: '1024' }
  const { read_slices } = workflowRequests({ env }).requests
  assert.equal(read_slices.inputs.max_chars, 1024)
  read_slices.output = 'only a partial long function'
  assert.throws(() => verifyWorkflowOutputs({ read_slices }, workspace), /continuation.*1024.*AGYRS_MAX_INLINE_BYTES/)
  assert.equal(workflowRequests({ env: { agyrs_max_inline_bytes: '2399' } }).requests.read_slices.inputs.max_chars, 2399)
  assert.equal(workflowRequests({ env: { AGYRS_MAX_INLINE_BYTES: ' ' } }).requests.read_slices.inputs.max_chars, 2400)
  assert.ok(workflowRequests({ env, tools: { read_slices: { enabled: false } } }).requests.batch_search)
})

test('selected workflows still validate revisions, continuation and dry run when other tools are hidden', () => {
  const cwd = process.cwd()
  const { batch_search, read_slices, apply_edits } = workflowRequests({}).requests
  const rev = '0123456789ab'
  const [long, short] = read_slices.inputs.slices
  const resume = { cwd, session_id: read_slices.inputs.session_id,
    slices: [{ path: long.path, expected_rev: 'aaaabbbbcccc', start_line: 3, end_line: 8 }] }
  batch_search.output = '[rev:' + rev + '] self.content_loaded'
  read_slices.output = long.path + ' L1-L8 [rev:aaaabbbbcccc, 8L]\n[truncated at L2/8] [resume request: ' +
    JSON.stringify(resume) + ']\n' + short.path + ' L1-L3 [rev:' + rev + ', 3L]\n1:self.content_loaded'
  apply_edits.output = '0 files modified [rev:' + rev + ']'
  verifyWorkflowOutputs({ batch_search, read_slices }, cwd)
  verifyWorkflowOutputs({ read_slices, apply_edits }, cwd)
  verifyWorkflowOutputs({ apply_edits }, cwd)
  apply_edits.output = '0 files modified [rev:000000000000]'
  assert.throws(() => verifyWorkflowOutputs({ read_slices, apply_edits }, cwd), /edit preview/)
  apply_edits.output = '1 file modified [rev:' + rev + ']'
  assert.throws(() => verifyWorkflowOutputs({ apply_edits }, cwd), /edit preview/)
  batch_search.output = '[rev:000000000000] self.content_loaded'
  assert.throws(() => verifyWorkflowOutputs({ batch_search, read_slices }, cwd), /continuation/)
  read_slices.output = read_slices.output.replace('L2/', 'L4/')
  assert.throws(() => verifyWorkflowOutputs({ read_slices }, cwd), /continuation/)
})

test('verifies the 4 eager and 11 lazy default tool outputs regardless of the final answer language', () => {
  verifyHostEvents(successfulEvents(), workspace, expected)
  const remainingDefault = {
    apply_edits: { inputs: { dry_run: true, edits: [{ path: 'file.rs', target: 'x', replacement: 'y' }] }, output: '0 files modified' },
    exec: { inputs: { command: 'echo ok' }, output: '{"exit_code":0}' },
    checkpoint: { inputs: { action: 'list' }, output: '[]' },
    changes: { inputs: { target: 'initial' }, output: '{"verify_delta":"unavailable"}' },
    inspect: { inputs: { path: 'file.rs', symbol: 'main' }, output: '[static] main' },
    trace: { inputs: { symbol: 'main' }, output: '[static] main' },
    verify_delta: { inputs: {}, output: 'verify_delta [no_baseline] comparison unavailable' },
    code_actions: { inputs: { path: 'file.rs', line: 1 }, output: '[semantic] [effects: none] 0 text fix(es).' },
    rename_symbol: { inputs: { path: 'file.rs', symbol: 'main', new_name: 'entry', dry_run: true }, output: '[effects: none]' },
    exec_batch: { inputs: { commands: [{ command: 'echo ok' }] }, output: '{"ok":true}' },
    log_read: { inputs: { log_id: 'log-1' }, output: '{"stdout":""}' },
  }
  const remainingEvents = [
    event('mcp_agyrs_agyrs_apply_edits', { cwd: workspace, ...remainingDefault.apply_edits.inputs }, remainingDefault.apply_edits.output),
    event('mcp_agyrs_agyrs_exec', { cwd: workspace, ...remainingDefault.exec.inputs }, remainingDefault.exec.output),
    ...['inspect', 'trace', 'verify_delta', 'code_actions', 'rename_symbol', 'changes', 'checkpoint', 'exec_batch', 'log_read']
      .flatMap(name => lazyEvents(name, remainingDefault[name])),
    { event: 'result', result: { status: 'SUCCESS', response: '已完成' } },
  ]
  verifyHostEvents(remainingEvents, workspace, remainingDefault)
})

test('rejects a SUCCESS result carrying denied_actions, or a failed tool without that marker', () => {
  const events = successfulEvents()
  events.at(-1).result.denied_actions = [{ display_name: 'McpAgyrsAgyrsBatchSearch' }]
  assert.throws(() => verifyHostEvents(events, workspace, expected), /denied_actions/)
  delete events.at(-1).result.denied_actions
  events[0].step_update.state = 'ERROR'
  assert.throws(() => verifyHostEvents(events, workspace, expected), /Host tool failed/)
  for (const state of ['FAILED', 'CANCELLED', 'CANCELED']) {
    events[0].step_update.state = state
    assert.throws(() => verifyHostEvents([events[0], ...successfulEvents()], workspace, expected), /Host tool failed/)
  }
})

test('an explicit oracle always requires both SHA-256 digests', () => {
  const valid = { search: 'a'.repeat(64), read_merged: 'b'.repeat(64) }
  assert.deepEqual(parseOracle(JSON.stringify(valid)), valid)
  for (const bad of [false, null, 0, '', [], {}, { search: valid.search }, { ...valid, read_merged: 'A'.repeat(64) }]) {
    assert.throws(() => parseOracle(JSON.stringify(bad)), /--oracle requires/)
  }
})

test('even successful required calls cannot hide an extra write, foreign server, or unrelated file read', () => {
  const extra = [
    event('write_file', { Path: join(workspace, 'file.rs') }, 'OK'),
    event('call_mcp_tool', { ServerName: 'other', ToolName: 'analyze' }, 'OK'),
    event('read_file', { Path: join(workspace, 'analyze.json') }, 'OK'),
  ]
  for (const step of extra) {
    const events = successfulEvents()
    events.splice(events.length - 1, 0, step)
    assert.throws(() => verifyHostEvents(events, workspace, expected), /Unexpected/)
  }
})

test('a paraphrase cannot mask a missing call, changed query, or partial reply', () => {
  const events = successfulEvents()
  for (const name of ['quick_outline', 'analyze']) {
    const missing = events.filter(e => e.step_update?.tool_info.parameters.ToolName !== name)
    assert.throws(() => verifyHostEvents(missing, workspace, expected), { message: 'Missing completed host call: ' + name })
  }
  const info = events[0].step_update.tool_info
  info.parameters = { ...info.parameters, queries: [] }
  assert.throws(() => verifyHostEvents(events, workspace, expected), /arguments/)
  info.parameters = args('batch_search')
  info.output = info.output.slice(0, -1)
  assert.throws(() => verifyHostEvents(events, workspace, expected), /output differs/)
})

test('ignores only a trailing host spill footer when comparing outputs', () => {
  const footer = '\n[full output spilled (10548 B, 209 lines): C:\\data\\read_slices-0001.txt \u2014 read_slices by line range]'
  const events = successfulEvents()
  const info = events.find(e => e.step_update?.tool_name === 'mcp_agyrs_agyrs_read_slices').step_update.tool_info
  info.output = expected.read_slices.output + footer
  verifyHostEvents(events, workspace, expected)
  info.output = expected.read_slices.output + footer + '\nextra'
  assert.throws(() => verifyHostEvents(events, workspace, expected), /output differs/)
  info.output = 'changed' + footer
  assert.throws(() => verifyHostEvents(events, workspace, expected), /output differs/)
})

test('budgeted host reads re-render with the exact spill footer cost, without accepting a partial body', () => {
  const events = successfulEvents()
  const info = events.find(e => e.step_update?.tool_name === 'mcp_agyrs_agyrs_read_slices').step_update.tool_info
  const footer = '\n[full output spilled (10548 B, 209 lines): C:\\data\\🧪.txt — read_slices by line range]'
  info.parameters = { ...info.parameters, max_chars: 2400 }
  info.output = 'budgeted read' + footer
  const read_slices = {
    ...expected.read_slices, inputs: { ...expected.read_slices.inputs, max_chars: 2400 },
    outputWithBudget(limit) {
      assert.equal(limit, 2400 - [...footer].length)
      return 'budgeted read'
    },
  }
  verifyHostEvents(events, workspace, { ...expected, read_slices })
  info.output = 'budgeted' + footer
  assert.throws(() => verifyHostEvents(events, workspace, { ...expected, read_slices }), /output differs/)
})

test('alternate plugin, executable and lazy schema paths remain independent and precise', () => {
  const options = parseHostArgs(['--workflows', '源目录', '--plugin-dir', '安装 A', '--agy', 'cli A/agy.exe',
    '--definitions-dir', 'schema B/agyrs_agyrs'])
  assert.equal(options.workspace, '源目录')
  assert.equal(options.pluginDir, resolve('安装 A'))
  assert.equal(options.agy, resolve('cli A/agy.exe'))
  assert.equal(options.definitionsDir, resolve('schema B/agyrs_agyrs'))
  assert.throws(() => verifyHostEvents(successfulEvents(), workspace, expected, options.definitionsDir), /Unexpected/)
  const events = successfulEvents(options.definitionsDir)
  verifyHostEvents(events, workspace, expected, options.definitionsDir)
  const schema = events.find(e => e.step_update?.tool_name === 'read_file').step_update.tool_info
  schema.parameters.Path = join(options.definitionsDir, 'exec.json')
  assert.throws(() => verifyHostEvents(events, workspace, expected, options.definitionsDir), /Unexpected/)
})

test('the synthetic boundary scenario cannot select a real workspace, workflow or oracle', () => {
  const options = parseHostArgs(['--boundary', '--bin', 'target/release/agyrs.exe'])
  assert.ok(options.boundary)
  assert.equal(options.bin, 'target/release/agyrs.exe')
  for (const extra of [['repo'], ['--workflows'], ['--oracle', 'oracle.json'], ['--definitions-dir', 'defs']]) {
    assert.throws(() => parseHostArgs(['--boundary', ...extra]), /synthetic workspace/)
  }
  assert.throws(() => parseHostArgs(['--boundary', '--bin', 'a', '--plugin-dir', 'b']), /replaces/)
  assert.throws(() => parseHostArgs(['--workflows', '--bin', 'a']), /only for/)
  assert.throws(() => parseHostArgs(['--plugin-dir', ' ']), /requires a path/)
})

function boundaryProbe(output) {
  const expected = '测🙂"\\'.repeat(1138)
  const args = { cwd: workspace, slices: [{ path: 'sample.txt', start_line: 1, end_line: 1 }] }
  return {
    calls: [{ args, expected, kind: 'unicode+escapes' }],
    events: [event('mcp_agyrs_agyrs_read_slices', args, output ?? expected)],
    outputs: [output ?? expected],
  }
}

test('boundary checks count UTF-8 tool text, distinguishing host clipping from generic mismatches', () => {
  const sample = boundaryResults(boundaryProbe())[0]
  assert.deepEqual(sample, { kind: 'unicode+escapes', expectedBytes: 10242, receivedBytes: 10242, exact: true })
  const clipped = "The tool's output was truncated due to being too long. Partial text"
  assert.deepEqual(boundaryResults(boundaryProbe(clipped))[0],
    { ...sample, exact: false, receivedBytes: Buffer.byteLength(clipped) })
  assert.throws(() => boundaryResults(boundaryProbe('... [truncated for wire budget]')), /Unrecognized/)
})

test('a host event alone cannot certify what reached the model', () => {
  const probe = boundaryProbe()
  assert.throws(() => boundaryResults({ ...probe, outputs: [] }), /missing/)
  assert.throws(() => boundaryResults({ ...probe, outputs: ['modified'] }), /differ/)
  assert.throws(() => boundaryResults({ ...probe, events: [...probe.events, ...probe.events] }), /Unexpected/)
  probe.events[0].step_update.tool_info.parameters = { cwd: workspace, slices: [] }
  assert.throws(() => boundaryResults(probe), /Arguments/)
})

test('mixed reads finish empty and short files once and replay only the remaining bounded rows', () => {
  const files = new Map([
    ['empty.txt', []], ['long.txt', ['a', 'b', 'c', 'd', 'e']], ['short.txt', ['a', 'b', 'c', 'd']],
  ])
  const long = { path: 'long.txt', start_line: 2, end_line: 4 }
  const args = { cwd: workspace, session_id: 'probe', slices: [
    { path: 'empty.txt' }, long, { path: 'short.txt', start_line: 2, end_line: 3 },
  ] }
  const rest = { ...long, start_line: 3, expected_rev: 'dbbc47f2a90b' }
  const next = { ...args, slices: [rest] }
  const head = [
    'empty.txt [rev:e3b0c44298fc, 0L]',
    'long.txt L2-L4 [rev:dbbc47f2a90b, 5L]\n2:b\n[long.txt truncated at L2/5] [resume request: ' + JSON.stringify(next) + ']',
    'short.txt L2-L3 [rev:f729ae0cbcc8, 4L]\n2:b\n3:c',
  ].join('\n\n')
  const tail = 'long.txt L3-L4 [rev:dbbc47f2a90b, 5L]\n3:c\n4:d'
  assert.deepEqual(mixedContinuation(args, head, files), next)
  assert.equal(mixedContinuation(next, tail, files), undefined)
  for (const bad of [{ ...next, cwd: dirname(workspace) }, { ...next, session_id: 'other' },
    { ...next, slices: [{ ...rest, start_line: 4 }] }, { ...next, slices: [{ ...rest, end_line: 5 }] },
    { ...next, slices: [{ ...rest, expected_rev: '000000000000' }] }]) {
    const altered = head.replace(JSON.stringify(next), JSON.stringify(bad))
    assert.throws(() => mixedContinuation(args, altered, files), /continuation/)
  }
  assert.throws(() => mixedContinuation(args, head.slice(head.indexOf('long.txt')), files), /section/)
  assert.throws(() => mixedContinuation(args, head + '\n4:d', files), /rows/)
  assert.throws(() => mixedContinuation(next, tail.replace('4:d', '3:c'), files), /rows/)
  assert.throws(() => mixedContinuation(next, tail + '\n[resume request: ' + JSON.stringify(next) + ']', files), /continuation/)
})

test('normal-budget reads must replay the exact cursor and recover every source character', () => {
  const rev = '0123456789ab'
  const slice = { path: 'sample.txt', start_line: 1, end_line: 1 }
  const initial = { cwd: workspace, slices: [slice] }
  const resume = { cwd: workspace, slices: [{ ...slice, expected_rev: rev, start_char: 2 }] }
  const header = 'sample.txt [rev:' + rev + ', 1L]\n1:'
  const probe = (head = '测🙂', tail = 'tail', next = resume) => {
    const outputs = [header + head + '\n[resume request: ' + JSON.stringify(next) + ']', header + tail]
    const calls = [{ args: initial, expected: '测🙂tail', kind: 'mixed' }, { args: resume }]
    const events = calls.map((call, i) => event('mcp_agyrs_agyrs_read_slices', call.args, outputs[i]))
    return { outputs, calls, events }
  }
  const result = controlResults(probe())[0]
  assert.equal(result.firstChars, 2)
  assert.equal(result.totalChars, 6)
  assert.equal(result.recovered, true)
  assert.throws(() => controlResults(probe('测')), /budgeted read/)
  assert.throws(() => controlResults(probe('测🙂', 'ail')), /recover the source/)
  assert.throws(() => controlResults(probe('测🙂', 'tail', { ...resume, cwd: dirname(workspace) })), /budgeted read/)
})
