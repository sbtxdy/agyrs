import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { pluginActivity, waitForTrialIpc, withAgyPlugin } from './plugins.mjs'
import { pluginGroups, surfaces } from './surface.mjs'
import { surfaceTasks } from './surface-tasks.mjs'
import { promptFor } from './hosts.mjs'
import { report, score } from './trace.mjs'

const digest = bytes => createHash('sha256').update(bytes).digest('hex')

test('the plugin experiment changes only the preload sets and uses identical questions', () => {
  const matrix = surfaces(resolve(process.env.AGYRS_UNIFIED_BIN || 'target/release/agyrs.exe'), pluginGroups)
  assert.deepEqual(Object.keys(matrix), ['agy'])
  const four = ['batch_search', 'apply_edits', 'read_slices', 'exec']
  for (const [host, { previous, candidate, native }] of Object.entries(matrix)) {
    assert.deepEqual(previous.names, candidate.names)
    assert.deepEqual(native.names, [])
    assert.equal(candidate.names.length, 15)
    assert.deepEqual(previous.eager, four.toSpliced(2, 0, 'quick_outline'))
    assert.deepEqual(candidate.eager, four)
    assert.ok(candidate.names.includes('quick_outline'))
    const prompts = [native, previous, candidate].map(group => promptFor(host, surfaceTasks[0], false, group, true))
    assert.equal(new Set(prompts).size, 1)
    assert.doesNotMatch(prompts[0], /agyrs|quick_outline|batch_search/)
  }
})

test('Antigravity test installs are removed after errors and never replace an existing plugin', async t => {
  const profile = mkdtempSync(join(tmpdir(), 'agyrs-plugin-test-'))
  t.after(() => rmSync(profile, { recursive: true, force: true, maxRetries: 5 }))
  const target = join(profile, '.gemini/config/plugins/agyrs')
  const dir = join(profile, 'stage')
  const files = {}
  for (const name of ['plugin.json', 'hooks.json', 'rules/AGENTS.md', 'skills/agyrs-code-intel/SKILL.md',
    'skills/agyrs-edit-shell/SKILL.md', 'assets/logo.svg', 'LICENSE']) {
    mkdirSync(dirname(join(dir, name)), { recursive: true })
    writeFileSync(join(dir, name), name)
    files[name] = digest(name)
  }
  mkdirSync(dirname(target), { recursive: true })
  const server = { command: 'probe', tools: { exec: { eager: true } } }
  const run = () => withAgyPlugin(profile, { dir, target, files }, server, () => {
    assert.deepEqual(JSON.parse(readFileSync(join(target, 'mcp_config.json'))), { mcpServers: { agyrs: server } })
    throw new Error('host failed')
  })
  await assert.rejects(run, /host failed/)
  assert.equal(existsSync(target), false)
  mkdirSync(target)
  writeFileSync(join(target, 'plugin.json'), 'keep')
  await assert.rejects(run, /empty local/)
  assert.equal(readFileSync(join(target, 'plugin.json'), 'utf8'), 'keep')
})

test('plugin replay accepts a real lazy call, checks the catalog and restricts external skill access', () => {
  const cwd = process.cwd()
  const target = join(tmpdir(), 'agyrs-plugin-replay')
  const skill = 'skills/agyrs-code-intel/SKILL.md'
  const task = surfaceTasks.find(t => t.id === 'windows_bom')
  const source = Object.fromEntries(Object.entries(task.files).map(([k, v]) => [k, digest(v)]))
  const initial = { host: 'agy', task: task.id, cwd, group: 'candidate', round: 1, before: source, source,
    surface: { names: ['quick_outline'], eager: [], allowed: task.allowed }, plugins: { agy: { target, files: { [skill]: 'hash' } } } }
  const outcome = { code: 0, timedOut: false, inScope: true, editPassed: true, elapsedMs: 1 }
  const tool = (tool_name, parameters) => ({ event: 'step_update', step_update: { state: 'DONE', step_type: 'tool',
    tool_name, tool_info: { parameters } } })
  const run = (path = skill, service = 'agyrs_agyrs', eager = []) => score(initial, outcome, [
    { event: 'init', conversation_id: 'trial', init: { cwd, model: 'test' } },
    tool('read_file', { Path: join(target, path) }),
    tool('call_mcp_tool', { ServerName: service, ToolName: 'quick_outline', Arguments: { cwd } }),
    { event: 'result', result: { conversation_id: 'trial', status: 'SUCCESS', response: 'done' } },
  ], [{ kind: 'ipc', pid: 123 }, { kind: 'list', tools: ['quick_outline'], eager, schemaBytes: 123, instructions: 'guide' },
    { kind: 'call', tool: 'quick_outline', ok: true }], 'test')
  assert.equal(run().ok, true)
  assert.equal(run('unlisted.md').valid, false)
  assert.equal(run(skill, 'bench').valid, false)
  assert.equal(run(skill, 'agyrs_agyrs', ['quick_outline']).valid, false)
})

test('plugin replay requires one IPC registration and matching checkpoint actions on both hosts', () => {
  const cwd = process.cwd()
  const task = surfaceTasks.find(t => t.id === 'windows_bom')
  const source = Object.fromEntries(Object.entries(task.files).map(([k, v]) => [k, digest(v)]))
  const initial = { task: task.id, cwd, group: 'candidate', round: 1, before: source, source,
    surface: { names: ['checkpoint'], eager: [], allowed: task.allowed }, plugins: {} }
  const outcome = { code: 0, timedOut: false, inScope: true, editPassed: true, elapsedMs: 1 }
  const list = { kind: 'list', tools: ['checkpoint'], eager: [], schemaBytes: 123, instructions: 'guide' }
  const call = { kind: 'call', tool: 'checkpoint', action: 'list', ok: true }
  const ipc = { kind: 'ipc', pid: 23 }
  const traces = {
    codex: [{ type: 'thread.started', thread_id: 'trial' },
      { type: 'item.completed', item: { type: 'mcp_tool_call', server: 'agyrs', tool: call.tool, arguments: { action: 'list' } } },
      { type: 'turn.completed' }],
    agy: [{ event: 'init', conversation_id: 'trial', init: { cwd, model: 'test' } },
      { event: 'step_update', step_update: { state: 'DONE', step_type: 'tool', tool_name: 'call_mcp_tool',
        tool_info: { parameters: { ServerName: 'agyrs_agyrs', ToolName: call.tool, Arguments: { action: 'list' } } } } },
      { event: 'result', result: { conversation_id: 'trial', status: 'SUCCESS', response: 'done' } }],
  }
  for (const [host, events] of Object.entries(traces)) {
    const run = (...evidence) => score({ ...initial, host }, outcome, events, [list, ...evidence], 'test')
    assert.equal(run(ipc, call).ok, true)
    assert.equal(run(call).valid, false)
    assert.equal(run(ipc, ipc, call).valid, false)
    assert.equal(run({ ...ipc, pid: 0 }, call).valid, false)
    assert.equal(run(ipc, { ...call, action: 'mark' }).valid, false)
  }
})

test('the trial reports a missing IPC marker and only accepts its own registration', async t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-trial-ipc-'))
  t.after(() => rmSync(state, { recursive: true, force: true }))
  mkdirSync(join(state, 'ipc'))
  writeFileSync(join(state, 'ipc/session-77.json'), 'contents are private')
  await assert.rejects(waitForTrialIpc(state, 78, 0), /Missing trial IPC registration for process 78/)
  await waitForTrialIpc(state, 77, 0)
})

test('hook receipts are scoped to the benchmark workspace and IPC server', t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-plugin-hook-'))
  t.after(() => rmSync(state, { recursive: true, force: true, maxRetries: 5 }))
  const cwd = join(state, 'repo')
  const write = (file, data) => {
    const path = join(state, 'plugin-data', file)
    mkdirSync(dirname(path), { recursive: true })
    writeFileSync(path, JSON.stringify(data))
  }
  write('hook-state/announce-1.json', { ws_roots: [cwd], servers: [{ pid: 77, bound: true }] })
  write('checkpoints/one/two/t001.json', { source: 'hook', root: cwd })
  write('checkpoints/one/two/t002.json', { source: 'mcp', root: cwd })
  const evidence = [{ kind: 'ipc', pid: 77 }]
  assert.deepEqual(pluginActivity(state, cwd, evidence), { bound: true, hookEdits: 1 })
  assert.deepEqual(pluginActivity(state, state, evidence), { bound: false, hookEdits: 0 })
  assert.deepEqual(pluginActivity(state, cwd, [{ kind: 'ipc', pid: 78 }]), { bound: false, hookEdits: 1 })
})

test('offline plugin replay rejects a different Codex server or any native registration', t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-plugin-registration-'))
  t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 5 }))
  const save = (name, data) => writeFileSync(join(dir, name + '.json'), JSON.stringify(data))
  const task = surfaceTasks.find(t => t.id === 'windows_bom')
  const state = 'codex-0'
  mkdirSync(join(dir, state))
  save('inputs', { changed: [] })
  save(state + '/outcome', {})
  writeFileSync(join(dir, state, 'events.jsonl'), '')
  const binary = { exe: join(dir, 'agyrs.exe'), sha256: digest('exe') }
  for (const group of ['candidate', 'native']) {
    const pair = { group, task: task.id, round: 1 }
    const surface = { names: group === 'native' ? [] : ['exec'], eager: [] }
    save('plan', { ...binary, models: { codex: 'test' }, order: [pair], rounds: 1, plugins: {},
      surface: { codex: { [group]: surface } }, sources: {} })
    save(state + '/initial', { ...binary, ...pair, cwd: dir, host: 'codex',
      promptHash: digest(promptFor('codex', task, true, surface, true)),
      pluginServer: { command: 'unexpected', args: [] } })
    assert.throws(() => report(dir), group === 'native' ? /Unexpected native plugin/ : /Mismatched Codex registration/)
  }
})
