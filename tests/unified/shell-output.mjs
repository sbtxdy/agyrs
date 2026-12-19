import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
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

async function rejectedWrite(client, args, code) {
  const result = await call(client, 'job_write', args)
  assert.equal(result.isError, true, text(result))
  const body = JSON.parse(text(result))
  assert.equal(body.error_code, code)
  return body
}

test('interactive job orders exact UTF-8 bytes, preserves readiness and EOF, and is private to the connection', options, async t => {
  const { client, dir, audit } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const other = await connect(t, FULL_TOOLS_ARG)
  const marker = 'job-input-123秘密🍀'
  const records = ['one\r\n', marker + ' \r\n\r\n', 'no final newline']
  writeFileSync(join(dir, 'read.cjs'), [
    "process.stdout.write('READY\\n')",
    "process.stdin.on('data', chunk => process.stdout.write(chunk))",
    "process.stdin.on('end', () => process.stdout.write('|EOF'))",
  ].join('\n'))
  const start = await shell(client, 'job_start', {
    cwd: dir, command: 'node read.cjs', interactive: true, stdin: records[0],
    ready: { text: 'READY', wait_ms: 8000 }, timeout_ms: 20000,
  })
  assert.equal(start.wait_reason, 'matched')
  assert.equal(start.interactive, true)
  assert.equal(start.stdin_closed, false)
  const job_id = start.job_id
  const missing = await rejectedWrite(other.client, { job_id, stdin: 'NO' }, 'JOB_NOT_FOUND')
  assert.equal(missing.status_known, false)
  assert.equal(missing.bytes_written, 0)
  const sent = await shell(client, 'job_write', { job_id, stdin: records[1] })
  assert.equal(sent.bytes_written, Buffer.byteLength(records[1]))
  assert.equal(sent.stdin_closed, false)
  assert.ok(!JSON.stringify(sent).includes(marker))
  const match = await shell(client, 'job_wait', { job_id, ready: { text: marker }, wait_ms: 8000 })
  assert.equal(match.wait_reason, 'matched')
  const last = await shell(client, 'job_write', { job_id, stdin: records[2], close_stdin: true })
  assert.equal(last.bytes_written, Buffer.byteLength(records[2]))
  assert.equal(last.stdin_closed, true)
  const done = await shell(client, 'job_wait', { job_id, wait_ms: 8000 })
  assert.equal(done.exit_code, 0)
  const output = await shell(client, 'log_read', { job_id, stream: 'stdout', offset_bytes: 0 })
  assert.equal(output.stdout, 'READY\n' + records.join('') + '|EOF')
  const closed = await rejectedWrite(client, { job_id, stdin: 'NO' }, 'JOB_STDIN_CLOSED')
  assert.equal(closed.bytes_written, 0)
  await client.close()
  assert.ok(!readFileSync(audit, 'utf8').includes(marker))
})

test('concurrent MCP frames and a final EOF reach the child in receive order', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const { job_id } = await shell(client, 'job_start', {
    cwd: dir, command: 'cat', interactive: true, timeout_ms: 20000,
  })
  const lines = Array.from({ length: 48 }, (_, i) => String(i) + ':测\n')
  client.proc.stdin.cork()
  const writes = lines.map((stdin, i) => shell(client, i % 2 ? 'agyrs_agyrs_job_write' : 'job_write', { job_id, stdin }))
  const eof = shell(client, 'job_write', { job_id, close_stdin: true })
  client.proc.stdin.uncork()
  const receipts = await Promise.all([...writes, eof])
  assert.equal(receipts.at(-1).stdin_closed, true)
  for (const [index, line] of lines.entries()) assert.equal(receipts[index].bytes_written, Buffer.byteLength(line))
  const done = await shell(client, 'job_wait', { job_id, wait_ms: 8000 })
  assert.equal(done.exit_code, 0)
  const read = await shell(client, 'log_read', { job_id, stream: 'stdout', offset_bytes: 0 })
  assert.equal(read.stdout, lines.join(''))
})

test('a blocked job cannot stall a different job or let later input jump a cancelled or expired write', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const { job_id } = await startGatedReader(client, dir)
  const stdin = 'x'.repeat(256 * 1024)
  const write = shell(client, 'job_write', { job_id, stdin, timeout_ms: 15000 })
  assert.equal((await shell(client, 'job_wait', { job_id, ready: { text: 'BLOCKED' }, wait_ms: 8000 })).wait_reason, 'matched')
  const id = client.nextId
  const gap = rejectedWrite(client, { job_id, stdin: 'wrong1' }, 'EXEC_CANCELLED')
  const timeout = rejectedWrite(client, { job_id, stdin: 'wrong2', timeout_ms: 80 }, 'JOB_WRITE_TIMEOUT')
  const last = shell(client, 'job_write', { job_id, stdin: 'good', close_stdin: true, timeout_ms: 15000 })
  await client.notify('notifications/cancelled', { requestId: id })
  assert.equal((await gap).bytes_written, 0)
  assert.equal((await timeout).bytes_written, 0)
  const other = await shell(client, 'job_start', { command: 'cat', cwd: dir, interactive: true, timeout_ms: 10000 })
  const sent = await shell(client, 'job_write', { job_id: other.job_id, stdin: 'free', close_stdin: true, timeout_ms: 3000 })
  assert.equal(sent.bytes_written, 4)
  writeFileSync(join(dir, 'go'), 'ok')
  assert.equal((await write).bytes_written, stdin.length)
  assert.equal((await last).bytes_written, 4)
  const done = await shell(client, 'job_wait', { job_id, wait_ms: 8000 })
  assert.equal(done.exit_code, 0)
  assert.equal(readFileSync(join(dir, 'received'), 'utf8'), stdin + 'good')
})

async function startGatedReader(client, dir) {
  writeFileSync(join(dir, 'gate.py'), [
    'import os, sys, time',
    'first = os.read(0, 1)',
    'print("BLOCKED", flush=True)',
    'while not os.path.exists("go"): time.sleep(0.02)',
    'with open("received", "wb") as target: target.write(first + sys.stdin.buffer.read())',
  ].join('\n'))
  return shell(client, 'job_start', {
    cwd: dir, command: 'python -u gate.py', interactive: true, timeout_ms: 25000,
  })
}

test('MCP cancellation returns the exact irrevocable byte count and closes partial input', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const { job_id } = await startGatedReader(client, dir)
  const requestId = client.nextId
  const stdin = 'a'.repeat(256 * 1024)
  const partial = rejectedWrite(client, { job_id, stdin }, 'EXEC_CANCELLED')
  const blocked = await shell(client, 'job_wait', { job_id, ready: { text: 'BLOCKED' }, wait_ms: 8000 })
  assert.equal(blocked.wait_reason, 'matched')
  await client.notify('notifications/cancelled', { requestId })
  const receipt = await partial
  assert.equal(receipt.partial, true)
  assert.equal(receipt.stdin_closed, true)
  assert.ok(receipt.bytes_written > 0 && receipt.bytes_written < stdin.length)
  await rejectedWrite(client, { job_id, stdin: 'more' }, 'JOB_STDIN_CLOSED')
  writeFileSync(join(dir, 'go'), 'ok')
  assert.equal((await shell(client, 'job_wait', { job_id, wait_ms: 8000 })).exit_code, 0)
  assert.equal(readFileSync(join(dir, 'received'), 'utf8'), stdin.slice(0, receipt.bytes_written))
})

test('job input requires explicit launch and writer access, and cannot convert a foreground handoff', options, async t => {
  const restricted = await connect(t, ['--tools', 'job_start,job_wait,job_list'])
  const denied = await call(restricted.client, 'job_start', {
    command: 'cat', cwd: restricted.dir, interactive: true,
  })
  assert.equal(denied.isError, true)
  assert.match(text(denied), /job_write/)
  assert.equal((await shell(restricted.client, 'job_list', {})).jobs.length, 0)
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const invalid = { cwd: dir, command: 'cat', interactive: true }
  assert.equal((await call(client, 'exec', invalid)).isError, true)
  assert.equal((await call(client, 'exec_batch', { commands: [invalid] })).isError, true)
  for (const args of [
    { job_id: 'unused' }, { job_id: 'unused', stdin: '', close_stdin: false },
    { job_id: 'unused', stdin: 'x', timeout_ms: 0 }, { job_id: 'unused', close_stdin: true, timeout_ms: 120001 },
    { job_id: 'unused', stdin: '界'.repeat(349526) },
  ]) {
    const result = await call(client, 'job_write', args)
    assert.equal(result.isError, true)
    assert.match(text(result), /-32602/)
  }
  const command = 'node -e "setTimeout(()=>{}, 12000)"'
  const plain = await shell(client, 'job_start', { cwd: dir, command })
  const handoff = await shell(client, 'exec', { cwd: dir, command, foreground_wait_ms: 0 })
  for (const { job_id } of [plain, handoff]) {
    assert.ok(job_id)
    const body = await rejectedWrite(client, { job_id, stdin: 'NO' }, 'JOB_NOT_INTERACTIVE')
    assert.equal(body.bytes_written, 0)
    await shell(client, 'job_kill', { job_id })
  }
})

test('a graceful stop seals only the targeted job and leaves the other console usable', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const start = await shell(client, 'job_start', {
    cwd: dir, shell: 'python', interactive: true, timeout_ms: 20000,
    command: [
      'import os, signal, sys, time',
      'def stop(*_):',
      '    print("STOPPING", flush=True)',
      '    while not os.path.exists("exit-now"): time.sleep(0.02)',
      '    sys.exit(0)',
      'signal.signal(signal.SIGBREAK, stop)',
      'print("READY", flush=True)',
      'while True: time.sleep(0.04)',
    ].join('\n'),
    ready: { text: 'READY', wait_ms: 8000 },
  })
  const { job_id } = start
  assert.equal(start.wait_reason, 'matched')
  const other = await shell(client, 'job_start', {
    cwd: dir, shell: 'python', interactive: true, timeout_ms: 20000,
    command: [
      'import signal, sys',
      'def unexpected_break(*_):',
      '    print("UNEXPECTED_BREAK", flush=True)',
      '    sys.exit(9)',
      'signal.signal(signal.SIGBREAK, unexpected_break)',
      'print("READY", flush=True)',
      'print("REPLY:" + sys.stdin.readline().strip(), flush=True)',
    ].join('\n'),
    ready: { text: 'READY', wait_ms: 8000 },
  })
  assert.equal(other.wait_reason, 'matched')
  const stopping = shell(client, 'job_kill', { job_id, graceful_ms: 6000 })
  const status = await shell(client, 'job_wait', { job_id, ready: { text: 'STOPPING' }, wait_ms: 4000 })
  assert.equal(status.wait_reason, 'matched')
  assert.equal(status.status, 'running')
  const receipt = await rejectedWrite(client, { job_id, stdin: 'example' }, 'JOB_STDIN_CLOSED')
  assert.equal(receipt.bytes_written, 0)
  writeFileSync(join(dir, 'exit-now'), 'yes')
  assert.equal((await stopping).stop_method, 'graceful')
  const sent = await shell(client, 'job_write', { job_id: other.job_id, stdin: 'still-open\n', close_stdin: true })
  assert.equal(sent.bytes_written, 11)
  const final = await shell(client, 'job_wait', { job_id: other.job_id, wait_ms: 6000 })
  assert.equal(final.exit_code, 0)
  assert.match(final.stdout, /REPLY:still-open/)
  assert.doesNotMatch(final.stdout, /UNEXPECTED_BREAK/)
})

test('bounded write backlog rejects excess input and cancellation frees exactly one slot', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const { job_id } = await startGatedReader(client, dir)
  const stdin = 'x'.repeat(256 * 1024)
  const first = shell(client, 'job_write', { job_id, stdin })
  assert.equal((await shell(client, 'job_wait', { job_id, ready: { text: 'BLOCKED' }, wait_ms: 8000 })).wait_reason, 'matched')
  const id = client.nextId
  const middle = rejectedWrite(client, { job_id, stdin: 'lost' }, 'EXEC_CANCELLED')
  const rest = Array.from({ length: 62 }, (_, i) => String(i) + '|')
  const pending = rest.map(line => shell(client, 'job_write', { job_id, stdin: line }))
  assert.equal((await rejectedWrite(client, { job_id, stdin: 'NO' }, 'JOB_WRITE_QUEUE_FULL')).bytes_written, 0)
  await client.notify('notifications/cancelled', { requestId: id })
  assert.equal((await middle).bytes_written, 0)
  const last = shell(client, 'job_write', { job_id, close_stdin: true })
  writeFileSync(join(dir, 'go'), 'ok')
  await Promise.all([first, ...pending, last])
  assert.equal((await shell(client, 'job_wait', { job_id, wait_ms: 8000 })).exit_code, 0)
  assert.equal(readFileSync(join(dir, 'received'), 'utf8'), stdin + rest.join(''))
})

test('a partially delivered job write reports exact progress and fences further input', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  writeFileSync(join(dir, 'paused.cjs'), [
    "process.stdout.write('IDLE\\n')",
    "setInterval(() => {}, 10000)",
  ].join('\n'))
  const { job_id, wait_reason } = await shell(client, 'job_start', {
    command: 'node paused.cjs', cwd: dir, interactive: true,
    ready: { text: 'IDLE', wait_ms: 8000 }, timeout_ms: 20000,
  })
  assert.equal(wait_reason, 'matched')
  const stdin = 'a'.repeat(1024 * 1024)
  const failed = await rejectedWrite(client, { job_id, stdin, timeout_ms: 300 }, 'JOB_WRITE_TIMEOUT')
  assert.ok(failed.bytes_written > 0 && failed.bytes_written < stdin.length)
  assert.equal(failed.partial, true)
  assert.equal(failed.stdin_closed, true)
  await rejectedWrite(client, { job_id, stdin: 'x' }, 'JOB_STDIN_CLOSED')
  await shell(client, 'job_kill', { job_id })
})

test('automatic build previews keep raw DAG input, CRLF, trailing whitespace, blanks and log replay', options, async t => {
  const { client, dir, state } = await connect(t, FULL_TOOLS_ARG)
  // A local module is a deterministic runner fixture. No third-party pytest installation is required.
  const log = '================ test session starts ================\r\n'
    + 'tests/example.py::test_data PASSED  \r\n'.repeat(80)
    + '================ 80 passed, 2 skipped in 0.05s ================\r\n\r\n'
  const hash = createHash('sha256').update(log).digest('hex')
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
  const batch = await shell(client, 'exec_batch', { cwd: dir, commands: [
    { id: 'build', command, raw_file: true },
    { inputs: ['build'], shell: 'python', command: "import hashlib, os\nprint(hashlib.sha256(open(os.environ['FILE_build'], 'rb').read()).hexdigest())" },
  ] })
  assert.equal(batch.ok, true)
  assert.match(batch.results[0].verify_summary, /80 passed/)
  assert.equal(batch.results[1].stdout.trim(), hash)
  const machine = Array.from({ length: 100 }, (_, i) => JSON.stringify({ i, message: '80 passed in 0.1s' })).join('\n')
  writeFileSync(join(dir, 'log.txt'), machine)
  const data = await shell(client, 'exec', { cwd: dir, command })
  assert.equal(data.stdout, machine)
  assert.equal(data.verify_summary, undefined)
})

test('batch output priorities preserve failures, log handles and the actual wire cap', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), compact)
  const commands = [
    { command: "printf '%09000d' 0", reserve_output_bytes: 2100 },
    { command: "printf '%09000d' 0" },
    { command: 'echo ERROR_ROOT >&2; exit 3' },
  ]
  const result = await call(client, 'exec_batch', { cwd: dir, commands })
  assert.ok(Buffer.byteLength(text(result)) <= 4096)
  const body = JSON.parse(text(result))
  assert.equal(body.ok, false)
  const [priority, second, failure] = body.results
  const size = item => Buffer.byteLength((item.stdout || '') + (item.stdout_tail || ''))
  assert.ok(size(priority) >= 2100 && size(priority) > size(second))
  assert.ok(priority.log_id && second.log_id)
  assert.match(failure.stderr || failure.stderr_tail, /ERROR_ROOT/)
  assert.equal(failure.exit_code, 3)
  commands[0].reserve_output_bytes = 65000
  commands[1].reserve_output_bytes = 65000
  const tight = await call(client, 'exec_batch', { cwd: dir, commands })
  assert.ok(Buffer.byteLength(text(tight)) <= 4096)
  const items = JSON.parse(text(tight)).results
  assert.ok(items.slice(0, 2).every(item => item.reserve_shortfall_bytes > 0 && item.log_id))
  assert.match(items[2].stderr || items[2].stderr_tail, /ERROR_ROOT/)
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
    for (const reserve of [undefined, 600]) {
      for (const reverse of [false, true]) {
        await t.test(JSON.stringify({ selection, reserve, reverse }), async () => {
          const commands = [
            { command: success, options: itemOptions, reserve_output_bytes: reserve },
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
}

test('tiny batch pages preserve every status, diagnostic and log without running a command twice', options, async t => {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const other = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  const commands = Array.from({ length: 16 }, (_, i) => ({
    command: 'printf x >> count-' + i + '; printf "%05000d" 0; echo "ERROR_ROOT_' + i + '" >&2; exit 3',
    reserve_output_bytes: 2048,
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
      assert.ok(row.reserve_shortfall_bytes > 0)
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

test('receipt paging preserves handoff and only resume_id releases the pending DAG', options, async t => {
  const extra = { ...compact, AGYRS_MAX_INLINE_BYTES: '1024' }
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, tmpdir(), extra)
  writeFileSync(join(dir, 'producer.cjs'), [
    "const timer = setInterval(() => {",
    "  if (require('node:fs').existsSync('release')) { clearInterval(timer); console.log(42) }",
    "}, 20)",
  ].join('\n'))
  const commands = [
    { id: 'slow', command: 'node producer.cjs', timeout_ms: 15000 },
    { command: 'echo FAIL_ROOT >&2; exit 3' },
    ...Array.from({ length: 13 }, (_, i) => ({
      after: ['slow'], command: 'printf "$OUT_slow" >> call-' + i,
    })),
    { finally: true, command: 'printf FIN >> final' },
  ]
  const collect = async args => {
    const items = new Map()
    let resume_id
    for (;;) {
      const result = await call(client, 'exec_batch', args)
      assert.ok(!result.isError, text(result))
      assert.ok(Buffer.byteLength(text(result)) <= 1024)
      const page = JSON.parse(text(result))
      if (!items.size) resume_id = page.resume_id
      else assert.equal(page.resume_id, undefined)
      for (const row of page.results) {
        assert.ok(!items.has(row.index))
        items.set(row.index, row)
        if (row.job_id) assert.ok(page.handoff_summary.some(x => x.index === row.index && x.job_id === row.job_id))
        if (row.status === 'not_started') assert.ok(page.not_started_summary.some(x => x.index === row.index))
        if (row.index === 1) assert.ok(page.failure_summary.some(x => x.index === 1 && x.diagnostic.includes('FAIL_ROOT')))
      }
      if (!page.cursor) break
      args = page.cursor.arguments
    }
    assert.equal(items.size, 16)
    return { items, resume_id }
  }
  const first = await collect({ cwd: dir, commands, foreground_wait_ms: 650 })
  assert.ok(first.resume_id && first.items.get(0).job_id)
  assert.equal(first.items.get(15).status, 'not_started')
  writeFileSync(join(dir, 'release'), '')
  await shell(client, 'job_wait', { job_id: first.items.get(0).job_id, wait_ms: 8000 })
  const last = await collect({ cwd: dir, commands, resume_id: first.resume_id })
  assert.equal(last.resume_id, undefined)
  for (let i = 0; i < 13; ++i) assert.equal(readFileSync(join(dir, 'call-' + i), 'utf8'), '42')
  assert.equal(readFileSync(join(dir, 'final'), 'utf8'), 'FIN')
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
  const head = '// 跳读🍀\r\n'.repeat(400)
  const middle = 'pub fn parse_config() {}\r\n'
  const raw = head + middle + '// tail\r\n'.repeat(700)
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
    ['1024 reserved quotes', 1024, dir => {
      writeFileSync(join(dir, 'q.txt'), 'START\n' + '"'.repeat(590) + '\nEND\n')
      return { commands: [{ command: 'cat q.txt', reserve_output_bytes: 500 }] }
    }],
    ['4096 escaped quotes x4', 4096, dir => {
      writeFileSync(join(dir, 'q.txt'), 'START\n' + '"'.repeat(1480) + '\nEND\n')
      return { commands: Array.from({ length: 4 }, () => ({ command: 'cat q.txt' })) }
    }],
    ['4096 omit_passing_output + reserve', 4096, dir => {
      writeFileSync(join(dir, 'big.txt'), 'record '.repeat(3000) + '\nEND\n')
      return {
        omit_passing_output: true,
        commands: [
          { command: 'cat big.txt' },
          { command: 'cat big.txt >&2; exit 3', reserve_output_bytes: 600 },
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
