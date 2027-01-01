import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { FULL_TOOLS_ARG, call, callWithId, connect, executable, options, shell, text } from './support.mjs'

const compact = {
  AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  AGYRS_SHELL_COMPACT_DEFAULT: '1',
  AGYRS_MAX_INLINE_BYTES: '4096',
}

test('PowerShell tables preserve Unicode and following text over MCP', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const run = await shellWithinLimit(client, 'exec', {
    cwd: dir, shell: 'pwsh',
    command: "[PSCustomObject]@{ Label = '中文·×' } | Select-Object Label; Write-Output done",
  }, 9800)
  assert.equal(run.exit_code, 0)
  assert.match(run.stdout, /^\s*Label\s+-+\s+中文·×\s+done\s*$/)
})

test('automatic build previews preserve logs, summaries, and replay', options, async t => {
  const { client, dir, state } = await connect(t, FULL_TOOLS_ARG)
  // A local module is a deterministic runner fixture. No third-party pytest installation is required.
  const log = '================ test session starts ================\n'
    + 'tests/example.py::test_data PASSED  \n'.repeat(80)
    + '================ 80 passed, 2 skipped in 0.05s ================\n\n'
  writeFileSync(join(dir, 'log.txt'), log)
  writeFileSync(join(dir, 'pytest.py'), "import sys\nsys.stdout.buffer.write(open('log.txt', 'rb').read())\n")
  const command = 'python -m pytest'
  const runCli = (...flags) => {
    const result = spawnSync(executable, ['exec', '--command', command, ...flags], {
      cwd: dir, env: buildIsolatedEnv(state), encoding: 'utf8', windowsHide: true, timeout: 15000,
    })
    assert.equal(result.status, 0, result.stderr)
    return JSON.parse(result.stdout)
  }
  const raw = runCli()
  assert.equal(raw.stdout, log)
  assert.equal(raw.verify_summary, undefined)
  const auto = runCli('--verify-compact-auto', '--log-dir', join(dir, 'raw logs'))
  assert.match(auto.verify_summary, /80 passed.*2 skipped/)
  assert.equal(readFileSync(auto.output_files.stdout, 'utf8'), log)
  const check = await shell(client, 'exec', { cwd: dir, command })
  assert.equal(check.exit_code, 0)
  assert.match(check.verify_summary, /80 passed/)
  assert.match(check.verify_summary, /2 skipped/)
  assert.ok(check.log_id)
  const replay = await shell(client, 'log_read', { log_id: check.log_id, stream: 'stdout', offset_bytes: 0 })
  assert.equal(replay.stdout, log)
  const full = await shell(client, 'exec', { cwd: dir, command, options: { verify_compact: 'off' } })
  assert.equal(full.stdout, log)
  assert.equal(full.verify_summary, undefined)
  const machine = Array.from({ length: 100 }, (_, i) => JSON.stringify({ i, message: '80 passed in 0.1s' })).join('\n')
  writeFileSync(join(dir, 'log.txt'), machine)
  const data = await shell(client, 'exec', { cwd: dir, command })
  // The final MCP wire budget may require the initial preview to be shorter than the raw log.
  // Replay every page through the advertised hint and verify the original bytes are recoverable.
  assert.ok(data.log_id && data.read_hint)
  let page = await shell(client, 'log_read', {
    log_id: data.log_id,
    stream: 'stdout',
    offset_bytes: 0,
  })
  let rebuilt = ''
  for (let index = 0; page && index < 100; index++) {
    rebuilt += page.stdout || ''
    if (!page.cursor) break
    page = await shell(client, page.cursor.tool, page.cursor.arguments)
  }
  assert.equal(rebuilt, machine)
  assert.equal(data.verify_summary, undefined)
})

test('batch output priorities preserve failures, log handles and the actual wire cap', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const commands = [
    { command: "printf '%09000d' 0" },
    { command: "printf '%09000d' 0" },
    { command: 'echo ERROR_ROOT >&2; exit 3' },
  ]
  const result = await call(client, 'exec_batch', { cwd: dir, commands })
  assert.ok(Buffer.byteLength(text(result)) <= 4096)
  const body = JSON.parse(text(result))
  assert.equal(body.ok, false)
  const [priority, second, failure] = body.results
  const size = item => Buffer.byteLength((item.stdout || '') + (item.stdout_tail || ''))
  assert.ok(size(priority) > 0 && size(priority) >= size(second))
  assert.ok(priority.log_id && second.log_id)
  assert.match(failure.stderr || failure.stderr_tail, /ERROR_ROOT/)
  assert.equal(failure.exit_code, 3)
})

async function compactBatch(client, args, limit = 4096) {
  const id = client.nextId
  const result = await call(client, 'exec_batch', args)
  const body = text(result)
  assert.ok(Buffer.byteLength(body) <= limit)
  const bytes = Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result }))
  assert.ok(bytes <= limit, 'exec_batch used ' + bytes + ' bytes on the wire, limit ' + limit)
  return JSON.parse(body)
}

test('compact successful batches trim each selected preview in its own direction', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const raw = 'FIRST\n' + 'entry\n'.repeat(900) + 'LAST\n'
  writeFileSync(join(dir, 'records.txt'), raw)
  const command = 'cat records.txt'
  const commands = [
    { command, options: { tail_bytes: 4000 } },
    { command, options: { filter_regex: '.' } },
  ]
  const { ok, results: [tail, head] } = await compactBatch(client, { cwd: dir, commands })
  assert.equal(ok, true)
  assert.ok(tail.stdout && raw.endsWith(tail.stdout), 'the tail must include LAST')
  assert.ok(head.stdout && raw.startsWith(head.stdout), 'the filtered head must include FIRST')
})

test('compact successful batches preserve ordinary head, tail and read offsets beside an explicit tail', options, async t => {
  for (const [budget, size, copies, fill] of [
    [1024, 590, 1, 'x'], [1024, 590, 1, '"'],
    [4096, 1480, 4, 'x'], [4096, 1480, 4, '"'],
  ]) {
    await t.test(budget + ' bytes with ' + fill, async t => {
      const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: String(budget) }
      const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
      writeFileSync(join(dir, 'records.txt'), 'record\n'.repeat(1200) + 'FINAL_MARKER\n')
      writeFileSync(join(dir, 'ordinary.txt'), 'START\n' + fill.repeat(size) + '\nEND\n')
      const commands = [
        { command: 'cat records.txt', options: { tail_lines: 1 } },
        ...Array.from({ length: copies }, () => ({ command: 'cat ordinary.txt' })),
      ]
      const { results: [selected, ...ordinary] } = await compactBatch(client, { cwd: dir, commands }, budget)
      assert.equal(selected.stdout, 'FINAL_MARKER\n')
      assert.equal(ordinary.length, copies)
      for (const row of ordinary) {
        assert.match(row.stdout, /^START\n/)
        assert.match(row.stdout_tail, /\nEND\n$/)
        assert.match(row.read_hint, /^log_read /)
        const hint = JSON.parse(row.read_hint.slice('log_read '.length))
        assert.equal(hint.log_id, row.log_id)
        assert.equal(hint.offset_bytes, Buffer.byteLength(row.stdout))
      }
    })
  }
})

test('compact mixed batches retain short successes beside selected tails at 1 KiB', options, async t => {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const raw = 'record '.repeat(1300) + '\nFINAL_MARKER\n'
  writeFileSync(join(dir, 'records.txt'), raw)
  const selected = { command: 'cat records.txt', options: { tail_lines: 35 } }
  const short = { command: 'echo f99109ef' }
  const failure = { command: 'cat records.txt >&2; exit 3', options: { tail_lines: 35 } }
  const shortFailure = { command: 'echo ERROR >&2; exit 3' }
  for (const commands of [
    [short, selected, failure],
    [short, short, selected, failure],
    [short, short, selected, shortFailure],
    Array(4).fill(selected),
  ]) {
    const { results } = await compactBatch(client, { cwd: dir, commands }, 1024)
    assert.equal(results.length, commands.length)
    for (const [i, item] of commands.entries()) {
      const row = results[i]
      if (item === short) assert.equal(row.stdout, 'f99109ef\n')
      else if (item === shortFailure) assert.equal(row.stderr, 'ERROR\n')
      else {
        const tail = item === failure ? row.stderr : row.stdout
        assert.match(tail, /FINAL_MARKER\n$/)
        assert.ok(raw.endsWith(tail))
      }
    }
  }
})

test('compact mixed batches keep explicitly selected tails on success and failure', options, async t => {
  const raw = Array.from({ length: 82 }, (_, i) => i + ' "' + '行🍀'.repeat(16) + '"\n').join('') + 'FINAL_MARKER\n'
  for (const limit of [1024, 4096]) {
    await t.test(limit + ' bytes', t => checkMixedTails(t, limit, raw))
  }
  await t.test('1024 bytes with dense JSON escapes', t => checkMixedTails(t, 1024, '"'.repeat(4000) + '\nFINAL_MARKER\n'))
})

async function checkMixedTails(t, limit, raw) {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: String(limit) }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  writeFileSync(join(dir, 'records.txt'), raw)
  const checkTail = async (row, stream, expected) => {
    assert.ok(row.truncated && row.log_id)
    const kept = row[stream]
    assert.ok(kept && kept.length < expected.length)
    assert.match(kept, /FINAL_MARKER\n$/)
    assert.ok(expected.endsWith(kept))
    assert.equal(row[stream + '_tail'], undefined)
    const offset = stream === 'stdout' ? 'offset_bytes' : 'stderr_offset_bytes'
    let page = await shell(client, 'log_read', { log_id: row.log_id, stream, [offset]: 0 })
    let replay = page[stream]
    while (!page.complete) {
      page = await shell(client, 'log_read', page.cursor.arguments)
      replay += page[stream]
    }
    assert.equal(replay, raw)
  }
  const success = 'cat records.txt'
  const failure = 'cat records.txt >&2; exit 3'
  await t.test('omitting a long success keeps its receipt and the selected failure tail', async () => {
    const { results: [hidden, diagnostic] } = await compactBatch(client, {
      cwd: dir, omit_passing_output: true, options: { tail_bytes: 4000 },
      commands: [{ command: success }, { command: failure }],
    }, limit)
    assert.equal(hidden.output_omitted, true)
    assert.equal(hidden.stdout, undefined)
    assert.ok(hidden.log_id)
    await checkTail(diagnostic, 'stderr', raw)
  })
  for (const selection of [{ tail_bytes: 4000 }, { tail_lines: 35 }]) {
    const single = await shell(client, 'exec', { cwd: dir, command: success, options: selection })
    const failed = await shell(client, 'exec', { cwd: dir, command: failure, options: selection })
    assert.match(single.stdout, /FINAL_MARKER\n$/)
    assert.match(failed.stderr, /FINAL_MARKER\n$/)
    // Exercise both command-local selection and inheritance alongside an item override.
    const defaults = selection.tail_lines ? selection : undefined
    const itemOptions = defaults ? { strip_ansi: false } : selection
    for (const reverse of [false, true]) {
        await t.test(JSON.stringify({ reverse }), async () => {
          const commands = [
            { command: success, options: itemOptions },
            { command: failure, options: itemOptions },
          ]
          if (reverse) commands.reverse()
          const { results } = await compactBatch(client, { cwd: dir, options: defaults, commands }, limit)
          if (reverse) results.reverse()
          assert.deepEqual(results.map(row => row.exit_code), [0, 3])
          await checkTail(results[0], 'stdout', single.stdout)
          await checkTail(results[1], 'stderr', failed.stderr)
        })
    }
  }
}

test('tiny batch pages preserve every status, diagnostic and log without running a command twice', options, async t => {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const other = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const commands = Array.from({ length: 16 }, (_, i) => ({
    command: 'printf x >> count-' + i + '; printf "%05000d" 0; echo "ERROR_ROOT_' + i + '" >&2; exit 3',
  }))
  const get = async args => {
    const result = await call(client, 'exec_batch', args)
    assert.ok(!result.isError, text(result))
    assert.ok(Buffer.byteLength(text(result)) <= 1024)
    return JSON.parse(text(result))
  }
  let page = await get({ cwd: dir, commands })
  assert.equal(page.complete, false)
  assert.equal(page.cursor.tool, 'exec_batch')
  const originalCursor = page.cursor.arguments
  for (const length of [700, 871]) {
    const crowded = await callWithId(client, 'b'.repeat(length), 'exec_batch', originalCursor, 1024)
    assert.equal(crowded.result.isError, true)
    assert.match(text(crowded.result), /same result_cursor.*shorter/)
  }
  for (const [connection, args] of [
    [other.client, originalCursor],
    [client, { ...originalCursor, resume_id: 'never-execute' }],
    [client, { ...originalCursor, commands }],
    [client, { ...originalCursor, options: { max_output_bytes: 20 } }],
    [client, { result_cursor: '' }],
  ]) {
    const rejected = await call(connection, 'exec_batch', args)
    assert.equal(rejected.isError, true, text(rejected))
  }
  const rows = new Map()
  for (;;) {
    assert.equal(page.total, 16)
    assert.equal(page.failed, 16)
    assert.equal(page.ok, false)
    assert.ok(page.results.length)
    for (const row of page.results) {
      assert.equal(row.exit_code, 3)
      assert.ok(!rows.has(row.index) && row.log_id)
      assert.ok(page.failure_summary.some(e => e.index === row.index && e.diagnostic.includes('ERROR_ROOT_' + row.index)))
      rows.set(row.index, row.log_id)
    }
    assert.equal(page.remaining, 16 - rows.size)
    if (page.complete) break
    assert.equal(page.cursor.tool, 'exec_batch')
    page = await get(page.cursor.arguments)
  }
  assert.equal(rows.size, 16)
  assert.deepEqual(await get(originalCursor), await get(originalCursor))
  for (const [index, log_id] of rows) {
    const raw = await shell(client, 'log_read', { log_id, stream: 'stderr', stderr_offset_bytes: 0 })
    assert.equal(raw.stderr, 'ERROR_ROOT_' + index + '\n')
    assert.equal(readFileSync(join(dir, 'count-' + index), 'utf8'), 'x')
  }
})

test('only a fully rejected batch reports an MCP tool error across its receipt pages', options, async t => {
  // In noncompact mode a two-row page near 1070 bytes must count isError too.
  for (const [blocked, limit, mode] of [[10, 1024, '1'], [16, 1024, '1'], [16, 1070, '0']]) {
    const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: String(limit), AGYRS_SHELL_COMPACT_DEFAULT: mode }
    const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
    const commands = Array.from({ length: 16 }, (_, i) => i < blocked
      ? { shell: 'python', command: "import subprocess; print('module present')" }
      : { command: 'echo ok' })
    let args = { cwd: dir, commands }
    let pages = 0
    let denials = 0
    for (;;) {
      const { result } = await callWithId(client, client.nextId++, 'exec_batch', args, limit)
      assert.equal(Boolean(result.isError), blocked === 16, text(result))
      assert.ok(Buffer.byteLength(text(result)) <= limit)
      const body = JSON.parse(text(result))
      assert.equal(body.ok, false)
      assert.equal(body.failed, blocked)
      assert.equal(body.succeeded, 16 - blocked)
      denials += body.results.filter(row => row.error_code === 'HOST_APPROVAL_REQUIRED').length
      assert.ok(++pages <= 16)
      if (body.complete) break
      args = body.cursor.arguments
    }
    assert.ok(pages > 1)
    assert.equal(denials, blocked)
  }
})

test('argument errors stay inside the reply limit and keep the reason', options, async t => {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const logged = await shell(client, 'exec', { cwd: dir, command: 'seq 1 3000' })
  // A regex error repeats the whole pattern and states the reason on its last line.
  for (const filler of ['a', '中', '"']) {
    const bad = { filter_regex: '(' + filler.repeat(3000) }
    for (const [name, args] of [
      ['exec', { cwd: dir, command: 'echo ran', options: bad }],
      ['exec_batch', { cwd: dir, commands: [{ command: 'echo ran', options: bad }] }],
      ['log_read', { log_id: logged.log_id, options: bad }],
    ]) {
      const id = client.nextId
      const result = await call(client, name, args)
      const bytes = Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result }))
      assert.ok(bytes <= 1024, name + ' used ' + bytes + ' bytes for ' + filler)
      assert.equal(result.isError, true)
      assert.equal(result.structuredContent, undefined)
      assert.match(text(result), /^MCP error -32602: Invalid arguments for tool /)
      assert.match(text(result), /log regex/)
      assert.match(text(result), /error: unclosed group$/)
    }
  }
})

for (const [host, limit] of [['generic', 9800], ['Antigravity', 10200]]) {
  test('argument errors fit the default ' + host + ' frame with string request IDs', options, async t => {
    const { client } = await connect(t, ['--read-only', '--tools', 'log_read'], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: null,
    }, host)
    for (const [id, version] of [['a'.repeat(64), '2026-07-28'], ['"'.repeat(48), '2025-11-25']]) {
      const frame = await callWithId(client, id, 'log_read', {
        log_id: 'unused', options: { filter_regex: '(' + '中'.repeat(4095) },
      }, limit, version)
      assert.equal(frame.result.isError, true)
      assert.equal(frame.result.structuredContent, undefined)
      assert.match(text(frame.result), /^MCP error -32602: Invalid arguments for tool log_read:/)
      assert.match(text(frame.result), /error: unclosed group$/)
    }
  })
}

test('long request IDs leave room for the cause or fail before launching a command', options, async t => {
  const env = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), env)
  const readOnly = await connect(t, ['--read-only', '--tools', 'log_read'], tmpdir(), env)
  const disabled = await callWithId(readOnly.client, 'd'.repeat(871), 'agyrs_agyrs_exec_batch', {}, 1024)
  assert.equal(disabled.result.isError, true)
  assert.match(text(disabled.result), /not found/)
  for (const [length, version] of [[850, '2025-11-25'], [871, '2026-07-28']]) {
    const retired = await callWithId(client, 'r'.repeat(length), 'job_write', {}, 1024, version)
    assert.equal(retired.result.isError, true)
    assert.match(text(retired.result), /retired.*exec.*stdin|retired.*stdin.*exec/)
  }
  const command = 'echo ran > ran.txt'
  const args = { cwd: dir, command }
  const commands = { cwd: dir, commands: [{ command }] }
  for (const [name, input] of [['log_read', { log_id: 'unused' }], ['exec', args], ['exec_batch', commands]]) {
    const invalid = await callWithId(client, 'a'.repeat(865), name, {
      ...input, options: { filter_regex: '(' + 'x'.repeat(3000) },
    }, 1024)
    assert.equal(invalid.result.isError, true)
    assert.match(text(invalid.result), /error: unclosed group$/)
  }
  for (const [name, input] of [['exec', args], ['exec_batch', commands], ['job_start', args]]) {
    const refused = await callWithId(client, 'a'.repeat(640), name, input, 1024)
    assert.equal(refused.result.isError, true)
    assert.match(text(refused.result), /shorter JSON-RPC request ID/)
    assert.equal(existsSync(join(dir, 'ran.txt')), false)
  }
  for (const length of [890, 1024]) {
    const id = 'a'.repeat(length)
    const frame = await callWithId(client, id, 'exec', args, 1024)
    assert.equal(frame.id, length === 890 ? id : null)
    assert.equal(frame.error.code, -32600)
    assert.match(frame.error.message, /shorter JSON-RPC request ID/)
    assert.equal(existsSync(join(dir, 'ran.txt')), false)
  }
  const batch = await callWithId(client, 'b'.repeat(128), 'exec_batch', {
    cwd: dir, commands: [{ command: 'printf "%0650d" 0' }],
  }, 1024)
  const row = JSON.parse(text(batch.result)).results[0]
  assert.equal(row.exit_code, 0)
  const raw = '0'.repeat(650)
  if (row.stdout !== raw) {
    assert.ok(row.log_id)
    await replayLog(client, { log_id: row.log_id, stream: 'stdout', offset_bytes: 0 }, 1024, { stdout: raw })
  }
  // 295 ASCII bytes plus the modern decoration leave a 768-byte receipt budget.
  const minimum = await callWithId(client, 'p'.repeat(295), 'exec_batch', {
    cwd: dir, commands: Array.from({ length: 4 }, () => ({ command: 'printf "%01200d" 0; echo FAIL >&2; exit 4' })),
  }, 1024)
  let page = JSON.parse(text(minimum.result))
  assert.equal(page.cursor.tool, 'exec_batch')
  const indexes = []
  for (;;) {
    for (const item of page.results) {
      assert.equal(item.exit_code, 4)
      assert.ok(item.log_id)
      indexes.push(item.index)
    }
    if (page.complete) break
    page = await shell(client, 'exec_batch', page.cursor.arguments)
  }
  assert.deepEqual(indexes, [0, 1, 2, 3])
})

test('timed-out exec stops the process but keeps its truncated output pageable', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const raw = Array.from({ length: 2000 }, (_, i) => 'line ' + i + '\n').join('') + 'END-BEFORE-TIMEOUT\n'
  writeFileSync(join(dir, 'slow.cjs'), 'process.stdout.write(' + JSON.stringify(raw) + ')\nsetTimeout(() => {}, 15000)')
  const run = await shell(client, 'exec', {
    cwd: dir, command: 'node slow.cjs', timeout_ms: 2000, foreground_wait_ms: 10000,
    options: { max_output_bytes: 1024 },
  })
  assert.equal(run.timed_out, true)
  assert.equal(run.killed_by, 'timeout')
  assert.equal(run.still_running, false)
  assert.ok(run.truncated && run.log_id)
  assert.match(run.read_hint, /^log_read /)

  let replay = run.stdout
  let args = JSON.parse(run.read_hint.slice('log_read '.length))
  let pages = 0
  while (true) {
    assert.equal(args.log_id, run.log_id)
    assert.equal(args.offset_bytes, Buffer.byteLength(replay))
    const page = await shell(client, 'log_read', args)
    assert.ok(page.stdout)
    replay += page.stdout
    pages++
    if (page.complete) break
    assert.ok(replay.length < raw.length)
    assert.equal(page.cursor.tool, 'log_read')
    args = page.cursor.arguments
  }
  assert.ok(pages > 1)
  assert.equal(replay, raw)
})

test('foreground progress preview and read_hint replay each final frame once', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const tail = 'x'.repeat(1024)
  const raw = 'prep\rready\n' + 'stale'.repeat(220) + '\rdone\n' + tail
  writeFileSync(join(dir, 'progress.txt'), raw)
  const run = await shell(client, 'exec', {
    cwd: dir, command: 'cat progress.txt', options: { max_output_bytes: 1024 },
  })
  assert.ok(run.truncated && run.log_id && run.read_hint)
  const page = await shell(client, 'log_read', JSON.parse(run.read_hint.slice('log_read '.length)))
  assert.equal(run.stdout + page.stdout, 'ready\ndone\n' + tail)
  const source = await shell(client, 'log_read', {
    log_id: run.log_id, stream: 'stdout', offset_bytes: 0, options: { strip_ansi: false },
  })
  assert.equal(source.stdout, raw)
})

function failureLog(diagnostic) {
  return 'prepare\n'.repeat(550) + diagnostic + '\n' + 'cleanup\n'.repeat(550)
}

test('exec locates an uppercase error between previews and replays the full log', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const stderr = failureLog('ERROR: missing input')
  writeFileSync(join(dir, 'failure.log'), stderr)
  const run = await shellWithinLimit(client, 'exec', { cwd: dir, command: 'cat failure.log >&2; exit 7' }, 4096)
  assert.equal(run.exit_code, 7)
  assert.ok(run.truncated && run.log_id)
  assert.match(run.stderr_tail, /cleanup\n$/)
  assert.match(run.read_hint, /^log_read /)
  const hint = JSON.parse(run.read_hint.slice('log_read '.length))
  assert.equal(hint.log_id, run.log_id)
  assert.equal(hint.stderr_offset_bytes, Buffer.byteLength(run.stderr))
  await replayLog(client, hint, 4096, { stdout: '', stderr }, run)
  assert.match(run.omitted || '', /ERROR: missing input/)
})

test('batch prioritizes specific errors over visible and omitted failed suites', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const summary = 'test result: FAILED. 0 passed; 1 failed;'
  writeFileSync(join(dir, 'suite.log'), failureLog(summary))
  writeFileSync(join(dir, 'both.log'), failureLog(summary + '\nerror: missing key'))
  writeFileSync(join(dir, 'head.log'), summary + '\n' + failureLog('ERROR: hidden cause'))
  writeFileSync(join(dir, 'short.log'), summary + '\nerror: short cause\n')
  const { failure_summary } = await compactBatch(client, {
    cwd: dir,
    commands: [
      { command: 'cat suite.log; exit 1' },
      { command: 'cat both.log; exit 1' },
      { command: 'cat suite.log >&2; echo "Error: invalid path"; exit 1' },
      { command: 'cat head.log; exit 1' },
      { command: 'head -1 short.log >&2; cat both.log; exit 1' },
      { command: 'cat short.log; exit 1' },
    ],
  })
  assert.deepEqual(failure_summary.map(row => [row.index, row.diagnostic]), [
    [0, summary], [1, 'error: missing key'], [2, 'Error: invalid path'],
    [3, 'ERROR: hidden cause'], [4, 'error: missing key'], [5, 'error: short cause'],
  ])
})

test('mixed 1 KiB batches retain each middle error and its own replayable log', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' })
  const stderr = failureLog('error: missing key')
  const stdout = failureLog('Error: invalid path')
  writeFileSync(join(dir, 'first.log'), stderr)
  writeFileSync(join(dir, 'second.log'), stdout)
  const { results, failure_summary } = await compactBatch(client, {
    cwd: dir,
    commands: [
      { command: 'cat first.log >&2; exit 7' },
      { command: 'echo ok' },
      { command: 'cat second.log; exit 3' },
    ],
  }, 1024)
  assert.deepEqual(results.map(row => row.exit_code), [7, 0, 3])
  const [first, , second] = results
  assert.ok(first.log_id && second.log_id)
  await replayLog(client, { log_id: first.log_id, stream: 'stderr', stderr_offset_bytes: 0 }, 1024, { stdout: '', stderr })
  await replayLog(client, { log_id: second.log_id, stream: 'stdout', offset_bytes: 0 }, 1024, { stdout })
  assert.deepEqual(failure_summary.map(row => [row.index, row.diagnostic]), [
    [0, 'error: missing key'], [2, 'Error: invalid path'],
  ])
})

test('omitted source jump replays the original log at the advertised byte offset', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const head = '// 跳读🍀\n'.repeat(400)
  const middle = 'pub fn parse_config() {}\n'
  const raw = head + middle + '// tail\n'.repeat(700)
  writeFileSync(join(dir, 'source.rs'), raw)
  const response = await call(client, 'exec', { cwd: dir, command: 'cat source.rs' })
  assert.ok(Buffer.byteLength(text(response)) <= 4096)
  const preview = JSON.parse(text(response))
  assert.ok(preview.truncated && preview.log_id && preview.read_hint)
  assert.match(preview.omitted, new RegExp('L401 @' + Buffer.byteLength(head) + ' fn parse_config'))
  const page = await shell(client, 'log_read', {
    log_id: preview.log_id, stream: 'stdout', offset_bytes: Buffer.byteLength(head),
    options: { tail_bytes: Buffer.byteLength(middle) },
  })
  assert.equal(page.stdout, middle)
})

async function shellWithinLimit(client, name, args, limit) {
  const id = client.nextId
  const result = await call(client, name, args)
  const bytes = Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result }))
  assert.ok(bytes <= limit, name + ' used ' + bytes + ' bytes on the wire, limit ' + limit)
  assert.ok(!result.isError, text(result))
  const body = JSON.parse(text(result))
  if (result.structuredContent) assert.deepEqual(result.structuredContent, body)
  return body
}

const pluginConfig = new URL('../../plugin/mcp_config.template.json', import.meta.url)
for (const [host, env, limit] of [
  ['generic', { ...compact, AGYRS_MAX_INLINE_BYTES: '16384' }, 16384],
  ['Antigravity', JSON.parse(readFileSync(pluginConfig, 'utf8')).mcpServers.agyrs.env, 10200],
]) {
  test('log_read first page and cursor preserve every error on ' + host, options, async t => {
    const { client, dir } = await connect(t, [], tmpdir(), env, host)
    const error = '{"module":"company::ui::render","file":"src/components/button.rs","cause":"missing config.json","status":"failed"}'
    const raw = Array.from({ length: 200 }, (_, i) => 'ERROR ' + String(i + 1).padStart(3, '0') + ': ' + error + '\n').join('')
    writeFileSync(join(dir, 'errors.txt'), raw)
    const run = await shellWithinLimit(client, 'exec', { cwd: dir, command: 'cat errors.txt' }, limit)
    assert.equal(run.exit_code, 0)
    assert.ok(run.log_id && run.truncated)

    const read = args => shellWithinLimit(client, 'log_read', args, limit)
    const target = { log_id: run.log_id, stream: 'stdout' }
    const replay = async args => {
      let rebuilt = ''
      let pages = 0
      for (;;) {
        const page = await read(args)
        pages++
        assert.ok(page.stdout && pages <= 200)
        if (pages === 1) assert.match(page.stdout.slice(0, 10), /^ERROR 001:/)
        if (args.options?.filter_regex) assert.equal(page.match_count.stdout, page.stdout.match(/^ERROR /gm)?.length)
        rebuilt += page.stdout
        assert.equal(page.remaining, Buffer.byteLength(raw) - Buffer.byteLength(rebuilt))
        if (page.complete) break
        assert.equal(page.cursor.tool, 'log_read')
        const next = page.cursor.arguments
        assert.equal(next.log_id, run.log_id)
        assert.ok(next.offset_bytes > (args.offset_bytes ?? 0))
        assert.equal(next.offset_bytes, Buffer.byteLength(rebuilt))
        if (args.options?.filter_regex) assert.equal(next.options.filter_regex, 'ERROR')
        if (page.read_hint) assert.deepEqual(JSON.parse(page.read_hint.slice('log_read '.length)), next)
        args = next
      }
      assert.ok(pages > 1)
      assert.ok(rebuilt.endsWith('ERROR 200: ' + error + '\n'))
      assert.equal(rebuilt, raw)
    }

    const filtered = { ...target, options: { filter_regex: 'ERROR' } }
    await t.test('filtered first page', () => replay(filtered))
    await t.test('explicit filtered offset zero', () => replay({ ...filtered, offset_bytes: 0 }))
    await t.test('ordinary tail offset and replay', async () => {
      const tail = await read(target)
      assert.ok(tail.stdout && raw.endsWith(tail.stdout))
      assert.equal(tail.stdout_offset, Buffer.byteLength(raw) - Buffer.byteLength(tail.stdout))
      assert.equal(tail.cursor.tool, 'log_read')
      assert.equal(tail.cursor.arguments.offset_bytes, 0)
      await replay(tail.cursor.arguments)
    })
    await t.test('line and filtered tail previews keep the delivered offset and replay from zero', async () => {
      for (const options of [{ tail_lines: 200 }, { tail_lines: 200, filter_regex: 'ERROR' }]) {
        const tail = await read({ ...target, options })
        assert.ok(tail.stdout && raw.endsWith(tail.stdout))
        assert.equal(tail.stdout_offset, Buffer.byteLength(raw) - Buffer.byteLength(tail.stdout))
        if (options.filter_regex) assert.equal(tail.match_count.stdout, tail.stdout.match(/^ERROR /gm).length)
        assert.equal(tail.remaining, Buffer.byteLength(raw))
        assert.equal(tail.cursor.tool, 'log_read')
        assert.equal(tail.cursor.arguments.offset_bytes, 0)
        assert.ok(tail.cursor.arguments.options.tail_bytes < limit)
        await replay(tail.cursor.arguments)
      }
    })
  })
}

const noncompact = {
  AGYRS_SHELL_COMPACT_DEFAULT: '0',
  AGYRS_SHELL_STRUCTURED_CONTENT: '1',
}

async function replayLog(client, args, limit, expected, preview = {}) {
  const total = Buffer.byteLength(expected.stdout) + Buffer.byteLength(expected.stderr || '')
  let stdout = (preview.stdout || '').slice(0, args.offset_bytes ?? 0)
  let stderr = (preview.stderr || '').slice(0, args.stderr_offset_bytes ?? 0)
  for (;;) {
    const page = await shellWithinLimit(client, 'log_read', args, limit)
    assert.ok(page.stdout || page.stderr, 'log_read made no progress')
    stdout += page.stdout || ''
    stderr += page.stderr || ''
    assert.ok(expected.stdout.startsWith(stdout))
    assert.ok((expected.stderr || '').startsWith(stderr))
    assert.equal(page.remaining, total - Buffer.byteLength(stdout) - Buffer.byteLength(stderr))
    if (page.complete) {
      assert.ok(!page.cursor)
      break
    }
    assert.equal(page.cursor.tool, 'log_read')
    const next = page.cursor.arguments
    assert.equal(next.log_id, args.log_id)
    assert.notDeepEqual(next, args)
    if (page.read_hint) assert.deepEqual(JSON.parse(page.read_hint.slice('log_read '.length)), next)
    if (next.offset_bytes != null) assert.equal(next.offset_bytes, Buffer.byteLength(stdout))
    if (next.stderr_offset_bytes != null) assert.equal(next.stderr_offset_bytes, Buffer.byteLength(stderr))
    args = next
  }
  assert.equal(stdout, expected.stdout)
  assert.equal(stderr, expected.stderr || '')
}

test('noncompact 1 KiB log_read advances both streams and returns finished job output', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), { ...noncompact, AGYRS_MAX_INLINE_BYTES: '1024' })
  const invoke = (name, args) => shellWithinLimit(client, name, args, 1024)
  await t.test('follow the dual stream hint through every byte', async () => {
    const run = await invoke('exec', {
      cwd: dir, command: 'printf "%05000d" 0; printf "%05000d" 1 >&2; exit 3',
    })
    assert.equal(run.exit_code, 3)
    assert.ok(run.truncated && run.log_id)
    assert.match(run.read_hint, /^log_read /)
    const hint = JSON.parse(run.read_hint.slice('log_read '.length))
    assert.equal(hint.log_id, run.log_id)
    assert.equal(hint.stream, 'both')
    const expected = { stdout: '0'.repeat(5000), stderr: '1'.padStart(5000, '0') }
    await replayLog(client, hint, 1024, expected, run)
    for (const [paged, tail] of [['offset_bytes', 'stderr_offset_bytes'], ['stderr_offset_bytes', 'offset_bytes']]) {
      const preview = await invoke('log_read', { log_id: run.log_id, [paged]: 0 })
      const next = preview.cursor.arguments
      assert.ok(next[paged] > 0)
      assert.equal(next[tail], 0, 'replay the other stream from its beginning')
      await replayLog(client, next, 1024, expected, preview)
    }
  })

  await t.test('filtered progress output keeps visible offsets on both streams', async () => {
    const lines = Array.from({ length: 12 }, (_, i) => 'ERROR ' + String(i).padStart(3, '0') + 'z'.repeat(155) + '\n')
    writeFileSync(join(dir, 'progress.txt'), lines.map(line => 'progress\r' + line).join(''))
    const { job_id } = await invoke('job_start', { cwd: dir, command: 'cat progress.txt; cat progress.txt >&2' })
    assert.ok(job_id)
    const wait = await invoke('job_wait', { job_id, wait_ms: 5000, include_output: false })
    assert.equal(wait.exit_code, 0)
    const options = { filter_regex: 'ERROR', case_sensitive: true, context_lines: 2 }
    let args = { job_id, stream: 'both', options }
    let stdout = '', stderr = ''
    const expected = lines.join('')
    for (let n = 0; ; n++) {
      const page = await invoke('log_read', args)
      assert.ok(n < 100 && (page.stdout || page.stderr), 'cursor did not progress')
      stdout += page.stdout || ''
      stderr += page.stderr || ''
      assert.ok(expected.startsWith(stdout) && expected.startsWith(stderr), 'content skipped or duplicated')
      if (page.complete) break
      assert.equal(page.cursor.tool, 'log_read')
      assert.notDeepEqual(page.cursor.arguments, args)
      args = page.cursor.arguments
      assert.equal(args.job_id, job_id)
      assert.equal(args.options.filter_regex, options.filter_regex)
    }
    assert.equal(stdout, expected)
    assert.equal(stderr, expected)

    // A filter alone can exceed the whole frame. No generic text clip may
    // claim that the original page (or any prefix of it) was delivered.
    const oversized = await invoke('log_read', {
      job_id, options: { filter_regex: 'ERROR|' + 'x'.repeat(1000) },
    })
    assert.equal(oversized.job_id, job_id)
    assert.equal(oversized.truncated, true)
    assert.equal(oversized.complete, false)
    assert.ok(!oversized.cursor && !oversized.next_offset && !oversized.next_stderr_offset)
    assert.match(oversized.hint, /log_read.*filter/)
  })

  const { job_id } = await invoke('job_start', { cwd: dir, command: 'echo hello' })
  assert.ok(job_id)
  for (const [name, args] of [
    ['job_wait', { job_id, wait_ms: 5000 }],
    ['log_read', { job_id, offset_bytes: 0 }],
    ['log_read', { job_id, offset_bytes: 0, stream: 'stdout' }],
  ]) {
    await t.test(name + ' ' + (args.stream || 'all streams'), async () => {
      const page = await invoke(name, args)
      assert.equal(page.exit_code, 0)
      assert.equal(page.stdout, 'hello\n')
      assert.equal(page.complete, true)
      assert.ok(!page.cursor && !page.truncated)
      assert.ok(!page.read_hint)
    })
  }
})

test('a wire-clipped last line replays the requested tail across the preview limit', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), { ...noncompact, AGYRS_MAX_INLINE_BYTES: '1024' })
  // The last 32 lines exceed the default 16 KiB preview before the 1 KiB wire fit.
  const lines = Array.from({ length: 35 }, (_, i) => 'X' + String(i).padStart(3, '0') + 'z'.repeat(510) + '\n')
  writeFileSync(join(dir, 'lines.txt'), lines.join(''))
  const run = await shellWithinLimit(client, 'exec', { cwd: dir, command: 'cat lines.txt' }, 1024)
  assert.ok(run.log_id)
  for (const options of [{ tail_lines: 32 }, { tail_lines: 32, filter_regex: 'X' }, { tail_lines: 9 }, { tail_lines: 1 }]) {
    const tail = await shellWithinLimit(client, 'log_read', { log_id: run.log_id, stream: 'stdout', options }, 1024)
    const expected = lines.slice(-options.tail_lines).join('')
    assert.ok(tail.stdout && lines.at(-1).endsWith(tail.stdout))
    assert.equal(tail.remaining, expected.length)
    assert.equal(tail.cursor.arguments.offset_bytes, lines.join('').length - expected.length)
    let replayed = ''
    let page = tail
    while (!page.complete) {
      assert.equal(page.cursor.tool, 'log_read')
      page = await shellWithinLimit(client, 'log_read', page.cursor.arguments, 1024)
      assert.ok(page.stdout)
      replayed += page.stdout
      assert.ok(expected.startsWith(replayed))
    }
    assert.equal(replayed, expected)
  }
})

test('a small filtered tail preview does not cap all forward replay pages', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' })
  const lines = Array.from({ length: 119 }, (_, i) => 'X' + String(i).padStart(3, '0') + 'z'.repeat(510) + '\n')
  writeFileSync(join(dir, 'lines.txt'), lines.join(''))
  const run = await shellWithinLimit(client, 'exec', { cwd: dir, command: 'cat lines.txt' }, 1024)
  assert.ok(run.log_id)
  const expected = lines.slice(-90).join('')
  const tail = await shellWithinLimit(client, 'log_read', {
    log_id: run.log_id, stream: 'stdout', options: { tail_lines: 90, filter_regex: 'X' },
  }, 1024)
  assert.equal(tail.remaining, expected.length)
  const first = await shellWithinLimit(client, 'log_read', tail.cursor.arguments, 1024)
  assert.ok(expected.startsWith(first.stdout))
  assert.ok(first.stdout.length > tail.stdout.length, 'forward reads have room for more than the preview')
  assert.equal(first.remaining, expected.length - first.stdout.length)
})

test('compact 1 KiB log_read fits short output before paging and advances both streams', options, async t => {
  for (const structured of ['0', '1']) {
    const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), {
      AGYRS_SHELL_COMPACT_DEFAULT: '1', AGYRS_SHELL_STRUCTURED_CONTENT: structured, AGYRS_MAX_INLINE_BYTES: '1024',
    })
    const invoke = (name, args) => shellWithinLimit(client, name, args, 1024)
    for (const size of [6, 500]) {
      const { job_id } = await invoke('job_start', {
        cwd: dir, command: `printf "%0${size}d" 1; printf "%0${size}d" 2 >&2`,
      })
      assert.ok(job_id)
      const wait = await invoke('job_wait', { job_id, wait_ms: 5000, include_output: false })
      assert.equal(wait.exit_code, 0)
      const args = { job_id, offset_bytes: 0, stderr_offset_bytes: 0 }
      const first = await invoke('log_read', args)
      if (size === 6) assert.equal(first.complete, true, JSON.stringify(first))
      else assert.ok(first.stdout.length > 1 && first.stderr.length > 1, JSON.stringify(first))
      await replayLog(client, args, 1024, { stdout: '1'.padStart(size, '0'), stderr: '2'.padStart(size, '0') })
    }
  }
})

test('settled log has no stale continuation after dropping the structured duplicate', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), { ...noncompact, AGYRS_MAX_INLINE_BYTES: '1800' })
  const invoke = (name, args) => shellWithinLimit(client, name, args, 1800)
  const { job_id } = await invoke('job_start', { cwd: dir, command: 'printf "%0160d" 1' })
  const wait = await invoke('job_wait', { job_id, wait_ms: 5000, include_output: false })
  assert.equal(wait.exit_code, 0)
  const page = await invoke('log_read', { job_id, offset_bytes: 0 })
  assert.equal(page.stdout, '1'.padStart(160, '0'))
  assert.equal(page.complete, true)
  assert.ok(!page.cursor && !page.read_hint)
})

test('noncompact exec_batch preserves every output or a recoverable log', options, async t => {
  for (const [limit, count, width] of [[9800, 16, 320], [1024, 3, 8]]) {
    await t.test(count + ' items within ' + limit + ' bytes', async t => {
      const extra = { ...noncompact, AGYRS_MAX_INLINE_BYTES: String(limit) }
      const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
      const outputs = Array.from({ length: count }, (_, i) => ('sample-' + i).padEnd(width, 'X'))
      const commands = outputs.map((value, i) => ({ command: 'printf x >> count-' + i + '; echo ' + value }))
      const seen = new Set()
      let args = { cwd: dir, commands }
      for (;;) {
        const page = await shellWithinLimit(client, 'exec_batch', args, limit)
        assert.equal(page.succeeded, count)
        assert.ok(page.results?.length)
        for (const row of page.results) {
          assert.ok(!seen.has(row.index) && outputs[row.index])
          seen.add(row.index)
          assert.equal(row.exit_code, 0)
          const stdout = outputs[row.index] + '\n'
          if (row.stdout === stdout) continue
          assert.ok(row.truncated || row.output_omitted, 'unmarked output loss at index ' + row.index)
          assert.ok(row.log_id, 'missing retained log at index ' + row.index)
          await replayLog(client, { log_id: row.log_id, stream: 'stdout', offset_bytes: 0 }, limit, { stdout })
        }
        if (!page.cursor) break
        assert.equal(page.cursor.tool, 'exec_batch')
        assert.equal(page.remaining, count - seen.size)
        args = page.cursor.arguments
        assert.ok(args.result_cursor)
      }
      assert.equal(seen.size, count)
      for (const i of seen) assert.equal(readFileSync(join(dir, 'count-' + i), 'utf8'), 'x')
    })
  }
})

test('compact non-tail batches stay within wire budget under escaping, reservations, and paging', options, async t => {
  for (const [label, limit, build] of [
    ['1024 plain ASCII', 1024, dir => {
      writeFileSync(join(dir, 'plain.txt'), 'START\n' + 'x'.repeat(590) + '\nEND\n')
      return { commands: [{ command: 'cat plain.txt' }, { command: 'cat plain.txt' }] }
    }],
    ['1024 escaped quotes', 1024, dir => {
      writeFileSync(join(dir, 'q.txt'), 'START\n' + '"'.repeat(590) + '\nEND\n')
      return { commands: [{ command: 'cat q.txt' }, { command: 'cat q.txt' }] }
    }],
    ['1024 escaped quotes', 1024, dir => {
      writeFileSync(join(dir, 'q.txt'), 'START\n' + '"'.repeat(590) + '\nEND\n')
      return { commands: [{ command: 'cat q.txt' }] }
    }],
    ['4096 escaped quotes x4', 4096, dir => {
      writeFileSync(join(dir, 'q.txt'), 'START\n' + '"'.repeat(1480) + '\nEND\n')
      return { commands: Array.from({ length: 4 }, () => ({ command: 'cat q.txt' })) }
    }],
    ['4096 omit_passing_output', 4096, dir => {
      writeFileSync(join(dir, 'big.txt'), 'record '.repeat(3000) + '\nEND\n')
      return {
        omit_passing_output: true,
        commands: [
          { command: 'cat big.txt' },
          { command: 'cat big.txt >&2; exit 3' },
        ],
      }
    }],
  ]) {
    await t.test(label, async t => {
      const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: String(limit) }
      const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
      const args = build(dir)
      const body = await compactBatch(client, { cwd: dir, ...args }, limit)
      assert.equal(body.results.length, args.commands.length)
    })
  }
})
