import assert from 'node:assert/strict'
import { homedir } from 'node:os'
import { join, resolve } from 'node:path'
import test from 'node:test'
import { verifyHostEvents } from '../scripts/verify-antigravity.mjs'

const workspace = resolve('workspace-源码')
const sliceDefinition = join(homedir(), '.gemini', 'antigravity-cli', 'mcp', 'agyrs_agyrs', 'read_slices.json')
const expected = {
  batch_search: { inputs: { queries: [{ type: 'text', pattern: '入口' }] }, output: 'file.rs\n  1: 入口' },
  read_slices: { inputs: { slices: [{ path: 'file.rs', symbol: 'main' }] }, output: '1:fn main() {}' },
}
const args = name => ({ cwd: workspace, ...expected[name].inputs })
const event = (tool_name, parameters, output) => ({
  event: 'step_update', step_update: {
    step_type: 'tool', state: 'DONE', tool_name, tool_info: { parameters, output },
  },
})
function successfulEvents() {
  return [
    event('mcp_agyrs_agyrs_batch_search', args('batch_search'), expected.batch_search.output),
    event('read_file', { Path: sliceDefinition }, 'lazy schema'),
    event('call_mcp_tool', {
      ServerName: 'agyrs_agyrs', ToolName: 'read_slices', Arguments: args('read_slices'),
    }, expected.read_slices.output),
    { event: 'result', result: { status: 'SUCCESS', response: '已完成' } },
  ]
}

test('verifies the eager and lazy tool outputs regardless of the final answer language', () => {
  verifyHostEvents(successfulEvents(), workspace, expected)
})

test('rejects a SUCCESS result carrying denied_actions, or a failed tool without that marker', () => {
  const events = successfulEvents()
  events.at(-1).result.denied_actions = [{ display_name: 'McpAgyrsAgyrsBatchSearch' }]
  assert.throws(() => verifyHostEvents(events, workspace, expected), /denied_actions/)
  delete events.at(-1).result.denied_actions
  events[0].step_update.state = 'ERROR'
  assert.throws(() => verifyHostEvents(events, workspace, expected), /Host tool failed/)
})

test('even successful required calls cannot hide an extra write, foreign server, or unrelated file read', () => {
  const extra = [
    event('write_file', { Path: join(workspace, 'file.rs') }, 'OK'),
    event('call_mcp_tool', { ServerName: 'other', ToolName: 'read_slices' }, 'OK'),
    event('read_file', { Path: join(workspace, 'read_slices.json') }, 'OK'),
  ]
  for (const step of extra) {
    const events = successfulEvents()
    events.splice(events.length - 1, 0, step)
    assert.throws(() => verifyHostEvents(events, workspace, expected), /Unexpected/)
  }
})

test('a paraphrase cannot mask a missing call, changed query, or partial reply', () => {
  const events = successfulEvents()
  const withoutSlice = events.filter(e => e.step_update?.tool_name !== 'call_mcp_tool')
  assert.throws(() => verifyHostEvents(withoutSlice, workspace, expected), /Missing completed/)
  const info = events[0].step_update.tool_info
  info.parameters = { ...info.parameters, queries: [] }
  assert.throws(() => verifyHostEvents(events, workspace, expected), /arguments/)
  info.parameters = args('batch_search')
  info.output = info.output.slice(0, -1)
  assert.throws(() => verifyHostEvents(events, workspace, expected), /output differs/)
})
