import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { toolText } from '../shell-blackbox/client.mjs'
import { call, connect, executable, options, shell } from './support.mjs'

test('atomic edits preserve both files on conflict and failed verification', options, async t => {
  const { client, dir } = await connect(t)
  const original = Buffer.from('\uFEFF名称=旧\r\n', 'utf16le')
  const other = join(dir, 'other.txt')
  writeFileSync(other, original)
  const edits = [
    { path: 'subject.txt', target: 'original', replacement: 'edited' },
    { path: 'other.txt', target: '名称=旧', replacement: '名称=新' },
  ]
  const contents = () => [readFileSync(join(dir, 'subject.txt'), 'utf8'), readFileSync(other)]
  const before = contents()
  const conflict = await call(client, 'apply_edits', {
    cwd: dir, edits: [edits[0], { ...edits[1], target: 'missing' }],
  })
  assert.equal(conflict.isError, true, toolText(conflict))
  assert.match(toolText(conflict), /missing|not found/i)
  assert.deepEqual(contents(), before)

  // Verify that the command actually observed both writes before failing.
  writeFileSync(join(dir, 'check.cjs'), [
    "const fs = require('node:fs')",
    "const a = fs.readFileSync('subject.txt', 'utf8')",
    "const b = fs.readFileSync('other.txt', 'utf16le')",
    "fs.writeFileSync('observed.json', JSON.stringify([a, b]))",
    'process.exitCode = 1',
  ].join('\n'))
  const failed = await call(client, 'apply_edits', {
    cwd: dir, edits, verify: 'node check.cjs', rollback_on_verify_fail: true,
  })
  assert.deepEqual(JSON.parse(readFileSync(join(dir, 'observed.json'), 'utf8')), ['edited\n', '\uFEFF名称=新\r\n'])
  assert.deepEqual(contents(), before, 'rollback restores exact bytes')
  assert.equal(failed.isError, true, toolText(failed))
  assert.equal(failed.structuredContent?.verify, 'failed', toolText(failed))
  assert.equal(failed.structuredContent.rollback, 'completed')
  assert.equal(failed.structuredContent.effects, 'none')
})

test('filtered success cannot resolve a previous failing test', options, async t => {
  const { client, dir } = await connect(t)
  const run = async (name, fail) => {
    writeFileSync(join(dir, 'subject.test.mjs'), "import test from 'node:test'\n" +
      "test('" + name + "', () => { " + (fail ? "throw Error('fixture')" : '') + " })\n")
    const result = await shell(client, 'exec', {
      cwd: dir, verify_record: true,
      command: 'node --test --test-reporter=tap --test-name-pattern=selected subject.test.mjs',
    })
    assert.equal(result.exit_code, fail ? 1 : 0)
    assert.equal(result.verify_record.status, fail ? 'failed' : 'passed')
    return result.verify_record.current_id
  }
  const first = await run('selected old', true)
  const current = await run('selected replacement', false)
  const delta = await call(client, 'verify_delta', { cwd: dir, current_id: current })
  assert.equal(delta.isError, undefined, toolText(delta))
  const report = delta.structuredContent
  assert.equal(report.baseline, first, toolText(delta))
  assert.equal(report.test_count, 1)
  assert.equal(report.state, 'incomplete', 'filtered run cannot prove resolution')
  assert.equal(report.summary, null)
  const sameName = await call(client, 'verify_delta', {
    cwd: dir, baseline: first, current_id: await run('selected old', false),
  })
  assert.equal(sameName.isError, undefined, toolText(sameName))
  assert.equal(sameName.structuredContent.state, 'incomplete', 'filtered run cannot prove resolution')
  assert.equal(sameName.structuredContent.summary, null)
})

test('dedup requires the full requested range at the current revision', options, async t => {
  const { client, dir } = await connect(t)
  const path = 'source.txt'
  const read = async (start_line, end_line) => {
    const result = await call(client, 'read_slices', {
      cwd: dir, dedup: true, slices: [{ path, start_line, end_line }],
    })
    assert.equal(result.isError, undefined, toolText(result))
    return toolText(result)
  }
  writeFileSync(join(dir, path), 'one\ntwo\nthree\n')
  assert.match(await read(1, 2), /1:one\n2:two/)
  const repeat = await read(2, 2)
  assert.match(repeat, /Unchanged/, 'covered range should be deduplicated')
  assert.doesNotMatch(repeat, /2:two/)
  assert.match(await read(2, 3), /3:three/)
  writeFileSync(join(dir, path), 'one\nnew\nthree\n')
  assert.match(await read(2, 2), /2:new/)
})

test('pinned impact separates aliased production and test callers from namesakes', options, async t => {
  const { client, dir } = await connect(t)
  for (const path of ['lib.py', 'other.py']) writeFileSync(join(dir, path), 'def compute(): pass\n')
  writeFileSync(join(dir, 'client.py'), 'from lib import compute as run\nrun()\n')
  writeFileSync(join(dir, 'test_client.py'), 'from lib import compute\ndef test_run():\n    compute()\n')
  writeFileSync(join(dir, 'unrelated.py'), 'from other import compute as run\nimport lib\nrun()\n')
  const result = await call(client, 'analyze', {
    cwd: dir, action: 'task_context', symbol: 'compute', def_file: 'lib.py',
  })
  const body = toolText(result)
  assert.equal(result.isError, undefined, body)
  assert.match(body, /\blib\.py:1\b/)
  const section = title => body.split('## ' + title + '\n')[1]?.split('\n## ')[0] ?? ''
  assert.match(section('Possible callers'), /\bclient\.py:2\b/, 'production caller classification')
  assert.doesNotMatch(section('Possible callers'), /\btest_client\.py:/)
  assert.match(section('Test callers'), /\btest_client\.py:3\b/)
  assert.doesNotMatch(section('Test callers'), /\bclient\.py:/)
  assert.doesNotMatch(body, /unrelated\.py:3\b/)
})

test('disabled LSP refuses semantic writes without touching source', options, async t => {
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  const position = { cwd: dir, path: 'input.ts', line: 1, character: 16 }
  const path = join(dir, position.path)
  const source = 'export function sample() {}\n'
  writeFileSync(path, source)
  for (const [name, args] of [
    ['rename_symbol', { new_name: 'changed' }],
    ['code_actions', {}],
    ['code_actions', { action_id: '12345678' }],
  ]) {
    const result = await call(client, name, { ...position, ...args })
    assert.equal(result.isError, true, toolText(result))
    assert.match(toolText(result), /disabled via AGYRS_LSP_DISABLE/)
    assert.equal(readFileSync(path, 'utf8'), source)
  }
})

test('skipped source makes diff impact scan explicitly incomplete', options, async t => {
  const { client, dir, state } = await connect(t)
  const init = spawnSync('git', ['init'], {
    cwd: dir, env: buildIsolatedEnv(state), encoding: 'utf8', windowsHide: true,
  })
  assert.equal(init.status, 0, init.stderr)
  writeFileSync(join(dir, 'big.rs'), 'pub fn skipped() {}\n//' + 'x'.repeat(2 * 1024 * 1024))
  const result = await call(client, 'analyze', {
    cwd: dir, action: 'diff_impact', paths: ['big.rs'], with_callers: false,
  })
  assert.equal(result.isError, undefined, toolText(result))
  assert.match(toolText(result), /big\.rs/)
  const data = result.structuredContent
  assert.equal(data.complete, false)
  assert.equal(data.scan_complete, false)
  assert.ok(data.reasons.includes('skipped_files'))
})

test('retired analysis directs CLI and MCP callers to available replacements', options, async t => {
  const { client, dir, state } = await connect(t)
  const retired = await call(client, 'analyze', { cwd: dir, action: 'repo_map' })
  assert.equal(retired.isError, true, toolText(retired))
  assert.match(toolText(retired), /retired.*task_context.*dep_graph.*quick_outline/i)
  const cli = spawnSync(executable, ['analyze', '--no-ipc', '--action', 'repo_map'], {
    cwd: dir, env: buildIsolatedEnv(state), encoding: 'utf8', windowsHide: true, timeout: 10000,
  })
  assert.equal(cli.status, 2, cli.stderr)
  assert.match(cli.stderr, /retired.*task_context.*dep_graph.*outline/i, 'CLI recovery points to task_context')
  assert.doesNotMatch(cli.stderr, /quick_outline/)
})
