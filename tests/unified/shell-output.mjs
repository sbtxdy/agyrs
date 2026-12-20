import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { FULL_TOOLS_ARG, call, connect, executable, options, shell, text } from './support.mjs'

const compact = {
  AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  AGYRS_SHELL_COMPACT_DEFAULT: '1',
  AGYRS_MAX_INLINE_BYTES: '4096',
}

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
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  for (const blocked of [10, 16]) {
    const commands = Array.from({ length: 16 }, (_, i) => i < blocked
      ? { shell: 'python', command: "import subprocess; print('module present')" }
      : { command: 'echo ok' })
    let args = { cwd: dir, commands }
    let pages = 0
    let denials = 0
    for (;;) {
      const result = await call(client, 'exec_batch', args)
      assert.equal(Boolean(result.isError), blocked === 16, text(result))
      assert.ok(Buffer.byteLength(text(result)) <= 1024)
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
