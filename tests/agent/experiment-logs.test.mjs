import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { pathToFileURL } from 'node:url'
import { digest } from './experiment-core.mjs'
import { collectNativeLogs, verifyNativeLogs } from './experiment-logs.mjs'

const session = '00000000-1234-4567-abcd-000000000000'
const notice = "The tool's output was truncated due to being too long. You can find the full output in a file at "
const data = 'deterministic log result'
function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'agyrs-log-replay-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const dir = join(root, '.gemini/antigravity-cli/brain', session, '.system_generated/steps/4')
  mkdirSync(dir, { recursive: true })
  const path = join(dir, 'output.txt')
  writeFileSync(path, data)
  const output = notice + pathToFileURL(path).href + '.\n'
  const events = [{ event: 'init', conversation_id: session }, { step_update: {
    conversation_id: session, tool_name: 'run_command', step_index: 4, state: 'DONE', tool_info: { output },
  } }]
  const operations = [{ name: 'run_command', stepIndex: 4, output }, { name: 'read_file', stepIndex: 5,
    parameters: { Path: path, StartLine: 7915, EndLine: 7930 }, output: '16005 lines, ' + data.length + ' bytes' }]
  return { root, events, operations, path, receipts: collectNativeLogs(events, root) }
}

test('verified native spill reads are bound to the emitted path, step and full fixture digest', t => {
  const x = fixture(t)
  assert.deepEqual(x.receipts, [{ session, step: 4, length: data.length, sha256: digest(data) }])
  const emit = x.operations[0]
  const valid = verifyNativeLogs(x.operations, session, x.root, x.receipts, digest(data))
  assert.equal(valid.get(x.operations[1]), x.path)
  assert.equal(emit.verifiedRetainedLog, true)
  writeFileSync(x.path, data + 'changed')
  assert.notDeepEqual(collectNativeLogs(x.events, x.root), x.receipts)
  x.events[1].step_update.conversation_id = 'wrong'
  assert.deepEqual(collectNativeLogs(x.events, x.root), [])
})

test('unrelated output and other sessions, steps, paths or byte ranges never prove the diagnostic', t => {
  const x = fixture(t)
  for (const mutate of [
    y => { y.receipts[0].session = 'wrong' }, y => { y.receipts[0].step = 7 },
    y => { y.receipts[0].sha256 = digest('altered') }, y => { y.receipts.push(y.receipts[0]) },
    y => { y.operations[1].parameters.Path += '.other' }, y => { y.operations[1].failed = true },
    y => { y.operations[1].output = 'metadata' }, y => { y.operations[1].stepIndex = 3 },
    y => { y.operations[1].parameters.EndLine = 7922 }, y => { y.operations[1].parameters.StartLine = 7924 },
    y => { y.operations[1].parameters.ByteOffset = 18 }, y => { y.operations[0].output = '' },
  ]) {
    const y = structuredClone(x)
    mutate(y)
    verifyNativeLogs(y.operations, session, y.root, y.receipts, digest(data))
    assert.equal(y.operations[0].verifiedRetainedLog, undefined)
  }
})
