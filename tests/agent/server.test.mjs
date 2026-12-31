import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { NativeStdioMcpClient, toolText } from '../shell-blackbox/client.mjs'
import { tasks } from './fixtures.mjs'
import { score } from './trace.mjs'

const server = fileURLToPath(new URL('server.mjs', import.meta.url))
const exe = resolve(process.env.AGYRS_UNIFIED_BIN || join(dirname(server), '../../target/release/agyrs.exe'))
const capabilities = tasks.map(task => task.capability).filter(Boolean)
const tools = ['analyze', 'batch_search', 'quick_outline', 'read_slices']
const slices = [{ path: 'policy.py', start_line: 2, end_line: 13 }]
const semantic = { action: 'semantic_refs', path: 'src/rate.ts', line: 1, character: 16 }

async function connect(t, host, group, fixtures, env = {}) {
  const root = mkdtempSync(join(tmpdir(), 'agyrs-bench-server-'))
  const cwd = join(root, 'repo')
  const state = join(root, 'state')
  const client = new NativeStdioMcpClient({ name: host, version: '1' }, { timeoutMs: 65000 })
  t.after(async () => {
    await client.close()
    rmSync(root, { recursive: true, force: true, maxRetries: 5 })
  })
  for (const id of fixtures) {
    for (const [name, text] of Object.entries(tasks.find(task => task.id === id).files)) {
      const path = join(cwd, name)
      mkdirSync(dirname(path), { recursive: true })
      writeFileSync(path, text)
    }
  }
  await client.connect({
    command: process.execPath, args: [server, exe, cwd, state, host, group], cwd,
    env: { ...process.env, ...env },
  })
  const evidence = () => readFileSync(join(state, 'evidence.jsonl'), 'utf8').trim().split('\n').map(JSON.parse)
  const call = (name, args) => client.callTool({ name, arguments: args })
  const listing = await client.listTools()
  assert.deepEqual(listing.tools.map(tool => tool.name), tools)
  const instructions = client.getInstructions()
  if (group === 'compare') assert.match(instructions, /cwd/)
  else assert.equal(instructions, undefined)
  assert.deepEqual(evidence(), [{
    kind: 'list', tools, capabilities: capabilities.filter(id => 'no-' + id !== group),
    ...(group === 'compare' && { instructions }),
  }])
  return { call, evidence, listing, state, cwd }
}

for (const host of ['generic', 'agy']) {
  test(host + ' comparison forwards native instructions and missing-action diagnostics', async t => {
    const { call, evidence } = await connect(t, host, 'compare', ['pack_context'])
    const missing = await call('analyze', {})
    assert.equal(missing.isError, true)
    assert.match(toolText(missing), /action/i)
    assert.doesNotMatch(toolText(missing), /Action unavailable/)
    assert.match(toolText(await call('analyze', { action: 'unknown' })), /Action unavailable/)
    await call('analyze', { action: 'pack_context', paths: ['src/order.ts'], from_deps: 2 })
    assert.equal(evidence().at(-1).hit, 'pack_context')
  })

  test(host + ' read-only proxy verifies exact repeated ranges and refuses other roots', async t => {
    const { call, evidence, state, cwd } = await connect(t, host, 'full', ['dedup'])
    assert.equal((await call('exec', { cwd, command: 'echo test' })).isError, true)
    assert.equal((await call('read_slices', { cwd: state, slices })).isError, true)
    await call('read_slices', { slices: [{ path: 'policy.py' }] })
    await call('read_slices', { slices, dedup: true })
    assert.equal(evidence().at(-1).hit, undefined)
    const first = await call('read_slices', { slices, cwd })
    assert.match(toolText(first), /2:def delay/)
    const repeat = await call('read_slices', { slices, dedup: true })
    assert.match(toolText(repeat), /Unchanged/)
    assert.deepEqual(evidence().slice(1).map(event => event.ok), [false, false, true, true, true, true])
    assert.deepEqual(evidence().filter(event => event.hit), [{ kind: 'call', tool: 'read_slices', ok: true, hit: 'dedup' }])
  })
}

test('JSON-encoded slices earn dedup credit through the proxy and scorer', async t => {
  const { call, evidence, cwd } = await connect(t, 'generic', 'full', ['dedup'])
  const source = { 'policy.py': createHash('sha256').update(readFileSync(join(cwd, 'policy.py'))).digest('hex') }
  const events = [{ type: 'thread.started', thread_id: 'trial' }]
  for (const dedup of [false, true]) {
    const args = { slices: JSON.stringify(slices), dedup }
    const result = await call('read_slices', args)
    assert.match(toolText(result), dedup ? /Unchanged/ : /2:def delay/)
    events.push({ type: 'item.completed', item: {
      type: 'mcp_tool_call', server: 'bench', tool: 'read_slices', arguments: args, result,
    } })
  }
  events.push({ type: 'item.completed', item: {
    type: 'agent_message', phase: 'final_answer', text: '{"changed":false,"delays":[0,3,9,27,81,120]}',
  } }, { type: 'turn.completed' })
  const row = score({ host: 'codex', group: 'full', task: 'dedup', cwd, round: 1, source, before: source },
    { code: 0, inScope: true, timedOut: false }, events, evidence())
  assert.equal(row.exposed, true)
  assert.equal(row.ok, true, row.errors.join(', '))
})

test('comparison preserves path forms and native validation errors', async t => {
  const { call } = await connect(t, 'agy', 'compare', ['pack_context'])
  for (const cwd of [null, 42, []]) {
    const result = await call('quick_outline', { cwd, paths: ['.'] })
    assert.equal(result.isError, true)
    assert.match(toolText(result), /Use the benchmark workspace as cwd/)
  }
  for (const paths of ['src/order.ts', '["src/order.ts"]']) {
    const pack = await call('analyze', { action: 'pack_context', paths, from_deps: 2 })
    assert.match(toolText(pack), /src\/config\.ts \[dep hop:2,/)
  }
  assert.match(toolText(await call('analyze', { action: null })), /missing required 'action'/)
  assert.match(toolText(await call('batch_search', { queries: {} })), /'queries' must be a non-empty array/)
  assert.match(toolText(await call('batch_search', { queries: [null] })), /queries\[0\]/)
  const missing = await call('read_slices', { slices: [{ path: 'missing/file.ts' }] })
  assert.match(toolText(missing), /file\.ts/)
  assert.doesNotMatch(toolText(missing), /ENOENT|realpath/)
})

test('Git queries enforce repository scope through the native argument validator', async t => {
  const { call } = await connect(t, 'generic', 'compare', ['dedup'])
  // Global options can redirect Git. Subcommand options like grep -C are valid.
  for (const pattern of ['git --no-pager -C .. status', '--git-dir=../other status', '--work-tree=.. status']) {
    const result = await call('batch_search', { queries: [{ type: 'git', pattern }] })
    assert.equal(result.isError, true)
    assert.match(toolText(result), /must start with a read-only subcommand/)
  }
  for (const pattern of ['diff --no-index a ../outside', 'grep --no-index text ../outside']) {
    const result = await call('batch_search', { queries: [{ type: 'git', pattern }] })
    assert.equal(result.isError, true)
    assert.match(toolText(result), /'--no-index' is not allowed in read-only git (diff|grep) query/)
  }
})

test('read-only tools reject external files and junctions even with a valid cwd', async t => {
  const { call, state, cwd } = await connect(t, 'generic', 'full', ['dedup'])
  const external = join(state, 'outside.ts')
  writeFileSync(external, 'export const value = 1')
  symlinkSync(state, join(cwd, 'link'), 'junction')
  for (const [name, args] of [
    ['read_slices', { slices: [{ path: '../state/outside.ts' }] }],
    ['quick_outline', { paths: [external] }],
    ['quick_outline', { paths: 'link/missing/file.ts' }],
    ['quick_outline', { paths: JSON.stringify([external]) }],
    ['read_slices', { slices: JSON.stringify([{ path: external }]) }],
    ['batch_search', { queries: JSON.stringify([{ type: 'text', pattern: 'value', path: external }]) }],
    ['analyze', { action: 'diagnostics', file: external }],
    ['analyze', { action: 'pack_context', paths: ' ../state/outside.ts' }],
    ['batch_search', { queries: [{ type: 'text', pattern: 'value', path: 'link/outside.ts' }] }],
    ['analyze', { action: 'task_context', symbol: 'value', def_file: external }],
  ]) {
    const result = await call(name, { ...args, cwd })
    assert.equal(result.isError, true)
    assert.match(toolText(result), /benchmark workspace/)
  }
})

for (const host of ['generic', 'agy']) {
  for (const id of capabilities) {
    test(host + ' no-' + id + ' removes discovery and blocks explicit calls', async t => {
      const { call, listing, evidence } = await connect(t, host, 'no-' + id, ['dedup'])
      assert.ok(!JSON.stringify(listing).includes(id))
      assert.match(listing.tools[1].description, /glob/)
      assert.match(listing.tools[2].description, /AST outlines/)
      assert.match(listing.tools[2].description, /Directory/)
      assert.match(listing.tools[1].description, /exclude_tests:true.*enclosing:true/)
      const fields = listing.tools[0].inputSchema.properties
      assert.match(fields.paths.description, /dep_graph \d+.*diagnostics \d+/)
      assert.match(fields.def_file.description, /symbol_refs/)
      assert.match(fields.max_results.description, /symbol_refs\/diagnostics/)
      assert.match(listing.tools[3].inputSchema.properties.since_rev.description, /preview_lines/)
      if (id === 'pack_context') assert.match(listing.tools[0].description, /task_context/)
      if (id === 'task_context') {
        assert.equal(fields.query.description, undefined)
        const { listing: full } = await connect(t, host, 'full', ['dedup'])
        if (full.tools[0].description.includes('pack_context')) {
          assert.match(listing.tools[0].description, /pack_context/)
        }
      }
      const result = id === 'dedup'
        ? await call('read_slices', { slices, dedup: true })
        : await call('analyze', { action: id })
      assert.equal(result.isError, true)
      assert.match(toolText(result), /unavailable/)
      assert.equal(evidence().at(-1).ok, false)
      assert.equal(evidence().at(-1).hit, undefined)
      assert.match(toolText(await call('read_slices', { slices })), /2:def delay/)
    })
  }
}

test('task and dependency analysis record successful actions', async t => {
  const { call, evidence } = await connect(t, 'generic', 'full', ['task_context', 'pack_context'])
  const task = await call('analyze', { action: 'task_context', symbol: 'canReserve' })
  assert.match(toolText(task), /tests\/cart\.test\.ts/)
  const pack = await call('analyze', { action: 'pack_context', paths: ['src/order.ts'], from_deps: 2 })
  assert.match(toolText(pack), /src\/config\.ts/)
  assert.deepEqual(evidence().slice(1).map(event => event.hit), ['task_context', 'pack_context'])
})

test('real TypeScript LSP resolves both calls', async t => {
  const { call, evidence } = await connect(t, 'agy', 'full', ['semantic_refs'], { AGYRS_LSP_DISABLE: '0' })
  const text = toolText(await call('analyze', semantic))
  assert.match(text, /src\/fee\.ts:2:/)
  assert.match(text, /src\/cart\.ts:2:/)
  assert.equal(evidence().at(-1).hit, 'semantic_refs')
})

test('disabled LSP never counts as a semantic hit', async t => {
  const { call, evidence } = await connect(t, 'generic', 'full', ['semantic_refs'], { AGYRS_LSP_DISABLE: '1' })
  await call('analyze', semantic)
  assert.equal(evidence().at(-1).action, 'semantic_refs')
  assert.equal(evidence().at(-1).hit, undefined)
})
