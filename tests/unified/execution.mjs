import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  executable, options, original, edited, FULL_TOOLS_ARG, connect, editRequest, call, callWithId, text, shell, until, readPids, pidAlive, createTreeFixture,
} from './support.mjs'

test('CLI records selected workspace checks only and compares an explicit current run', options, async t => {
  const { dir, state } = await connect(t)
  const command = 'echo "test result: ok. 3 passed; 0 failed"'
  const env = buildIsolatedEnv(state, {
    AGYRS_VERIFY_COMMANDS: JSON.stringify({ [dir]: [command] }),
    AGYRS_SESSION_ID: 'cli-auto-record',
  })
  const run = (...args) => {
    const result = spawnSync(executable, args, { cwd: dir, env, encoding: 'utf8', windowsHide: true, timeout: 10000 })
    assert.equal(result.status, 0, result.stderr)
    return JSON.parse(result.stdout)
  }
  const first = run('exec', '--command', command)
  assert.equal(first.verify_record.status, 'passed')
  assert.equal(run('exec', '--command', 'echo other').verify_record, undefined)
  assert.equal(run('exec', JSON.stringify({ command, verify_record: false })).verify_record, undefined)
  const second = run('exec', '--verify-record', '--command', command)
  run('exec', '--verify-record', '--command', 'echo other')
  const report = run('verify-delta', '--no-ipc', '--json', '--current-id', second.verify_record.current_id)
  assert.equal(report.baseline, first.verify_record.current_id)
  assert.equal(report.test_count, 3)
})

test('a Bash pipeline keeps its exit code without certifying a failed test run', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const run = async (pipefail, broken) => {
    writeFileSync(join(dir, 'mode.sh'), pipefail ? 'set -o pipefail' : 'set +o pipefail')
    writeFileSync(join(dir, 'suite.mjs'), [
      "import test from 'node:test'",
      "test('ok', () => {})",
      `test('broken', () => { ${broken ? "throw Error('failure')" : ''} })`,
    ].join('\n'))
    return shell(client, 'exec', {
      cwd: dir, shell: 'bash', verify_record: true, options: { verify_compact: 'always' },
      command: 'source ./mode.sh; node --test --test-reporter=tap suite.mjs | cat',
    })
  }
  const first = await run(true, true)
  assert.equal(first.exit_code, 1)
  assert.equal(first.verify_record.status, 'failed')
  const masked = await run(false, true)
  assert.equal(masked.exit_code, 0)
  assert.equal(masked.verify_record.status, 'incomplete')
  const log = await shell(client, 'log_read', { log_id: masked.log_id, failure_context: true })
  assert.equal(log.failure_context.state, 'incomplete')
  assert.ok(log.failure_context.distinct > 0)
  const delta = async result => (await call(client, 'verify_delta', {
    cwd: dir, current_id: result.verify_record.current_id,
  })).structuredContent
  const uncertain = await delta(masked)
  assert.equal(uncertain.state, 'incomplete')
  assert.equal(uncertain.summary, null)
  const fixed = await delta(await run(false, false))
  assert.equal(fixed.baseline, first.verify_record.current_id)
  assert.equal(fixed.summary.resolved, 1)
})

test('native argv selectors cannot resolve a replaced Node test at equal counts', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const run = async body => {
    writeFileSync(join(dir, 'suite.mjs'), `import test from 'node:test'; ${body}`)
    const result = await shell(client, 'exec', {
      cwd: dir, program: process.execPath, verify_record: true,
      args: ['--test', '--test-reporter=tap', '--test-name-pattern=^selected', 'suite.mjs'],
    })
    return (await call(client, 'verify_delta', {
      cwd: dir, current_id: result.verify_record.current_id,
    })).structuredContent
  }
  const first = await run("test('selected broken', () => { throw Error('failure') })")
  assert.equal(first.verify, 'failed')
  const other = await run("test('broken', () => { throw Error('failure') }); test('selected other', () => {})")
  assert.equal(other.verify, 'passed')
  assert.equal(other.test_count, first.test_count)
  assert.equal(other.test_count, 1)
  assert.equal(other.baseline, first.current)
  assert.equal(other.state, 'incomplete')
  assert.equal(other.summary, null)
})

test('exec records workspace checks from a junction subdirectory', options, async t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-check-root-'))
  const dir = join(state, 'Workspace')
  const link = join(state, 'alias')
  const client = new NativeStdioMcpClient({ name: 'junction-record', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  mkdirSync(join(dir, 'src'), { recursive: true })
  symlinkSync(dir, link, 'junction')
  const command = 'echo "test result: ok. 1 passed; 0 failed"'
  await client.connect({
    command: executable,
    args: ['mcp', '--workspace', dir.toLowerCase()],
    cwd: dir,
    env: buildIsolatedEnv(state, {
      AGYRS_VERIFY_COMMANDS: JSON.stringify({ [dir]: [command] }),
      AGYRS_SHELL_STRUCTURED_CONTENT: '1',
    }),
  })
  const result = await shell(client, 'exec', { cwd: join(link, 'src'), command })
  assert.equal(result.verify_record?.status, 'passed', JSON.stringify(result))
})

test('exec records once on exit across handoff, keeps log evidence and detects source drift', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const request = {
    cwd: dir, verify_record: true, command: 'node check.mjs',
    options: { verify_compact: 'always' },
  }
  writeFileSync(join(dir, 'check.mjs'), [
    'await new Promise(resolve => setTimeout(resolve, 150))',
    'console.error("error[E0412]: cannot find type T\\n --> subject.txt:1:1")',
    'process.exitCode = 1',
  ].join('\n'))
  const first = await shell(client, 'exec', request)
  assert.equal(first.verify_record.status, 'failed')
  const handoff = await shell(client, 'exec', { ...request, foreground_wait_ms: 1 })
  assert.equal(handoff.verify_record.status, 'pending')
  for (let i = 0; i < 2; i++) {
    const done = await shell(client, 'job_wait', { job_id: handoff.job_id })
    assert.deepEqual(done.verify_record, { current_id: handoff.verify_record.current_id, status: 'failed' })
  }
  const delta = await call(client, 'verify_delta', { cwd: dir, current_id: handoff.verify_record.current_id })
  assert.equal(delta.structuredContent.baseline, first.verify_record.current_id)
  assert.equal(delta.structuredContent.summary.existing, 1)
  const read = () => shell(client, 'log_read', { log_id: first.log_id, failure_context: true })
  const before = await read()
  assert.match(before.failure_context.errors[0], /E0412/)
  assert.match(before.failure_context.rerun, /node check/)
  writeFileSync(join(dir, 'subject.txt'), 'external')
  assert.equal((await read()).failure_context.verification.state, 'stale')
})

for (const next of ['exec', 'job_start']) {
  test(`exec handoff warns on matching ${next} without blocking it`, options, async t => {
    const { client, dir } = await connect(t, FULL_TOOLS_ARG)
    const request = { cwd: dir, command: 'node -e "setTimeout(() => {}, 15000)"' }
    const handoff = { ...request, foreground_wait_ms: 1 }
    const first = await shell(client, 'exec', handoff)
    assert.ok(first.job_id)
    const second = await shell(client, next, next === 'exec' ? handoff : request)
    assert.ok(second.job_id)
    assert.notEqual(second.job_id, first.job_id)
    await shell(client, 'job_kill', { job_ids: [first.job_id, second.job_id] })
    assert.ok(second.warnings?.includes(`A matching background job is already running: ${first.job_id}`), JSON.stringify(second))
  })
}

test('job_start and log_read return the same redacted command outside compact mode', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const started = await call(client, 'job_start', { cwd: dir, command: 'API_KEY=example-value true' })
  assert.equal(started.isError ?? false, false)
  assert.doesNotMatch(JSON.stringify(started), /example-value/)
  const job = JSON.parse(text(started))
  assert.equal(job.command, 'API_KEY=[REDACTED] true')
  assert.equal(started.structuredContent.command, job.command)
  const read = await shell(client, 'log_read', { job_id: job.job_id, include_command: true })
  assert.equal(read.command, job.command)
})

test('job_wait any/all counts exits only and never treats a missing job as completed', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const start = command => shell(client, 'job_start', { cwd: dir, command })
  const one = await start('exit 3')
  const two = await start('node -e "setTimeout(() => {}, 1000)"')
  const job_ids = [one.job_id, two.job_id, 'job-gone']
  const any = await shell(client, 'job_wait', { job_ids, mode: 'any', wait_ms: 5000 })
  assert.equal(any.condition_met, true)
  assert.equal(any.jobs[0].exit_code, 3)
  assert.equal(any.jobs[2].status_known, false)
  assert.equal(any.complete, false)
  const all = await shell(client, 'job_wait', { job_ids, mode: 'all', wait_ms: 5000 })
  assert.equal(all.jobs[1].exit_code, 0)
  assert.equal(all.condition_met, false)
  assert.equal(all.complete, false)
  assert.equal((await shell(client, 'job_wait', { job_ids: job_ids.slice(0, 2), mode: 'all' })).complete, true)
  assert.ok((await call(client, 'job_wait', { job_ids: [one.job_id, one.job_id] })).isError)
})

async function jobCall(client, name, args, budget = 1024) {
  const id = client.nextId
  const result = await call(client, name, args)
  assert.ok(!result.isError, text(result))
  assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result })) <= budget, name)
  return result.structuredContent || JSON.parse(text(result))
}

test('job wire keeps control of a running child even when its command alone exceeds 1 KiB', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, undefined, { AGYRS_MAX_INLINE_BYTES: '1024' })
  const job = await jobCall(client, 'job_start', {
    cwd: dir, command: 'node -e "setTimeout(() => {}, 20000)" # ' + 'x'.repeat(1200), timeout_ms: 25000,
  })
  assert.equal(job.status, 'running')
  assert.ok(job.job_id, JSON.stringify(job))
  const list = await jobCall(client, 'job_list', { status: 'running' })
  assert.deepEqual(list.jobs.map(row => row.job_id), [job.job_id])
  const stopped = await jobCall(client, 'job_kill', { job_id: job.job_id })
  assert.equal(stopped.job_id, job.job_id)
  assert.equal(stopped.status, 'killed')
})

test('job wire preserves every wait outcome and pages a filtered job list without gaps', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, undefined, {
    AGYRS_MAX_INLINE_BYTES: '1024', AGYRS_SHELL_COMPACT_DEFAULT: '1', AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  })
  const ids = []
  for (let group = 0; group < 3; group++) {
    const requested = []
    for (let i = 0; i < 8; i++) {
      const job = await jobCall(client, 'job_start', { cwd: dir, command: 'exit ' + i })
      assert.ok(job.job_id)
      requested.push(job.job_id)
    }
    const waited = await jobCall(client, 'job_wait', { job_ids: requested, wait_ms: 10000 })
    assert.equal(waited.condition_met, true)
    assert.equal(waited.complete, true)
    assert.deepEqual(waited.jobs.map(row => row.exit_code), requested.map((_, i) => i))
    if (!waited.jobs[0].job_id) assert.equal(waited.by_input_order, true)
    ids.push(...requested)
  }
  const mixed = await jobCall(client, 'job_wait', { job_ids: [...ids.slice(0, 15), 'job-missing'] })
  assert.equal(mixed.complete, false)
  assert.equal(mixed.jobs.length, 16)
  assert.equal(mixed.jobs[15].status_known, false)
  assert.deepEqual(mixed.jobs.slice(0, 15).map(row => row.exit_code), ids.slice(0, 15).map((_, i) => i % 8))
  const filter = { cwd: dir, status: 'failed' }
  const page = await jobCall(client, 'job_list', filter)
  const found = page.jobs.map(row => row.job_id)
  assert.equal(page.cursor?.tool, 'job_list')
  assert.equal(page.complete, false)
  const args = page.cursor.arguments
  const crowded = await callWithId(client, 'j'.repeat(700), 'job_list', args, 1024)
  assert.equal(crowded.result.isError, true)
  assert.match(text(crowded.result), /same result_cursor.*shorter/)
  assert.equal((await call(client, 'job_list', { ...args, status: 'all' })).isError, true)
  assert.equal((await call(client, 'exec_batch', args)).isError, true)
  let next = page
  while (next.cursor) {
    const previous = next
    next = await jobCall(client, previous.cursor.tool, previous.cursor.arguments)
    assert.ok(next.jobs.length > 0 && next.remaining < previous.remaining)
    found.push(...next.jobs.map(row => row.job_id))
  }
  assert.equal(next.complete, true)
  assert.deepEqual(found, ids.filter((_, i) => i % 8))
})

test('job wire preserves all 16 batch job_kill outcomes within 1 KiB', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG, undefined, {
    AGYRS_MAX_INLINE_BYTES: '1024', AGYRS_SHELL_COMPACT_DEFAULT: '1', AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  })
  const ids = []
  for (let i = 0; i < 15; i++) {
    const job = await jobCall(client, 'job_start', { cwd: dir, command: 'exit ' + i })
    assert.ok(job.job_id)
    ids.push(job.job_id)
  }
  await jobCall(client, 'job_wait', { job_ids: ids, wait_ms: 10000 })

  const stop = { job_ids: [...ids, 'job-missing'], discard: true }
  const crowded = await callWithId(client, 'k'.repeat(640), 'job_kill', stop, 1024)
  assert.equal(crowded.result.isError, true)
  assert.match(text(crowded.result), /shorter JSON-RPC request ID/)
  const stopped = await jobCall(client, 'job_kill', stop)
  assert.equal(stopped.ok, false)
  assert.equal(stopped.by_input_order, true)
  assert.equal(stopped.results.length, 16)
  for (let i = 0; i < 15; i++) {
    const status = stopped.results[i].status ?? stopped.statuses?.[i]
    const exitCode = stopped.results[i].exit_code ?? stopped.exit_codes?.[i]
    const discarded = stopped.results[i].discarded ?? stopped.discarded?.[i]
    assert.equal(status, 'exited', JSON.stringify(stopped))
    assert.equal(exitCode, i, JSON.stringify(stopped))
    assert.equal(discarded, true, JSON.stringify(stopped))
  }
  assert.equal(stopped.results[15].status_known, false)

  const remaining = await jobCall(client, 'job_list', { cwd: dir })
  assert.deepEqual(remaining.jobs, [])

  const allMissingId = client.nextId
  const allMissing = await call(client, 'job_kill', {
    job_ids: Array.from({ length: 16 }, (_, i) => 'job-missing-' + i),
    discard: true,
  })
  assert.equal(allMissing.isError, true)
  assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id: allMissingId, result: allMissing })) <= 1024)
  const missingBody = allMissing.structuredContent || JSON.parse(text(allMissing))
  assert.equal(missingBody.results.length, 16)
  assert.ok(missingBody.results.every(row => row.status_known === false))
})

test('job readiness schemas require the job-owned port and no longer advertise text waits', options, async t => {
  const { client } = await connect(t, FULL_TOOLS_ARG)
  const { tools } = await client.listTools()
  for (const name of ['job_start', 'job_wait']) {
    const ready = tools.find(tool => tool.name === name).inputSchema.properties.ready
    assert.deepEqual(ready.required, ['port'])
    assert.doesNotMatch(ready.description, /text/i)
  }
})

test('foreground handoff pages both Chinese output streams through the final error', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const stdout = '标准输出😀\n'.repeat(19)
  const stderr = '警告🌱\n'.repeat(11) + '最后一条错误\n'
  writeFileSync(join(dir, 'produce.mjs'), [
    "import { appendFileSync, existsSync } from 'node:fs'",
    "import { setTimeout as delay } from 'node:timers/promises'",
    "appendFileSync('launches.txt', 'once\\n')",
    "while (!existsSync('continue')) await delay(10)",
    'process.stdout.write(' + JSON.stringify(stdout) + ')',
    'process.stderr.write(' + JSON.stringify(stderr) + ')',
    'process.exitCode = 23',
  ].join('\n'))

  const started = await shell(client, 'exec', {
    cwd: dir, command: 'node produce.mjs', foreground_wait_ms: 50, timeout_ms: 10000,
  })
  assert.ok(started.still_running && started.job_id, JSON.stringify(started))
  writeFileSync(join(dir, 'continue'), '')
  const finished = await shell(client, 'job_wait', { job_id: started.job_id, wait_ms: 5000 })
  assert.equal(finished.exit_code, 23)
  for (const [stream, expected] of [['stdout', stdout], ['stderr', stderr]]) {
    const cursorKey = stream === 'stdout' ? 'offset_bytes' : 'stderr_offset_bytes'
    const nextKey = stream === 'stdout' ? 'next_offset' : 'next_stderr_offset'
    const bytes = Buffer.from(expected)
    let cursor = 0
    while (cursor < bytes.length) {
      const page = await shell(client, 'log_read', {
        job_id: started.job_id, stream, [cursorKey]: cursor,
        options: { tail_bytes: 13, strip_ansi: false },
      })
      assert.equal(page.exit_code, 23)
      assert.equal(page[stream + '_bytes'], bytes.length)
      assert.equal(page[stream + '_offset'], cursor)
      const next = page[nextKey]
      assert.ok(next > cursor && next <= bytes.length, JSON.stringify(page))
      assert.deepEqual(Buffer.from(page[stream]), bytes.subarray(cursor, next), 'cursor advances by the delivered bytes')
      cursor = next
    }
  }
  const selected = await shell(client, 'log_read', {
    job_id: started.job_id, stream: 'stderr', stderr_offset_bytes: 0,
    options: { filter_regex: '最后', strip_ansi: false },
  })
  assert.deepEqual(Buffer.from(selected.stderr), Buffer.from('最后一条错误\n'), 'page must contain every byte')
  assert.equal(readFileSync(join(dir, 'launches.txt'), 'utf8'), 'once\n')
})

test('a failed edit verification exposes all original bytes, one launch and the committed effects', options, async t => {
  const { client, dir, audit } = await connect(t, FULL_TOOLS_ARG)
  const logBytes = 8 * 1024 * 1024 + 37_111
  const rootCause = '\nerror: original build failed on the final record\n'
  writeFileSync(join(dir, 'produce.cjs'), [
    "const fs = require('node:fs')",
    "fs.appendFileSync('launches.txt', 'once\\n')",
    'process.stdout.write(Buffer.alloc(' + logBytes + ', 120))',
    'process.stdout.write(' + JSON.stringify(rootCause) + ')',
    'process.exitCode = 23',
  ].join('\n'))
  createTreeFixture(dir)
  const active = await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  assert.ok(active.job_id, JSON.stringify(active))
  await until(() => readPids(dir), 8000, 'background job did not start')

  const changed = await call(client, 'apply_edits', editRequest(dir, {
    verify: 'node produce.cjs', rollback_on_verify_fail: false, max_verify_chars: 300,
  }))
  assert.equal(Boolean(changed.isError), false, text(changed))
  assert.match(text(changed), /\[effects: applied — edits committed; do NOT re-apply, fix forward\]/)
  assert.ok(Buffer.byteLength(text(changed)) <= 9800)
  const logId = changed.structuredContent?.log_id
  assert.match(logId || '', /^log-/)
  assert.ok(text(changed).includes(logId))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), edited)
  assert.equal(readFileSync(join(dir, 'launches.txt'), 'utf8'), 'once\n')

  const total = logBytes + Buffer.byteLength(rootCause)
  const expected = createHash('sha256').update(Buffer.alloc(logBytes, 120)).update(rootCause).digest('hex')
  const received = createHash('sha256')
  let offset = 0
  let finalPage
  while (offset < total) {
    const page = await shell(client, 'log_read', {
      log_id: logId, stream: 'stdout', offset_bytes: offset,
      options: { tail_bytes: 65_536, strip_ansi: false },
    })
    assert.equal(page.exit_code, 23)
    assert.equal(page.stdout_bytes, total)
    assert.equal(page.stdout_offset, offset)
    assert.ok(page.next_offset > offset && page.next_offset <= total)
    assert.equal(page.remaining, total - page.next_offset)
    assert.equal(page.complete, page.next_offset === total)
    if (page.complete) {
      assert.equal(page.cursor, null)
    } else {
      assert.equal(page.cursor.tool, 'log_read')
      assert.equal(page.cursor.arguments.offset_bytes, page.next_offset)
      assert.equal(page.cursor.arguments.options.strip_ansi, false)
    }
    assert.equal(Buffer.byteLength(page.stdout), page.next_offset - offset)
    received.update(page.stdout)
    offset = page.next_offset
    finalPage = page.stdout
  }
  assert.equal(received.digest('hex'), expected)
  assert.ok(finalPage.endsWith(rootCause))
  const background = await shell(client, 'job_list', { status: 'running' })
  assert.ok(background.jobs.some(job => job.job_id === active.job_id))
  await client.close()
  const records = readFileSync(audit, 'utf8').trim().split(/\r?\n/).map(row => JSON.parse(row))
  const launches = records.filter(row => row.tool === 'apply_edits.verify' && row.phase === 'start')
  assert.equal(launches.length, 1, JSON.stringify(records))
  assert.ok(records.some(row => row.audit_id === launches[0].audit_id && row.phase === 'finish' && row.exit_code === 23))
})

test('a clipped multi-file edit receipt preserves the verification job in both MCP outputs', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  const edits = Array.from({ length: 90 }, (_, i) => ({
    path: i + '-' + 'long-name-'.repeat(12) + '.txt', create: 'ok\n',
  }))
  const result = await call(client, 'apply_edits', {
    cwd: dir, edits, verify_shell: 'bash', verify: 'sleep 0.4 && echo verified',
    verify_foreground_wait_ms: 5, verify_timeout_ms: 10000,
  })
  assert.equal(Boolean(result.isError), false, text(result))
  const { effects, verify_status, job_id } = result.structuredContent
  assert.equal(effects, 'applied')
  assert.equal(verify_status, 'running')
  assert.match(job_id, /^job-/)
  assert.ok(text(result).split('\n')[0].includes(job_id), 'text-only host must see the handle on the first line')
  const settled = await shell(client, 'job_wait', { job_id, wait_ms: 5000, verify_compact: false })
  assert.equal(settled.exit_code, 0)
})
for (const reason of ['timeout', 'cancel']) {
  for (const rollback of [true, false]) {
    test(reason + ' kills the verification subtree and respects rollbackOnVerifyFail=' + rollback, options, async t => {
      const { client, dir } = await connect(t)
      createTreeFixture(dir)
      const requestId = client.nextId
      const started = performance.now()
      const timeoutSec = reason === 'timeout' ? 3 : 30
      const request = call(client, 'apply_edits', editRequest(dir, {
        verify: 'node tree.cjs', verify_timeout_ms: timeoutSec * 1000, rollback_on_verify_fail: rollback,
      }))
      const pids = await until(() => readPids(dir), 8000, 'verification process tree did not launch')
      assert.equal(pids.length, 2)
      assert.ok(pids.every(pidAlive), 'both processes must exist before the termination event')
      let stopAt = started + timeoutSec * 1000
      if (reason === 'cancel') {
        stopAt = performance.now()
        await client.notification({ method: 'notifications/cancelled', params: { requestId, reason: 'cancel build' } })
      }
      const dead = until(() => pids.every(pid => !pidAlive(pid)), Math.max(1, stopAt + 2000 - performance.now()), 'tree survived two seconds past ' + reason)
      const [, result] = await Promise.all([dead, request])
      assert.equal(Boolean(result.isError), rollback, text(result))
      assert.match(text(result), rollback ? /\[effects: none\]/ : /\[effects: applied/)
      if (reason === 'timeout') assert.equal(result.structuredContent?.timed_out, true, text(result))
      assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), rollback ? original : edited)
    })
  }
}

test('Windows sharing violation reports the owning descendant, its session job and the original effects', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  writeFileSync(join(dir, 'hold.ps1'), [
    "$ErrorActionPreference = 'Stop'",
    "$f = [IO.File]::Open((Join-Path $PWD 'subject.txt'), [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)",
    "try { [IO.File]::WriteAllText((Join-Path $PWD 'owner.pid'), [string]$PID); Start-Sleep -Seconds 30 } finally { $f.Dispose() }",
  ].join('\n'))
  const job = await shell(client, 'job_start', {
    cwd: dir, shell: 'bash',
    command: 'powershell.exe -NoProfile -NonInteractive -File hold.ps1; exit "$?"',
  })
  const owner = await until(() => {
    try { return Number(readFileSync(join(dir, 'owner.pid'), 'utf8')) } catch { return null }
  }, 8000, 'file lock did not open')
  const denied = await call(client, 'apply_edits', editRequest(dir))
  assert.equal(denied.isError, true, text(denied))
  assert.match(text(denied), /\[effects: none\]/)
  const evidence = denied.structuredContent?.file_locks?.find(item => item.pid === owner)
  assert.ok(evidence, text(denied))
  assert.ok(evidence.process_name)
  assert.equal(evidence.job_id, job.job_id)
  assert.ok(text(denied).includes(evidence.process_name) && text(denied).includes(String(owner)) && text(denied).includes(job.job_id))
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('EOF reaps the live job subtree within two seconds and a fresh session has no running jobs', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  createTreeFixture(dir)
  const job = await shell(client, 'job_start', { command: 'node tree.cjs', cwd: dir })
  const pids = await until(() => readPids(dir), 8000, 'background processes did not start')
  assert.ok(job.job_id && pids.every(pidAlive))
  client.proc.stdin.end()
  await until(() => pids.every(pid => !pidAlive(pid)), 2000, 'job survived MCP EOF')
  await client.exitPromise
  const fresh = await connect(t, FULL_TOOLS_ARG)
  const list = await shell(fresh.client, 'job_list', { status: 'running' })
  assert.equal(list.running_total, 0)
  assert.deepEqual(list.jobs, [])
})

test('CLI exec --verify-compact compacts noisy build logs with the injected compactor', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-unified-cli-compact-'))
  const state = join(dir, 'state')
  mkdirSync(state)
  mkdirSync(join(dir, 'src'))
  t.after(() => rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 }))
  writeFileSync(
    join(dir, 'src', 'main.rs'),
    'fn main() {\n    let ok = 1;\n    missing_fn();\n}\n',
  )
  writeFileSync(join(dir, 'noisy.cjs'), [
    'for (let i = 0; i < 60; i++) process.stderr.write(`   Compiling dep-${i} v0.1.0\\n`)',
    "process.stderr.write('error[E0425]: cannot find function `missing_fn`\\n --> src/main.rs:3:5\\n')",
    'process.exitCode = 101',
  ].join('\n'))

  const proc = spawnSync(
    executable,
    ['exec', '--shell', 'bash', '--cwd', dir, '--verify-compact', '--command', 'node noisy.cjs'],
    {
      cwd: dir,
      encoding: 'utf8',
      windowsHide: true,
      timeout: 20_000,
      env: buildIsolatedEnv(state),
    },
  )
  assert.equal(proc.error, undefined)
  assert.equal(proc.status, 101, proc.stdout + proc.stderr)
  const payload = JSON.parse(proc.stdout)
  assert.equal(payload.ok, false)
  assert.equal(payload.exit_code, 101)
  assert.equal(typeof payload.verify_summary, 'string', proc.stdout)
  assert.ok(payload.verify_summary.includes('missing_fn'), payload.verify_summary)
  assert.ok(payload.verify_summary.includes('Source context (src/main.rs:3):'), payload.verify_summary)
  assert.ok(!payload.verify_summary.includes('Compiling dep-30'), payload.verify_summary)
  assert.equal(payload.stdout, '')
  assert.equal(payload.stderr, '')
  assert.ok(
    !(payload.warnings || []).some(w => w.includes('verify_compact') || w.includes('unified agyrs')),
    proc.stdout,
  )
})

test('sandbox env helper redirects audit logs and ignores inherited IPC overrides', options, async t => {
  const fakeHost = mkdtempSync(join(tmpdir(), 'agyrs-fake-host-'))
  const ws = mkdtempSync(join(tmpdir(), 'agyrs-iso-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-iso-state-'))
  const client = new NativeStdioMcpClient({ name: 'iso-verify', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(fakeHost, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(ws, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  const sentinelAudit = join(fakeHost, 'agyrs-shell', 'audit.jsonl')
  const sentinelIpc = join(fakeHost, 'ipc', 'session-999999.json')
  mkdirSync(dirname(sentinelAudit), { recursive: true })
  mkdirSync(dirname(sentinelIpc), { recursive: true })
  const auditSentinelBytes = Buffer.from('{"sentinel":true}\n', 'utf8')
  const ipcSentinelBytes = Buffer.from('{"version":1,"pid":999999,"endpoint":"\\\\.\\pipe\\bogus-sentinel","token":"deadbeef"}\n', 'utf8')
  writeFileSync(sentinelAudit, auditSentinelBytes)
  writeFileSync(sentinelIpc, ipcSentinelBytes)
  writeFileSync(join(ws, 'subject.txt'), original)

  const poisonedHostEnv = {
    ...process.env,
    LOCALAPPDATA: fakeHost,
    AGYRS_IPC_DIR: join(fakeHost, 'ipc'),
    AGYRS_PLUGIN_DATA: join(fakeHost, 'plugin-data'),
    PLUGIN_DATA: join(fakeHost, 'plugin-data'),
    AGYRS_IPC_ENDPOINT: '\\\\.\\pipe\\nonexistent-host-pipe',
    AGYRS_IPC_TOKEN: 'poisoned-host-token',
  }
  const isolatedEnv = buildIsolatedEnv(state, { AGYRS_SHELL_COMPACT_DEFAULT: '0' }, poisonedHostEnv)
  assert.equal(isolatedEnv.AGYRS_IPC_ENDPOINT, undefined)
  assert.equal(isolatedEnv.AGYRS_IPC_TOKEN, undefined)
  assert.equal(isolatedEnv.AGYRS_PLUGIN_DATA, join(state, 'plugin-data'))
  assert.equal(isolatedEnv.PLUGIN_DATA, join(state, 'plugin-data'))

  await client.connect({
    command: executable,
    args: ['mcp', '--workspace', ws],
    cwd: ws,
    env: isolatedEnv,
  })
  const execRes = await call(client, 'exec', { cwd: ws, command: 'echo isolated-exec' })
  assert.equal(Boolean(execRes.isError), false, text(execRes))
  const editRes = await call(client, 'apply_edits', {
    ...editRequest(ws),
    verify: 'node -e "process.exit(0)"',
  })
  assert.equal(Boolean(editRes.isError), false, text(editRes))
  assert.equal(editRes.structuredContent?.verify_status, 'passed', text(editRes))
  await client.close()
  assert.equal(client.proc.exitCode, 0, 'MCP must shut down cleanly before checking audit files')

  assert.equal(readFileSync(join(ws, 'subject.txt'), 'utf8'), edited)
  assert.ok(readFileSync(sentinelAudit).equals(auditSentinelBytes), 'simulated host audit.jsonl was modified')
  assert.ok(readFileSync(sentinelIpc).equals(ipcSentinelBytes), 'simulated host IPC file was modified')
  const sandboxAudit = join(state, 'agyrs-shell', 'audit.jsonl')
  const records = readFileSync(sandboxAudit, 'utf8').trim().split(/\r?\n/).map(line => JSON.parse(line))
  for (const [tool, command] of [['exec', 'echo isolated-exec'], ['apply_edits.verify', 'node -e "process.exit(0)"']]) {
    assert.ok(records.some(row => row.tool === tool && row.command === command &&
      row.phase === 'finish' && row.exit_code === 0), `missing successful ${tool} audit entry: ${JSON.stringify(records)}`)
  }
})

// Phase 1 + Phase 2 black-box E2E tests

test('default profile rejects unavailable handoff and oversized timeouts before side effects', options, async t => {
  const { client, dir } = await connect(t)
  const { tools } = await client.listTools()
  for (const name of ['exec', 'exec_batch', 'apply_edits', 'rename_symbol']) {
    const tool = tools.find(entry => entry.name === name)
    assert.doesNotMatch(JSON.stringify(tool), /foreground_wait_ms|job_wait|job_list/)
    if (name.startsWith('exec')) assert.equal(tool.inputSchema.properties.timeout_ms.maximum, 120_000)
  }
  assert.match(client.instructions, /synchronously for at most 120000 ms/)
  const command = 'echo launched > launched.txt'
  for (const [name, args, field] of [
    ['exec', { command, foreground_wait_ms: 0 }, 'foreground_wait_ms'],
    ['exec', { command, timeout_ms: 120_001 }, 'timeout_ms'],
    ['exec_batch', { commands: [{ command }], foreground_wait_ms: 500 }, 'foreground_wait_ms'],
    ['exec_batch', { commands: [{ command, timeout_ms: 1000 }], timeout_ms: 120_001 }, 'timeout_ms'],
    ['exec_batch', { commands: [{ command }, { command, timeout_ms: 120_001 }] }, 'commands[1]'],
  ]) {
    const denied = await call(client, name, { cwd: dir, ...args })
    assert.equal(denied.isError, true, text(denied))
    assert.ok(text(denied).includes(field), text(denied))
  }
  for (const [name, args] of [
    ['apply_edits', editRequest(dir)],
    ['rename_symbol', { cwd: dir, path: 'subject.txt', symbol: 'original', new_name: 'edited' }],
  ]) {
    const denied = await call(client, name, { ...args, verify: command, verify_foreground_wait_ms: 5 })
    assert.equal(denied.isError, true, text(denied))
    assert.match(text(denied), /verify_foreground_wait_ms.*job_wait/)
    assert.equal(denied.structuredContent.write, 'none')
    assert.equal(denied.structuredContent.verify_status, 'skipped')
  }
  const preview = await call(client, 'apply_edits', editRequest(dir, {
    dry_run: true, verify: command, verify_foreground_wait_ms: 5,
  }))
  assert.equal(preview.isError, undefined, text(preview))
  assert.equal(preview.structuredContent.write, 'preview')
  assert.equal(existsSync(join(dir, 'launched.txt')), false)
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
  writeFileSync(join(dir, 'short.cjs'), "setTimeout(() => { console.log('sync-finished') }, 80)\n")
  const res = await shell(client, 'exec', {
    cwd: dir,
    command: 'node short.cjs',
    timeout_ms: 120_000,
  })
  assert.equal(res.timeout_ms, 120_000)
  assert.equal(res.exit_code, 0, JSON.stringify(res))
  assert.equal(res.still_running, false, JSON.stringify(res))
  assert.equal(res.job_id, undefined, JSON.stringify(res))
  assert.match(res.stdout, /sync-finished/)
})

test('compact batch failures only suggest log_read when enabled', options, async t => {
  for (const tools of ['exec_batch', 'exec_batch,log_read']) {
    const { client, dir } = await connect(t, ['--tools', tools], tmpdir(), {
      AGYRS_SHELL_STRUCTURED_CONTENT: '0', AGYRS_SHELL_COMPACT_DEFAULT: '1',
    })
    const response = await call(client, 'exec_batch', { cwd: dir, commands: [
      { command: 'echo short-failure >&2; exit 1' },
      { command: `node -e "console.log('x'.repeat(20000))"` },
    ] })
    const batch = JSON.parse(text(response))
    assert.equal(batch.ok, false)
    assert.match(batch.results[0].stderr, /short-failure/)
    assert.equal(text(response).includes('log_read'), tools.includes('log_read'))
  }
})

test('wait-only and full sessions report missing jobs without claiming completion', options, async t => {
  for (const args of [['--tools', 'exec,job_wait'], FULL_TOOLS_ARG]) {
    const { client } = await connect(t, args)
    const { tools } = await client.listTools()
    const props = tools.find(tool => tool.name === 'exec').inputSchema.properties
    assert.ok(props.foreground_wait_ms)
    if (args === FULL_TOOLS_ARG) {
      for (const name of ['apply_edits', 'rename_symbol']) {
        assert.ok(tools.find(tool => tool.name === name).inputSchema.properties.verify_foreground_wait_ms)
      }
    } else {
      assert.doesNotMatch(JSON.stringify(tools), /log_read|log_id|job_list/)
    }
    const result = await call(client, 'job_wait', { job_id: 'job-gone' })
    assert.equal(result.isError, true)
    const payload = result.structuredContent || JSON.parse(text(result))
    assert.equal(payload.error_code, 'JOB_NOT_FOUND')
    assert.equal(payload.status_known, false)
    assert.equal(payload.still_running, false)
    assert.equal(payload.hint.includes('job_list'), args === FULL_TOOLS_ARG)
  }
})

test('exec returns HOST_APPROVAL_REQUIRED for git push / rm -rf while allowing echo "git push"', options, async t => {
  const { client, dir } = await connect(t)
  mkdirSync(join(dir, 'some-dir'), { recursive: true })
  writeFileSync(join(dir, 'some-dir', 'keep.txt'), 'keep\n')

  for (const dangerous of ['git push origin main', 'rm -rf ./some-dir']) {
    const blocked = await call(client, 'exec', { cwd: dir, command: dangerous })
    assert.equal(blocked.isError, true, `${dangerous} must be blocked: ${text(blocked)}`)
    const payload = blocked.structuredContent || JSON.parse(text(blocked))
    assert.equal(payload.error_code, 'HOST_APPROVAL_REQUIRED', text(blocked))
  }
  assert.equal(readFileSync(join(dir, 'some-dir', 'keep.txt'), 'utf8'), 'keep\n')

  const allowed = await shell(client, 'exec', { cwd: dir, command: 'echo "git push"' })
  assert.equal(allowed.exit_code, 0)
  assert.match(allowed.stdout, /git push/)
})

test('execution policy distinguishes shell comments, quoted words and literal argv across entry points', options, async t => {
  const { client, dir } = await connect(t, FULL_TOOLS_ARG)
  // The missing executable exercises policy before lookup and can never contact a remote.
  const git = join(dir, 'git.exe')
  assert.equal(existsSync(git), false)
  writeFileSync(join(dir, 'echo.cjs'), 'console.log(JSON.stringify(process.argv.slice(2)))\n')

  async function checkLaunch(tool, denied, allowed, expected) {
    const request = target => tool === 'exec_batch' ? { cwd: dir, commands: [target] } : { cwd: dir, ...target }
    const result = await call(client, tool, request(denied))
    assert.equal(result.isError, true, text(result))
    const payload = result.structuredContent || JSON.parse(text(result))
    const rejection = tool === 'exec_batch' ? payload.results[0] : payload
    assert.equal(rejection.error_code, 'HOST_APPROVAL_REQUIRED', text(result))
    assert.equal(rejection.job_id, undefined, text(result))

    let output = await shell(client, tool, request(allowed))
    if (tool === 'exec_batch') output = output.results[0]
    if (tool === 'job_start') output = await shell(client, 'job_wait', { job_id: output.job_id, wait_ms: 10_000 })
    assert.equal(output.exit_code, 0, JSON.stringify(output))
    assert.deepEqual(JSON.parse(output.stdout), expected, tool)
  }

  const expected = ['git push', '#; git push', '#']
  for (const runtime of ['bash', 'pwsh']) {
    const hash = runtime === 'bash' ? '\\#' : '`#'
    const echo = `node echo.cjs "git push" '#; git push' ${hash}`
    const allowed = `${echo} # ; ./git.exe push`
    const denied = `# comment\n${echo} ; ./git.exe "push"`
    for (const tool of ['exec', 'exec_batch', 'job_start']) {
      await checkLaunch(tool, { shell: runtime, command: denied }, { shell: runtime, command: allowed }, expected)
    }

    const path = `${runtime}.txt`
    const verify = command => call(client, 'apply_edits', {
      cwd: dir, edits: [{ path, create: edited }], verify: command, verify_shell: runtime, rollback_on_verify_fail: true,
    })
    const blocked = await verify(denied)
    assert.equal(blocked.isError, true, text(blocked))
    assert.match(text(blocked), /HOST_APPROVAL_REQUIRED/)
    assert.equal(blocked.structuredContent.verify_status, 'failed', text(blocked))
    assert.equal(blocked.structuredContent.rollback, 'completed', text(blocked))
    assert.equal(existsSync(join(dir, path)), false)
    const passed = await verify(allowed)
    assert.equal(Boolean(passed.isError), false, text(passed))
    assert.equal(passed.structuredContent.verify_status, 'passed', text(passed))
    assert.ok(text(passed).includes(JSON.stringify(expected)), text(passed))
    assert.equal(readFileSync(join(dir, path), 'utf8'), edited)
  }

  const literal = [...expected, '"quoted"; #', 'two words']
  for (const tool of ['exec', 'exec_batch']) {
    await checkLaunch(tool, { program: git, args: ['push', '# argument'] },
      { program: process.execPath, args: ['echo.cjs', ...literal] }, literal)
  }
})

test('SessionStart IPC RegisterSession seeds omitted cwd for modern 2026 stateless exec', options, async t => {
  const clientCwd = mkdtempSync(join(tmpdir(), 'agyrs-ss-decoy-'))
  const ws = mkdtempSync(join(tmpdir(), 'agyrs-ss-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-ss-state-'))
  writeFileSync(join(ws, 'README.md'), '# session start ws\n')
  const client = new NativeStdioMcpClient({ name: 'session-start-2026', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(clientCwd, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(ws, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })

  const isoEnv = buildIsolatedEnv(state, {
    AGYRS_SHELL_REQUIRE_CWD: '1',
    AGYRS_SHELL_STRUCTURED_CONTENT: '1',
    AGYRS_SHELL_COMPACT_DEFAULT: '0',
    AGYRS_NO_IPC: '0',
  })
  await client.connect({
    command: executable,
    args: ['mcp', '--ipc'],
    cwd: clientCwd,
    env: isoEnv,
  })
  const discPath = join(state, 'ipc', `session-${client.proc.pid}.json`)
  await until(() => existsSync(discPath), 5000, 'missing IPC discovery file')

  const meta2026 = { 'io.modelcontextprotocol/protocolVersion': '2026-07-28' }
  const before = await client.request('tools/call', {
    name: 'exec',
    arguments: { command: 'echo no-cwd' },
    _meta: meta2026,
  })
  assert.equal(before.isError, true, text(before))
  const beforeJson = before.structuredContent || JSON.parse(text(before))
  assert.equal(beforeJson.error_code, 'CWD_REQUIRED', text(before))

  const hookRes = spawnSync(executable, ['session-start'], {
    cwd: ws,
    input: JSON.stringify({ cwd: ws, workspacePaths: [ws], conversationId: 'conv-ss-2026' }),
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
  })
  assert.equal(hookRes.status, 0, hookRes.stderr)

  const after = await client.request('tools/call', {
    name: 'exec',
    arguments: { command: 'node -e "console.log(process.cwd())"' },
    _meta: meta2026,
  })
  assert.equal(Boolean(after.isError), false, text(after))
  const afterJson = after.structuredContent || JSON.parse(text(after))
  assert.equal(afterJson.exit_code, 0)
  const actualCwd = realpathSync.native(afterJson.stdout.trim()).toLowerCase()
  const expectedCwd = realpathSync.native(ws).toLowerCase()
  assert.equal(actualCwd, expectedCwd)
})

test('batch_search type fuzzy matches paths and rejects unsupported text-only options', options, async t => {
  const { client, dir } = await connect(t)
  mkdirSync(join(dir, 'src', 'auth'), { recursive: true })
  mkdirSync(join(dir, 'src', 'billing'), { recursive: true })
  writeFileSync(join(dir, 'src', 'auth', 'login_handler.ts'), 'export function handleUserLogin() {}\n')
  writeFileSync(join(dir, 'src', 'billing', 'invoice_service.ts'), 'export function issueInvoice() {}\n')

  const ok = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'fuzzy', pattern: 'lgn_hndlr' }],
  })
  assert.equal(Boolean(ok.isError), false, text(ok))
  assert.match(text(ok), /src\/auth\/login_handler\.ts/)
  assert.doesNotMatch(text(ok), /invoice_service\.ts/)

  for (const invalidOpt of [{ context_lines: 2 }, { case_sensitive: true }]) {
    const bad = await call(client, 'batch_search', {
      cwd: dir,
      queries: [{ type: 'fuzzy', pattern: 'lgn', ...invalidOpt }],
    })
    assert.equal(bad.isError, true, text(bad))
    assert.match(text(bad), /Parameter\(s\) not supported for type: "fuzzy" queries/)
  }
})

test('exec preserves source assignments and inherited fixture values in output', options, async t => {
  const fixture = 'sample-output-marker'
  const { client, dir } = await connect(t, [], tmpdir(), {
    AGYRS_SHELL_SCRUB_ENV: '0',
    AGYRS_SHELL_REDACT_OUTPUT: '1',
    MY_API_TOKEN: fixture,
  })
  const source = 'let secret_key = config.key;'
  writeFileSync(join(dir, 'emit-source.cjs'), [
    `process.stdout.write(${JSON.stringify(source)})`,
    'process.stderr.write(process.env.MY_API_TOKEN)',
  ].join('\n'))
  const res = await shell(client, 'exec', {
    cwd: dir,
    command: 'node emit-source.cjs',
  })
  assert.equal(res.exit_code, 0)
  assert.equal(res.stdout, source)
  assert.equal(res.stderr, fixture)
})
