import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { NativeStdioMcpClient, toolText } from '../shell-blackbox/client.mjs'
import { invocation, promptFor, registration } from './hosts.mjs'
import { groups, repoGroups, surfaces } from './surface.mjs'
import { surfaceTasks } from './surface-tasks.mjs'

const exe = resolve(process.env.AGYRS_UNIFIED_BIN || fileURLToPath(new URL('../../target/release/agyrs.exe', import.meta.url)))
const matrix = surfaces(exe)

test('Antigravity isolates the added fourth tool and only grants benchmark approvals for registered tools', t => {
  const root = mkdtempSync(join(tmpdir(), 'agyrs-grants-'))
  t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 5 }))
  for (const [host, arms] of Object.entries(surfaces(exe, repoGroups))) {
    assert.deepEqual(arms.trio.names, ['batch_search', 'apply_edits', 'read_slices'])
    assert.deepEqual(arms.analysis.names, [...arms.trio.names, 'analyze'])
    assert.deepEqual(arms.core.names, ['exec', ...arms.trio.names])
    for (const [group, surface] of Object.entries(arms)) {
      const cwd = join(root, host + '-' + group)
      mkdirSync(cwd)
      const { args } = invocation({ cwd, state: root, host, group, surface, exe, task: surfaceTasks[0] })
      assert.ok(args.includes('--sandbox'))
      assert.ok(args.every(arg => !arg.includes('--dangerously-')))
      assert.equal(args[args.indexOf('--mode') + 1], 'auto')
      assert.deepEqual(JSON.parse(args[args.indexOf('--settings') + 1]).permissions.allow,
        surface.names.map(name => 'mcp(bench/' + name + ')'))
    }
  }
})

for (const host of Object.keys(matrix)) {
  test(host + ' surface trials use unguided prompts, filtered catalogs and a real local shell', async t => {
    const root = mkdtempSync(join(tmpdir(), 'agyrs-surface-'))
    t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 5 }))
    const cwd = join(root, 'repo')
    mkdirSync(cwd)
    writeFileSync(join(cwd, 'message.txt'), 'initial')
    const outside = join(root, 'outside.txt')
    writeFileSync(outside, 'keep')
    for (const task of surfaceTasks) {
      const prompts = groups.map(group => promptFor(host, task, false, matrix[host][group]))
      assert.equal(new Set(prompts).size, 1)
      assert.doesNotMatch(prompts[0], /禁止执行终端|bench MCP/)
    }
    assert.deepEqual(matrix[host].native.names, [])
    const extended = surfaces(exe, repoGroups)
    for (const group of [...groups.slice(1), 'trio', 'analysis']) {
      const surface = matrix[host][group] ?? extended[host][group]
      const state = join(root, group)
      const config = registration({ host, cwd, state, exe, group, surface, agyEager: surface.eager })
      const client = new NativeStdioMcpClient({ name: host, version: '1' }, { timeoutMs: 30000 })
      try {
        await client.connect({ ...config.mcpServers.bench, cwd, env: process.env })
        const { tools } = await client.listTools()
        assert.deepEqual(tools.map(t => t.name).sort(), [...surface.names].sort())
        assert.ok(client.getInstructions()?.trim())
        const fields = tools.find(tool => tool.name === 'apply_edits')?.inputSchema.properties
        if (fields) {
          assert.ok(fields.strict_rev)
          for (const field of ['preverify', 'candidate_id', 'verify', 'rollback_on_verify_fail']) {
            assert.equal(Object.hasOwn(fields, field), surface.names.includes('exec'), group + '/' + field)
          }
        }
        const call = (name, args) => client.callTool({ name, arguments: { cwd, ...args } })
        const result = await call('exec', { command: 'cat message.txt' })
        if (!surface.names.includes('exec')) {
          assert.match(toolText(result), /Tool unavailable/)
          continue
        }
        assert.equal(JSON.parse(result.content[0].text).exit_code, 0)
        const edit = path => call('apply_edits', { edits: [{ path, target: 'initial', replacement: 'edited' }] })
        if (group === 'core') {
          assert.match(toolText(await edit(outside)), /inside the benchmark workspace/)
          assert.equal(readFileSync(outside, 'utf8'), 'keep')
          assert.ok(!(await edit('message.txt')).isError)
          assert.equal(readFileSync(join(cwd, 'message.txt'), 'utf8'), 'edited')
        } else if (group !== 'full') {
          assert.match(toolText(await edit('message.txt')), /Tool unavailable/)
        }
      } finally {
        await client.close()
      }
    }
  })
}
