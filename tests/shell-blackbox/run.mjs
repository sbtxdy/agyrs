// End-to-end blackbox verification of the Windows terminal tools through the unified Rust binary
// driven by a zero-dependency native Node stdio JSON-RPC 2.0 MCP client.
// Run: node --test tests/shell-blackbox/run.mjs
import test from 'node:test'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { NativeStdioMcpClient } from './client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { createServer } from 'node:net'
import { copyFileSync, existsSync, mkdtempSync, openSync, closeSync, rmSync, writeFileSync, mkdirSync, symlinkSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = resolve(here, '..', '..')
const binPath = process.env.AGYRS_SHELL_BIN || join(repoRoot, 'target', 'debug', 'agyrs.exe')
assert.ok(existsSync(binPath), `Missing compiled binary at ${binPath}. Run cargo build first.`)

const shellNames = 'exec,exec_batch,job_start,log_read,job_wait,job_list,job_kill'
const shellSurface = ['--tools', shellNames, '--eager-tools', 'exec,exec_batch,log_read']
function shellProfile(args = []) {
  return ['--profile', 'shell', ...(args.length ? args : shellSurface)]
}

const LIST_ROOTS_METHOD = 'roots/list'

const tempRoot = mkdtempSync(join(tmpdir(), 'gbm-rs-blackbox-'))
const auditHome = join(tempRoot, 'localappdata')
mkdirSync(auditHome, { recursive: true })

function diagnostic(args, extraEnv = {}) {
  const result = spawnSync(binPath, [...args, '--json'], {
    encoding: 'utf8', windowsHide: true, cwd: repoRoot, timeout: 30_000,
    env: buildIsolatedEnv(auditHome, { AGYRS_SHELL_COMPACT_DEFAULT: '0', ...extraEnv }),
  })
  assert.equal(result.status, 0, result.stderr || result.stdout)
  return JSON.parse(result.stdout)
}

async function openClient(extraEnv = {}, clientOpts = {}, extraArgs = []) {
  const env = buildIsolatedEnv(auditHome, extraEnv)
  const client = new NativeStdioMcpClient({ name: 'agyrs-shell-blackbox', version: '1.0.0' }, clientOpts)
  await client.connect({ command: binPath, args: shellProfile(extraArgs), cwd: repoRoot, env })
  const call = async (name, args = {}, reqOpts = {}) => {
    const res = await client.callTool({ name, arguments: args }, undefined, reqOpts)
    const text = res.content?.[0]?.text ?? ''
    let parsed = null
    try { parsed = JSON.parse(text) } catch { /* non-JSON tool error text */ }
    return { raw: res, text, json: parsed }
  }
  return { client, call, close: () => client.close() }
}

async function waitForLog(session, jobId, matcher, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs
  let latest = null
  while (Date.now() < deadline) {
    latest = await session.call('log_read', { job_id: jobId, options: { tail_bytes: 65536 } })
    const stdout = latest.json?.stdout || ''
    if (matcher.test(stdout)) return latest
    await new Promise(resolve => setTimeout(resolve, 50))
  }
  throw new Error(`timed out waiting for ${matcher} in ${JSON.stringify(latest?.json)}`)
}

test.after(() => {
  try { rmSync(tempRoot, { recursive: true, force: true }) } catch { /* best-effort cleanup */ }
})

test('1. MCP stdio handshake, 7 tools, eager _meta, inline schemas, and prompt', async () => {
  const session = await openClient()
  try {
    const info = session.client.getServerVersion()
    assert.equal(info?.name, 'agyrs')
    const instructions = session.client.getInstructions() || ''
    assert.match(instructions, /Windows native shell/)
    assert.doesNotMatch(instructions, /default shell/i)

    const { tools } = await session.client.listTools()
    const names = tools.map(t => t.name)
    assert.deepEqual(names, [
      'exec', 'exec_batch', 'job_start',
      'log_read', 'job_wait', 'job_list', 'job_kill',
    ])
    const eager = tools.filter(t => t._meta?.['anthropic/alwaysLoad'] === true).map(t => t.name)
    assert.deepEqual(eager, ['exec', 'exec_batch', 'log_read'])
    for (const tool of tools) {
      assert.equal(tool.outputSchema, undefined, `${tool.name} must not declare outputSchema`)
      const serialized = JSON.stringify(tool.inputSchema)
      assert.ok(!serialized.includes('"$ref"') && !serialized.includes('"$defs"'), `${tool.name} schema must be inline`)
    }

    const { prompts } = await session.client.listPrompts()
    assert.ok(prompts.some(p => p.name === 'agyrs-edit-shell-guide'))
    const guide = await session.client.getPrompt({ name: 'agyrs-edit-shell-guide' })
    assert.match(guide.messages[0].content.text, /^# agyrs-edit-shell/)
  } finally {
    await session.close()
  }
})

test('2. Strict protocol validation rejects unknown/removed fields, oversized stdin, bad regex, and retired tools', async () => {
  const session = await openClient()
  try {
    const unknown = await session.call('exec', { command: 'true', unexpected_key: 1 })
    assert.equal(unknown.raw.isError, true)
    assert.match(unknown.text, /-32602/)

    const removedReqId = await session.call('exec', { command: 'true', request_id: 'legacy-key' })
    assert.equal(removedReqId.raw.isError, true)
    assert.match(removedReqId.text, /-32602/)

    const removedCompact = await session.call('exec', { command: 'true', options: { compact_mode: 'verify' } })
    assert.equal(removedCompact.raw.isError, true)
    assert.match(removedCompact.text, /-32602/)

    const oversized = await session.call('exec', { command: 'true', stdin: '中'.repeat(349526) })
    assert.equal(oversized.raw.isError, true)

    const badRegex = await session.call('exec', {
      command: 'echo hi',
      options: { filter_regex: '[' },
    })
    assert.equal(badRegex.raw.isError, true)

    for (const [name, args] of [
      ['exec', { command: 'true', compact: false }],
      ['exec', { command: 'true', options: { stdout_encoding: 'utf-16le' } }],
      ['job_start', { command: 'true', options: { stderr_encoding: 'gb18030' } }],
      ['exec_batch', { commands: [{ command: 'true', options: { stdout_encoding: 'utf-16le' } }] }],
      ['job_wait', { job_id: 'unused', legacy_cursor: 0 }],
      ['job_wait', { job_id: 'unused', ready: {} }],
      ['job_wait', { job_ids: ['unused'], ready: {} }],
      ['job_wait', { job_ids: ['unused'], ready: { port: null } }],
      ['log_read', { log_id: 'unused', options: { encoding: 'latin1' } }],
      ['job_list', { page_size: 1 }],
    ]) {
      const denied = await session.call(name, args)
      assert.equal(denied.raw.isError, true, JSON.stringify({ name, args }))
      assert.match(denied.text, /-32602/)
    }

    const marker = join(tempRoot, 'batch-started')
    const probe = { program: process.execPath, args: ['-e', 'require("node:fs").writeFileSync(process.argv[1], "started")', marker] }
    const rejected = await session.call('exec_batch', {
      cwd: repoRoot, commands: [
        probe,
        { command: 'echo PRIVATE_COMMAND', stdin: 'PRIVATE_STDIN' },
        { command: 'true', options: { max_output_bytes: 'PRIVATE_VALUE' } },
      ],
    })
    assert.equal(rejected.raw.isError, true)
    assert.match(rejected.text, /-32602.*exec_batch.*commands\[2\]\.options\.max_output_bytes.*integer.*string/)
    assert.doesNotMatch(JSON.stringify(rejected.raw), /PRIVATE_/)
    assert.equal(existsSync(marker), false, 'invalid batch must not start its first command')

    const accepted = await session.call('exec_batch', {
      cwd: repoRoot, commands: [{ command: 'echo first && echo last', options: { tail_lines: 1 } }, probe],
    })
    assert.equal(accepted.json.ok, true, accepted.text)
    assert.ok(existsSync(marker), 'the same probe should run in a valid batch')
    assert.equal(accepted.json.results[0].exit_code, 0, accepted.text)
    assert.match(accepted.text, /last/)
    const validWaitCursor = await session.call('job_wait', { job_id: 'unused', offset_bytes: 0 })
    assert.equal(validWaitCursor.raw.isError, true)
    assert.doesNotMatch(validWaitCursor.text, /-32602/)
    assert.equal(JSON.parse(validWaitCursor.text).error_code, 'JOB_NOT_FOUND')

    for (const args of [['doctor', '--which', '   '], ['doctor', '--which-shell', 'pwsh']]) {
      const result = spawnSync(binPath, args, {
        encoding: 'utf8',
        windowsHide: true,
        timeout: 5_000,
        env: buildIsolatedEnv(auditHome),
      })
      assert.equal(result.status, 1, result.stderr)
      assert.match(result.stderr, /--which/)
    }

    for (const host of [['--host', 'codex'], ['--host=codex'], ['--host', ' Codex '], ['--host=CODEX']]) {
      const result = spawnSync(binPath, ['doctor', ...host, '--performance', '--json'], {
        encoding: 'utf8', windowsHide: true, timeout: 5_000, env: buildIsolatedEnv(auditHome),
      })
      assert.equal(result.status, 1, result.stderr)
      assert.match(JSON.parse(result.stdout).error, /retired.*antigravity/)
    }

    const retiredHints = {
      doctor: /agyrs doctor --json/,
      port_listeners: /agyrs port-listeners/,
      file_locks: /agyrs file-locks/,
    }
    for (const retiredTool of ['job_output', 'request_status', 'doctor', 'port_listeners', 'file_locks']) {
      const retired = await session.call(retiredTool, {})
      assert.equal(retired.raw.isError, true)
      assert.match(retired.text, /-32602/)
      if (retiredHints[retiredTool]) {
        assert.match(retired.text, retiredHints[retiredTool])
      }
    }
  } finally {
    await session.close()
  }
})

test('3. Bash, PowerShell 7, and Python runtimes with UTF-8 stdin, cmd switch warning, and failure hint', async () => {
  const session = await openClient()
  try {
    const stdinText = "中文测试\n'\"$x\0END"
    const bashRes = await session.call('exec', {
      cwd: repoRoot,
      command: 'cat',
      stdin: stdinText,
    })
    assert.equal(bashRes.raw.isError, undefined)
    assert.equal(bashRes.json.exit_code, 0)
    assert.equal(bashRes.json.stdout, stdinText)

    const bigEarly = await session.call('exec', { cwd: repoRoot, command: 'exit 0', stdin: 'x'.repeat(1048576) })
    assert.equal(bigEarly.json.exit_code, 0)

    const warned = await session.call('exec', { cwd: repoRoot, command: 'cmd //c echo ok' })
    assert.ok(warned.json.warnings?.some(w => w.includes('cmd /c')))

    const unc = await session.call('exec', {
      cwd: repoRoot,
      command: "printf '%s' '\\\\server\\share' 'D:\\\\agyrs-shell'",
    })
    assert.equal(unc.json.exit_code, 0)
    assert.equal(unc.json.stdout, '\\\\server\\shareD:\\\\agyrs-shell')

    const patchFail = await session.call('exec', { cwd: repoRoot, command: 'apply_patch' })
    assert.equal(patchFail.json.exit_code, 127)
    assert.match(patchFail.json.hint || '', /git apply|file editing/i)

    const pwshRes = await session.call('exec', {
      cwd: repoRoot,
      shell: 'pwsh',
      command: 'begin { "ok" } clean { throw "boom" }',
    })
    assert.equal(pwshRes.json.exit_code, 1)

    const pyRes = await session.call('exec', {
      cwd: repoRoot,
      shell: 'python',
      command: 'print("中文🚀ok")',
    })
    assert.equal(pyRes.json.exit_code, 0)
    assert.equal(pyRes.json.stdout.trim(), '中文🚀ok')
  } finally {
    await session.close()
  }
})

test('4. Credential scrubbing (AGYRS_SHELL_SCRUB_ENV=1) filters secrets and preserves public config names', async () => {
  const scrubEnv = {
    AGYRS_SHELL_SCRUB_ENV: '1',
    AGYRS_SHELL_PRESERVE_ENV: '',
    DOCKER_AUTH_CONFIG: 'secret-docker-val',
    SESSION_COOKIE: 'secret-cookie-val',
    COOKIE_DOMAIN: 'public.example',
    TOKEN_EXPIRES_IN: '3600',
    TOKEN_TYPE: 'Bearer',
    AWS_DEFAULT_OUTPUT: 'json',
  }
  const session = await openClient(scrubEnv)
  try {
    const check = await session.call('exec', {
      cwd: repoRoot,
      command: '[[ ! -v DOCKER_AUTH_CONFIG && ! -v SESSION_COOKIE && "$COOKIE_DOMAIN" == public.example && "$TOKEN_EXPIRES_IN/$TOKEN_TYPE/$AWS_DEFAULT_OUTPUT" == 3600/Bearer/json ]]',
    })
    assert.equal(check.json.exit_code, 0, JSON.stringify(check.json))

    const doc = diagnostic(['doctor', '--cwd', repoRoot], scrubEnv)
    assert.ok(doc.scrubbed_credentials.includes('DOCKER_AUTH_CONFIG'))
    assert.ok(doc.scrubbed_credentials.includes('SESSION_COOKIE'))
    assert.doesNotMatch(JSON.stringify(doc), /secret-docker-val|secret-cookie-val/)
  } finally {
    await session.close()
  }
})

test('5. 4 KiB compact screen retention, read_hint paging, and clippedLineStart head jump', async () => {
  const session = await openClient({
    AGYRS_SHELL_COMPACT_DEFAULT: '1',
    AGYRS_SHELL_STRUCTURED_CONTENT: '0',
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '4096',
  })
  try {
    const longOut = await session.call('exec', {
      cwd: repoRoot,
      command: 'python -c "print(\'LINE:\' + \'A\'*4500)"',
    })
    assert.equal(longOut.raw.structuredContent, undefined, 'structuredContent must be omitted when =0')
    assert.ok(longOut.json.log_id, 'overflow must retain log_id')
    assert.ok(longOut.json.read_hint, 'overflow must attach read_hint')

    let offset = 0
    let rebuilt = ''
    for (let i = 0; i < 16; i++) {
      const page = await session.call('log_read', {
        log_id: longOut.json.log_id,
        stream: 'stdout',
        offset_bytes: offset,
        options: { tail_bytes: 1024 },
      })
      rebuilt += page.json.stdout || ''
      if (page.json.next_offset === undefined || page.json.next_offset === offset) break
      offset = page.json.next_offset
    }
    assert.ok(rebuilt.includes('LINE:' + 'A'.repeat(4500)), `rebuilt len=${rebuilt.length}`)

    const job = await session.call('job_start', {
      cwd: repoRoot,
      command: 'python -c "print(\'PREFIX_START_\' + \'X\'*120 + \'_MATCH_END\')"',
    })
    await session.call('job_wait', { job_id: job.json.job_id, wait_ms: 5000 })
    const tailHit = await session.call('log_read', {
      job_id: job.json.job_id,
      options: { filter_regex: 'MATCH_END', tail_bytes: 32 },
    })
    assert.ok(tailHit.json.read_hint, 'tail clip of matching line must attach read_hint')
    assert.equal(tailHit.json.complete, false)
    assert.equal(tailHit.json.cursor.arguments.offset_bytes, 0)
    const replay = await session.call(tailHit.json.cursor.tool, tailHit.json.cursor.arguments)
    assert.match(replay.json.stdout, /PREFIX_START_X{120}_MATCH_END/)
    assert.equal(replay.json.complete, true)
    assert.match(tailHit.json.read_hint, /"offset_bytes":0/, `expected line-start offset 0 in ${tailHit.json.read_hint}`)
  } finally {
    await session.close()
  }
})

test('Running compact snapshot retains late stderr on cursor replay', async () => {
  const session = await openClient({
    AGYRS_MAX_INLINE_BYTES: '4096', AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '16384',
    AGYRS_SHELL_COMPACT_DEFAULT: '1', AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  })
  const signal = join(tempRoot, 'release-stderr')
  try {
    const job = await session.call('exec', {
      foreground_wait_ms: 100, timeout_ms: 20000,
      cwd: repoRoot, program: process.execPath, args: ['-e', `
        process.stdout.write('X'.repeat(9000) + 'ready\\n')
        const timer = setInterval(() => {
          if (require('node:fs').existsSync(${JSON.stringify(signal)})) {
            clearInterval(timer)
            process.stderr.write('late error\\n')
          }
        }, 25)`],
    })
    assert.ok(job.json?.job_id, job.text)
    const { job_id } = job.json
    await waitForLog(session, job_id, /ready\n/)
    const snapshot = await session.call('log_read', { job_id, stream: 'both', options: { tail_bytes: 10000 } })
    const { cursor, read_hint } = snapshot.json
    assert.deepEqual(cursor.arguments, JSON.parse(read_hint.slice('log_read '.length)))
    assert.equal(cursor.arguments.stderr_offset_bytes, 0)
    writeFileSync(signal, '')
    const ended = await session.call('job_wait', { job_id, wait_ms: 5000, include_output: false })
    assert.equal(ended.json.exit_code, 0)
    const replay = await session.call(cursor.tool, cursor.arguments)
    assert.equal(replay.json.stderr, 'late error\n')
  } finally {
    await session.close()
  }
})

test('Compact snapshots replay fitted tail lines and bytes through the advertised cursor', async () => {
  const env = {
    AGYRS_HOST_PROFILE: 'antigravity',
    AGYRS_MAX_INLINE_BYTES: '4096',
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '16384',
    AGYRS_SHELL_COMPACT_DEFAULT: '1',
    AGYRS_SHELL_STRUCTURED_CONTENT: '0',
  }
  const session = await openClient(env)
  try {
    const line = 'X'.repeat(99) + '\n'
    const output = line.repeat(90)
    const result = await session.call('exec', {
      cwd: repoRoot, program: process.execPath, args: ['-e', `process.stdout.write(${JSON.stringify(line)}.repeat(90))`],
    })
    assert.equal(result.raw.structuredContent, undefined)
    assert.ok(Buffer.byteLength(result.text) <= 4096)
    assert.ok(result.json.log_id, result.text)
    for (const options of [{ tail_lines: 90 }, { tail_bytes: 9000 }]) {
      const snapshot = await session.call('log_read', { log_id: result.json.log_id, stream: 'stdout', options })
      assert.ok(Buffer.byteLength(snapshot.text) <= 4096)
      assert.equal(snapshot.json.complete, false)
      const { cursor, read_hint, remaining } = snapshot.json
      assert.equal(cursor.tool, 'log_read')
      assert.deepEqual(cursor.arguments, JSON.parse(read_hint.slice('log_read '.length)))
      assert.equal(cursor.arguments.offset_bytes, 0)
      assert.ok(cursor.arguments.options.tail_bytes < 4096)
      assert.equal(remaining, output.length)
      let page = snapshot.json
      let rebuilt = ''
      for (let index = 0; page.cursor && index < 10; index++) {
        const replay = await session.call(page.cursor.tool, page.cursor.arguments)
        assert.ok(Buffer.byteLength(replay.text) <= 4096)
        page = replay.json
        rebuilt += page.stdout
        assert.equal(page.remaining, output.length - rebuilt.length)
      }
      assert.equal(page.complete, true)
      assert.equal(rebuilt, output)
    }
  } finally {
    await session.close()
  }
  const structured = await openClient({ ...env, AGYRS_SHELL_STRUCTURED_CONTENT: '1' })
  try {
    const output = await structured.call('exec', { cwd: repoRoot, command: 'echo structured' })
    assert.deepEqual(output.raw.structuredContent, output.json)
  } finally {
    await structured.close()
  }
})

test('6. exec_batch concurrency, fail_fast, omit_passing_output, and handoff', async () => {
  const session = await openClient({
    AGYRS_SHELL_COMPACT_DEFAULT: '1',
    AGYRS_SHELL_STRUCTURED_CONTENT: '0',
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '4096',
  })
  try {
    const batch = await session.call('exec_batch', {
      cwd: repoRoot,
      concurrency: 2,
      omit_passing_output: true,
      commands: [
        { name: 'pass-a', command: 'echo alpha-ok' },
        { name: 'fail-b', command: 'echo err-boom >&2; exit 7' },
        { name: 'pass-c', command: 'echo gamma-ok' },
      ],
    })
    assert.equal(batch.json.ok, false)
    assert.equal(batch.json.succeeded, 2)
    assert.equal(batch.json.failed, 1)
    assert.equal(batch.json.failure_summary.length, 1)
    assert.equal(batch.json.failure_summary[0].index, 1)
    assert.equal(batch.json.failure_summary[0].exit_code, 7)
    assert.equal(batch.json.results[0].stdout, undefined, 'passing output should be omitted')
    assert.ok(batch.json.results[0].log_id, 'omitted passing item with output must retain log_id')
    assert.equal(batch.json.results[0].read_hint, undefined, 'untruncated omitted passing item should omit read_hint')
    const recovered = await session.call('log_read', { log_id: batch.json.results[0].log_id })
    assert.match(recovered.json.stdout || '', /alpha-ok/)

    // fail_fast skips undispatched items with BATCH_FAIL_FAST
    const ff = await session.call('exec_batch', {
      cwd: repoRoot,
      concurrency: 1,
      fail_fast: true,
      commands: [
        { name: 'first-fail', command: 'exit 3' },
        { name: 'skipped', command: 'echo should-not-run' },
      ],
    })
    assert.equal(ff.json.failed, 1)
    assert.equal(ff.json.not_started, 1)
    assert.deepEqual(ff.json.not_started_summary, [{ index: 1, error_code: 'BATCH_FAIL_FAST' }])

    // Batch handoff on 4 KiB compact screen retains success_log_summary when overflowing screen budget
    const hb = await session.call('exec_batch', {
      cwd: repoRoot,
      foreground_wait_ms: 400,
      commands: [
        { name: 'fast', command: 'python -c "print(\'FAST_\' + \'A\'*4500)"' },
        { name: 'slow', command: 'sleep 1.2; echo slow-done' },
      ],
    })
    assert.equal(hb.json.handed_off, 1)
    assert.ok(hb.json.success_log_summary?.some(r => r.index === 0 && r.log_id), JSON.stringify(hb.json))
    const handoffJobId = hb.json.handoff_summary[0].job_id
    const waited = await session.call('job_wait', { job_id: handoffJobId, wait_ms: 5000 })
    assert.equal(waited.json.status, 'exited')
    assert.match(waited.json.stdout || '', /slow-done/)
  } finally {
    await session.close()
  }
})

test('7. Background job ready.port ownership, strict readiness validation, merged stream validation, and job_kill', async () => {
  const session = await openClient()
  const foreignServer = createServer(s => s.end())
  await new Promise(r => foreignServer.listen(0, '127.0.0.1', r))
  const foreignPort = foreignServer.address().port
  try {
    const merged = await session.call('job_start', {
      cwd: repoRoot,
      command: 'echo ready-marker; sleep 5',
      options: { merge_stderr: true },
    })
    const badStderr = await session.call('log_read', { job_id: merged.json.job_id, stream: 'stderr' })
    assert.equal(badStderr.raw.isError, true)
    assert.match(badStderr.text, /-32602/)

    const retiredText = await session.call('job_wait', {
      job_id: merged.json.job_id,
      wait_ms: 4000,
      ready: { text: 'ready-marker', stream: 'stdout' },
    })
    assert.equal(retiredText.raw.isError, true)
    assert.match(retiredText.text, /-32602/)

    const foreignCheck = await session.call('job_wait', {
      job_id: merged.json.job_id,
      wait_ms: 600,
      ready: { port: foreignPort },
      include_output: false,
    })
    assert.notEqual(foreignCheck.json.wait_reason, 'listening')
    assert.equal(foreignCheck.json.owner_pid, process.pid)
    assert.equal(foreignCheck.json.owned_by_job, false)

    const ownPortSrv = createServer(s => s.end())
    await new Promise(r => ownPortSrv.listen(0, '127.0.0.1', r))
    const freePort = ownPortSrv.address().port
    await new Promise(r => ownPortSrv.close(r))

    const srvJob = await session.call('job_start', {
      cwd: repoRoot,
      shell: 'python',
      command: `import socket, time\ns = socket.socket()\ns.bind(('127.0.0.1', ${freePort}))\ns.listen(1)\ntime.sleep(10)`,
      ready: { port: freePort, wait_ms: 5000 },
    })
    assert.equal(srvJob.json.wait_reason, 'listening', JSON.stringify(srvJob.json))
    assert.equal(srvJob.json.owned_by_job, true)

    const killed = await session.call('job_kill', {
      job_ids: [merged.json.job_id, srvJob.json.job_id],
      discard: true,
    })
    assert.equal(killed.json.ok, true)
    assert.equal(killed.json.results.length, 2)
  } finally {
    await new Promise(r => foreignServer.close(r))
    await session.close()
  }
})

test('8. Native diagnostic CLI reports Bash, port listeners, excluded ranges, and file owners', async () => {
  const srv = createServer(s => s.end())
  await new Promise(r => srv.listen(0, '127.0.0.1', r))
  const port = srv.address().port
  const lockFile = join(tempRoot, 'held-file.txt')
  writeFileSync(lockFile, 'locked-content')
  const fd = openSync(lockFile, 'r+')
  try {
    const doc = diagnostic(['doctor', '--cwd', repoRoot, '--which', 'git'])
    assert.equal(doc.ok, true)
    assert.ok(doc.bash_version)
    assert.equal(doc.windows.job_object.ok, true)
    assert.ok(doc.which.selected_path)
    assert.ok(doc.available_tools.includes('git'))

    const pl = diagnostic(['port-listeners', String(port), '--check-excluded'])
    assert.equal(pl.ok, true)
    assert.ok(pl.port_listeners.listeners.some(l => l.pid === process.pid))
    assert.ok(Array.isArray(pl.excluded_ranges))

    const fl = diagnostic(['file-locks', lockFile])
    assert.equal(fl.ok, true)
    assert.ok(fl.owners.some(o => o.pid === process.pid), JSON.stringify(fl))
  } finally {
    closeSync(fd)
    await new Promise(r => srv.close(r))
  }
})

test('9. MCP roots/list workspace resolution and notifications/cancelled handoff', async () => {
  let rootDir = join(tempRoot, 'ws-a')
  const rootDirB = join(tempRoot, 'ws-b')
  mkdirSync(rootDir, { recursive: true })
  mkdirSync(rootDirB, { recursive: true })

  const session = await openClient({}, { capabilities: { roots: { listChanged: true } } })
  session.client.setRequestHandler(LIST_ROOTS_METHOD, async () => ({
    roots: [{ uri: pathToFileURL(rootDir).href, name: 'ws' }],
  }))
  try {
    const first = await session.call('exec', { command: 'pwd -W' })
    assert.equal(first.json.exit_code, 0)
    assert.ok(first.json.stdout.toLowerCase().includes('ws-a'), first.json.stdout)

    rootDir = rootDirB
    await session.client.notification({ method: 'notifications/roots/list_changed' })
    const second = await session.call('exec', { command: 'pwd -W' })
    assert.equal(second.json.exit_code, 0)
    assert.ok(second.json.stdout.toLowerCase().includes('ws-b'), second.json.stdout)

    const ac = new AbortController()
    setTimeout(() => ac.abort(), 300)
    await assert.rejects(
      () => session.client.callTool(
        { name: 'exec', arguments: { cwd: repoRoot, command: 'sleep 10' } },
        undefined,
        { signal: ac.signal },
      ),
    )
    let handedOffJobId = null
    for (let i = 0; i < 20; i++) {
      const list = await session.call('job_list', { status: 'running' })
      if (list.json.jobs?.length > 0) {
        handedOffJobId = list.json.jobs[0].job_id
        break
      }
      await new Promise(r => setTimeout(r, 150))
    }
    assert.ok(handedOffJobId, 'expected running job in job_list after cancel handoff')
    await session.call('job_kill', { job_id: handedOffJobId, discard: true })
  } finally {
    await session.close()
  }
})

test('11. Client disconnect cleanly terminates owned background process tree', async () => {
  const session = await openClient()
  const job = await session.call('job_start', {
    cwd: repoRoot,
    shell: 'python',
    command: 'import os, time; print(os.getpid(), flush=True); time.sleep(30)',
  })
  const snap = await waitForLog(session, job.json.job_id, /\d+\r?\n/)
  const childPid = Number((snap.json.stdout || '').trim())
  assert.ok(childPid > 0, `expected valid child PID, got ${snap.json.stdout}`)

  await session.close()
  let alive = true
  for (let i = 0; i < 20; i++) {
    try { process.kill(childPid, 0) } catch { alive = false; break }
    await new Promise(r => setTimeout(r, 150))
  }
  assert.equal(alive, false, `background child PID ${childPid} survived MCP disconnect`)
})

test('12. Native Windows job_kill graceful_ms delivers CTRL_BREAK_EVENT and escalates to forced when ignored', async () => {
  const session = await openClient()
  try {
    // 1) Process handling SIGBREAK (CTRL_BREAK_EVENT) flushes cleanup output and exits gracefully.
    const gracefulJob = await session.call('job_start', {
      cwd: repoRoot,
      shell: 'python',
      command: [
        'import signal, sys, time',
        'def on_break(_sig, _frame):',
        '    print("win-grace-cleanup", flush=True)',
        '    sys.exit(0)',
        'signal.signal(signal.SIGBREAK, on_break)',
        'print("win-grace-ready", flush=True)',
        'while True:',
        '    time.sleep(0.05)',
      ].join('\n'),
    })
    await waitForLog(session, gracefulJob.json.job_id, /win-grace-ready/)

    const stopGraceful = await session.call('job_kill', {
      job_id: gracefulJob.json.job_id,
      graceful_ms: 4000,
    })
    assert.equal(stopGraceful.json.stop_method, 'graceful', JSON.stringify(stopGraceful.json))

    const finalLog = await session.call('log_read', { job_id: gracefulJob.json.job_id })
    assert.match(finalLog.json.stdout || '', /win-grace-cleanup/, JSON.stringify(finalLog.json))

    // 2) Process ignoring SIGBREAK escalates to forced TerminateJobObject after graceful_ms expires.
    const stubbornJob = await session.call('job_start', {
      cwd: repoRoot,
      shell: 'python',
      command: [
        'import os, signal, time',
        'signal.signal(signal.SIGBREAK, signal.SIG_IGN)',
        'print(f"STUBBORN_PID={os.getpid()}", flush=True)',
        'while True:',
        '    time.sleep(0.05)',
      ].join('\n'),
    })
    const stubbornLog = await waitForLog(session, stubbornJob.json.job_id, /STUBBORN_PID=/)
    const pidMatch = /STUBBORN_PID=(\d+)/.exec(stubbornLog.json.stdout || '')
    assert.ok(pidMatch, `expected stubborn PID in stdout: ${JSON.stringify(stubbornLog.json)}`)
    const stubbornPid = Number(pidMatch[1])

    const stopForced = await session.call('job_kill', {
      job_id: stubbornJob.json.job_id,
      graceful_ms: 350,
      discard: true,
    })
    assert.equal(stopForced.json.stop_method, 'forced', JSON.stringify(stopForced.json))

    let alive = true
    for (let i = 0; i < 20; i++) {
      try { process.kill(stubbornPid, 0) } catch { alive = false; break }
      await new Promise(r => setTimeout(r, 100))
    }
    assert.equal(alive, false, `stubborn PID ${stubbornPid} survived forced escalation`)
  } finally {
    await session.close()
  }
})

for (const { cause, firstGrace = 4500, retryGrace } of [
  { cause: 'timeout' },
  { cause: 'kill' },
  { cause: 'kill', firstGrace: 3300, retryGrace: 100 },
  { cause: 'shutdown' },
]) {
  const scenario = retryGrace ? 'shorter grace' : cause
  test(`job_kill graceful wait yields to ${scenario}`, async () => {
    const session = await openClient()
    const marker = join(tempRoot, `survived-${scenario}`)
    try {
      const started = await session.call('job_start', {
        cwd: repoRoot,
        shell: 'python',
        ...(cause === 'timeout' ? { timeout_ms: 2000 } : {}),
        command: [
          'import pathlib, signal, time',
          'def stubborn(*args):',
          '    print("in-grace", flush=True)',
          '    time.sleep(3)',
          `    pathlib.Path(${JSON.stringify(marker)}).touch()`,
          'signal.signal(signal.SIGBREAK, stubborn)',
          'print("can-stop", flush=True)',
          'while True: time.sleep(0.05)',
        ].join('\n'),
      })
      assert.ok(started.json?.job_id, started.text)
      const { job_id } = started.json
      await waitForLog(session, job_id, /can-stop/)
      const stopping = session.call('job_kill', { job_id, graceful_ms: firstGrace })
      // Wait for the signal handler, so the urgent stop cannot win by simply arriving first.
      await waitForLog(session, job_id, /in-grace/)
      if (cause === 'shutdown') {
        await Promise.all([session.close(), stopping.catch(error => {
          // EOF may prevent delivery of the stop reply.
          assert.match(error.message, /MCP server exited \(code=0,/)
        })])
        assert.equal(session.client.proc.exitCode, 0, 'server failed to exit cleanly')
      } else {
        if (cause === 'kill') {
          const issued = performance.now()
          const forced = await session.call('job_kill', { job_id, graceful_ms: retryGrace })
          assert.equal(forced.json.stop_method, 'forced', forced.text)
          if (retryGrace) assert.ok(performance.now() - issued >= retryGrace, 'grace was skipped')
        }
        const stopped = await stopping
        assert.equal(stopped.json.stop_method, 'forced', stopped.text)
        assert.equal(stopped.json.killed_by, cause, stopped.text)
        assert.equal(Boolean(stopped.json.timed_out), cause === 'timeout', stopped.text)
      }
      assert.equal(existsSync(marker), false, `child kept running after ${scenario}`)
    } finally {
      await session.close()
    }
  })
}

test('13. Cold-spawn leaves zero idle bash processes and hard-killing server triggers ServerJob kernel cleanup', async () => {
  const session = await openClient()
  let hardKilled = false
  try {
    // 1) Bash runs cleanly via direct cold spawn and leaves 0 idle bash children.
    const cold = await session.call('exec', { cwd: repoRoot, shell: 'bash', command: 'printf "cold-ok"' })
    assert.equal(cold.json.exit_code, 0, JSON.stringify(cold.json))
    assert.equal(cold.json.stdout, 'cold-ok')

    const serverPid = session.client.proc.pid
    await new Promise(r => setTimeout(r, 300))
    const psCheck = spawnSync(
      'powershell.exe',
      [
        '-NoProfile', '-NonInteractive', '-Command',
        `@(Get-CimInstance Win32_Process -Filter "ParentProcessId = ${serverPid} AND Name = 'bash.exe'").Count`,
      ],
      { encoding: 'utf8', windowsHide: true },
    )
    assert.equal(psCheck.status, 0, psCheck.stderr)
    assert.equal(psCheck.stdout.trim(), '0', `expected 0 idle bash children, got: ${psCheck.stdout}`)

    // 2) Hard-killing the server process (TerminateProcess, bypassing Rust Drop) must still
    //    terminate owned background children via Windows ServerJob KILL_ON_JOB_CLOSE.
    const bg = await session.call('job_start', {
      cwd: repoRoot,
      shell: 'python',
      command: 'import os, time\nprint(f"SRVJOB_CHILD={os.getpid()}", flush=True)\ntime.sleep(30)\n',
    })
    const bgLog = await waitForLog(session, bg.json.job_id, /SRVJOB_CHILD=/)
    const m = /SRVJOB_CHILD=(\d+)/.exec(bgLog.json.stdout || '')
    assert.ok(m, `expected SRVJOB_CHILD pid in stdout: ${JSON.stringify(bgLog.json)}`)
    const childPid = Number(m[1])
    process.kill(childPid, 0) // confirm alive before hard-killing server

    session.client.proc.kill('SIGKILL')
    hardKilled = true
    await session.client.exitPromise

    let alive = true
    for (let i = 0; i < 20; i++) {
      try { process.kill(childPid, 0) } catch { alive = false; break }
      await new Promise(r => setTimeout(r, 100))
    }
    assert.equal(alive, false, `child PID ${childPid} survived hard-kill of server PID ${serverPid}`)
  } finally {
    if (!hardKilled) await session.close()
  }
})

test('14. One-shot CLI exec receives real Windows CTRL_C_EVENT (SIGINT), stops process tree, and exits 130', async () => {
  const workDir = mkdtempSync(join(tempRoot, 'cli-sigint-'))
  const pidFile = join(workDir, 'child.pid')
  const pyDriver = [
    'import ctypes, json, subprocess, sys, time, pathlib',
    'exe, work_dir, pid_file = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])',
    'req = json.dumps({',
    '    "shell": "python",',
    '    "cwd": work_dir,',
    '    "command": f"import os, time\\nopen({str(pid_file)!r}, \\"w\\").write(str(os.getpid()))\\ntime.sleep(30)\\n",',
    '})',
    'si = subprocess.STARTUPINFO()',
    'si.dwFlags |= subprocess.STARTF_USESHOWWINDOW',
    'si.wShowWindow = 0',
    'ctypes.windll.kernel32.SetConsoleCtrlHandler(None, False)',
    'proc = subprocess.Popen([exe, "exec", "--stdin-json"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, startupinfo=si, creationflags=0x00000010)',
    'proc.stdin.write(req.encode("utf-8"))',
    'proc.stdin.close()',
    'deadline = time.time() + 10',
    'while not pid_file.exists() and time.time() < deadline:',
    '    time.sleep(0.05)',
    'assert pid_file.exists(), "CLI child process did not start"',
    'child_pid = int(pid_file.read_text().strip())',
    'helper = "import ctypes, sys, time; k = ctypes.windll.kernel32; k.FreeConsole(); assert k.AttachConsole(int(sys.argv[1])); k.SetConsoleCtrlHandler(None, True); assert k.GenerateConsoleCtrlEvent(0, 0); time.sleep(0.1)"',
    'hres = subprocess.run([sys.executable, "-c", helper, str(proc.pid)], creationflags=0x08000000, capture_output=True, text=True)',
    'assert hres.returncode == 0, f"CTRL_C helper failed: {hres.stderr}"',
    'out, err = proc.communicate(timeout=10)',
    'alive = False',
    'h = ctypes.windll.kernel32.OpenProcess(0x1000, False, child_pid)',
    'if h:',
    '    code = ctypes.c_ulong()',
    '    if ctypes.windll.kernel32.GetExitCodeProcess(h, ctypes.byref(code)) and code.value == 259:',
    '        alive = True',
    '    ctypes.windll.kernel32.CloseHandle(h)',
    'print(json.dumps({"rc": proc.returncode, "out": out.decode("utf-8", errors="replace").strip(), "err": err.decode("utf-8", errors="replace").strip(), "child_alive": alive}))',
  ].join('\n')

  const res = spawnSync('python', ['-c', pyDriver, binPath, workDir, pidFile], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 20_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(res.status, 0, `SIGINT driver failed: ${res.stderr}`)
  const summary = JSON.parse(res.stdout.trim())
  assert.equal(summary.rc, 130, `expected exit code 130, got ${JSON.stringify(summary)}`)
  assert.equal(summary.child_alive, false, `CLI child survived SIGINT: ${JSON.stringify(summary)}`)
  const payload = JSON.parse(summary.out)
  assert.equal(payload.ok, false)
  assert.equal(payload.error_code, 'EXEC_CANCELLED')
  assert.match(payload.hint || '', /SIGINT/)
})

test('15. --tools and --eager-tools subset exposed tools, control eager metadata, block hidden calls, and reject bad CLI flags', async () => {
  // 1) Subset + --eager-tools none
  const session = await openClient({}, {}, ['--tools', 'exec,log_read', '--eager-tools', 'none'])
  try {
    const { tools } = await session.client.listTools()
    assert.deepEqual(tools.map(t => t.name), ['exec', 'log_read'])
    assert.ok(tools.every(t => t._meta === undefined), 'expected --eager-tools none to clear _meta')
    assert.match(
      session.client.getInstructions() || '',
      /agyrs doctor\|port-listeners\|file-locks --json/,
      'filtered handshake instructions must route hidden diagnostics to CLI',
    )

    const allowed = await session.call('exec', { cwd: repoRoot, command: 'printf "subset-ok"' })
    assert.equal(allowed.raw.isError, undefined)
    assert.equal(allowed.json.stdout, 'subset-ok')

    const lockFail = await session.call('exec', {
      shell: 'pwsh',
      cwd: repoRoot,
      command: "[Console]::Error.WriteLine('Error: EBUSY: resource busy'); exit 1",
    })
    assert.match(
      lockFail.json.hint || '',
      /agyrs file-locks FILE --json/,
      `expected reachable CLI file-locks hint when file_locks MCP tool is hidden: ${JSON.stringify(lockFail.json)}`,
    )
    assert.doesNotMatch(lockFail.json.hint || '', /Use file_locks/)

    const hidden = await session.call('job_list', {})
    assert.equal(hidden.raw.isError, true)
    assert.match(hidden.text, /-32602/)
  } finally {
    await session.close()
  }

  // 2) Subset + custom non-none --eager-tools override
  const customEager = await openClient({}, {}, ['--tools', 'exec,log_read', '--eager-tools', 'log_read'])
  try {
    const { tools } = await customEager.client.listTools()
    assert.deepEqual(tools.map(t => t.name), ['exec', 'log_read'])
    const eager = tools.filter(t => t._meta?.['anthropic/alwaysLoad'] === true).map(t => t.name)
    assert.deepEqual(eager, ['log_read'])
  } finally {
    await customEager.close()
  }

  // 3) `--build-info` exposes compile-time provenance JSON and invalid CLI flag combinations fail cleanly
  const buildInfoRes = spawnSync(binPath, ['--build-info'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(buildInfoRes.status, 0, buildInfoRes.stderr)
  const buildInfo = JSON.parse(buildInfoRes.stdout.trim())
  assert.equal(buildInfo.name, 'agyrs')
  assert.match(buildInfo.version || '', /^\d+\.\d+\.\d+$/)
  assert.ok(typeof buildInfo.git_sha === 'string' && buildInfo.git_sha.length > 0)
  assert.ok(typeof buildInfo.profile === 'string' && buildInfo.profile.length > 0)
  assert.ok(typeof buildInfo.target === 'string' && buildInfo.target.length > 0)

  for (const badArgs of [
    ['--tools', ''],
    ['--tools', 'doctor', '--eager-tools', 'exec'],
    ['mcp', '--tools', 'exec', 'unexpected'],
    ['--build-info', '--tools', 'exec'],
  ]) {
    const res = spawnSync(binPath, badArgs, {
      encoding: 'utf8',
      windowsHide: true,
      timeout: 10_000,
      env: buildIsolatedEnv(auditHome),
    })
    assert.equal(res.status, 2, `expected usage error for args ${JSON.stringify(badArgs)}, got ${res.status}`)
  }
})

test('16. CLI schema introspection and exec named/positional/stdin JSON modes with mutual exclusion', async () => {
  // 1) `agyrs --profile shell schema` matches MCP `tools/list` single-source inline schemas.
  const session = await openClient()
  let mcpTools
  try {
    mcpTools = (await session.client.listTools()).tools
  } finally {
    await session.close()
  }

  const allSchema = spawnSync(binPath, [...shellProfile(), 'schema'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(allSchema.status, 0, allSchema.stderr)
  const parsedAll = JSON.parse(allSchema.stdout)
  const definitions = parsedAll.tools.map(({ cli_subcommand, ...tool }) => tool)
  assert.deepEqual(definitions, mcpTools, 'CLI schema output must match MCP tools/list')

  const aliasSchema = spawnSync(binPath, [...shellProfile(), 'schema', 'job-wait', '--pretty'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(aliasSchema.status, 0, aliasSchema.stderr)
  assert.ok(aliasSchema.stdout.includes('\n  '), 'expected pretty-printed JSON')
  assert.equal(JSON.parse(aliasSchema.stdout).name, 'job_wait')

  const unknownSchema = spawnSync(binPath, ['schema', 'no_such_tool'], {
    encoding: 'utf8',
    windowsHide: true,
    timeout: 10_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(unknownSchema.status, 2)
  assert.match(unknownSchema.stderr, /exec_batch/)

  // 2) `agyrs exec` named flags, positional JSON, and --stdin-json execute equivalently.
  const named = spawnSync(
    binPath,
    ['exec', '--shell', 'bash', '--cwd', repoRoot, '--command', 'printf "named-ok"', '--pretty'],
    { encoding: 'utf8', windowsHide: true, timeout: 15_000, env: buildIsolatedEnv(auditHome) },
  )
  assert.equal(named.status, 0, named.stderr)
  assert.ok(named.stdout.includes('\n  '), 'expected --pretty multiline JSON')
  assert.equal(JSON.parse(named.stdout).stdout, 'named-ok')

  const positional = spawnSync(
    binPath,
    ['exec', JSON.stringify({ shell: 'bash', cwd: repoRoot, command: 'printf "pos-ok"' })],
    { encoding: 'utf8', windowsHide: true, timeout: 15_000, env: buildIsolatedEnv(auditHome) },
  )
  assert.equal(positional.status, 0, positional.stderr)
  assert.equal(JSON.parse(positional.stdout).stdout, 'pos-ok')

  const stdinRes = spawnSync(binPath, ['exec', '--stdin-json'], {
    input: JSON.stringify({ shell: 'bash', cwd: repoRoot, command: 'printf "stdin-ok"' }),
    encoding: 'utf8',
    windowsHide: true,
    timeout: 15_000,
    env: buildIsolatedEnv(auditHome),
  })
  assert.equal(stdinRes.status, 0, stdinRes.stderr)
  assert.equal(JSON.parse(stdinRes.stdout).stdout, 'stdin-ok')

  // 3) Mutually exclusive or empty exec modes fail immediately without blocking on stdin.
  for (const badExec of [
    ['exec'],
    ['exec', '--stdin-json', '--command', 'echo hi'],
    ['exec', '{"command":"echo hi"}', '--shell', 'bash'],
  ]) {
    const res = spawnSync(binPath, badExec, {
      encoding: 'utf8',
      windowsHide: true,
      timeout: 5_000,
      env: buildIsolatedEnv(auditHome),
    })
    assert.equal(res.status, 1, `expected exit 1 for ${JSON.stringify(badExec)}, got ${res.status}`)
  }
})

test('Codex worktree operations stay local and preserve read-only roots', async () => {
  const home = mkdtempSync(join(tempRoot, 'profile-'))
  const codex = join(home, '.codex')
  const cwd = join(codex, 'worktrees', 'id', 'repo')
  const readOnly = join(cwd, 'readonly')
  mkdirSync(readOnly, { recursive: true })
  const settings = join(codex, 'settings')
  mkdirSync(settings)
  symlinkSync(settings, join(cwd, 'alias'), 'junction')
  mkdirSync(join(cwd, 'src'))
  symlinkSync(join(cwd, 'src'), join(cwd, 'local-link'), 'junction')
  const session = await openClient({ USERPROFILE: home, AGYRS_READ_ONLY_DIRS: readOnly })
  try {
    const run = command => session.call('exec', { cwd, shell: 'pwsh', command })
    const created = await run('Set-Content note.txt ok')
    assert.equal(created.json.exit_code, 0, created.text)
    assert.ok(existsSync(join(cwd, 'note.txt')))
    const deleted = await run('Remove-Item note.txt')
    assert.equal(deleted.json.exit_code, 0, deleted.text)
    assert.ok(!existsSync(join(cwd, 'note.txt')))
    for (const path of ['../../../config.toml', 'alias/config.toml', 'local-link/file', 'readonly/note.txt', '.git']) {
      const denied = await run(`Set-Content ${path} bad`)
      assert.equal(denied.json.error_code, 'HOST_APPROVAL_REQUIRED', denied.text)
      assert.ok(!existsSync(join(cwd, path)))
    }
    const output = await session.call('exec', {
      cwd: readOnly, program: process.execPath, args: ['-e', `
        function emit() { return process.stdout.write('o') }
        emit()
        const n = 1
        process.stdout.write('k'.repeat(n))`],
    })
    assert.equal(output.json.stdout, 'ok', output.text)
    const mixed = await session.call('exec', {
      cwd: readOnly, program: process.execPath, args: ['-e',
        "process.stdout.write('ok'); require('node:fs').writeFileSync('note.txt', 'bad')"],
    })
    assert.equal(mixed.json.error_code, 'HOST_APPROVAL_REQUIRED', mixed.text)
    assert.ok(!existsSync(join(readOnly, 'note.txt')))
  } finally {
    await session.close()
  }
})

test('Native argv resolves dotted versions, preserves linked argv[0] and respects script shadows', async () => {
  const tools = mkdtempSync(join(tempRoot, 'versions-'))
  copyFileSync(process.execPath, join(tools, 'tool3.12.exe'))
  copyFileSync(process.execPath, join(tools, 'shadow-18.1.exe'))
  writeFileSync(join(tools, 'shadow-18.1.ps1'), 'Write-Output shadow')
  // A junction gives the executable a distinct launch path without requiring file symlink privileges.
  const links = join(tempRoot, 'Links')
  symlinkSync(tools, links, 'junction')
  const session = await openClient({ PATH: `${tools};${process.env.PATH}`, PATHEXT: '.EXE;.CMD;.BAT' })
  try {
    const version = await session.call('exec', { cwd: repoRoot, program: 'tool3.12', args: ['--version'] })
    assert.equal(version.json.stdout.trim(), process.version)
    const linked = join(links, 'tool3.12.exe')
    const argv0 = await session.call('exec', { cwd: repoRoot, program: linked, args: ['-p', 'process.argv0'] })
    assert.equal(argv0.json.stdout.trimEnd(), linked)
    const shadow = await session.call('exec', { cwd: repoRoot, program: 'shadow-18.1', args: ['--version'] })
    assert.equal(shadow.json.error_code, 'PROGRAM_NOT_FOUND')
    for (const program of [join(tools, 'tool3.12'), 'tool3.12.ps1']) {
      const rejected = await session.call('exec', { cwd: repoRoot, program, args: [] })
      assert.equal(rejected.json.error_code, 'EXEC_FAILED')
    }
    for (const file of ['tool3.12.cmd', 'tool3.12.bat']) {
      const missing = await session.call('exec', { cwd: repoRoot, program: join(tools, file), args: [] })
      assert.equal(missing.raw.isError, true, missing.text)
      assert.equal(missing.json.error_code, 'PROGRAM_NOT_FOUND', missing.text)
    }
  } finally {
    await session.close()
  }
})

test('Native argv launches local batch files and rejects unrepresentable arguments', async () => {
  const tools = mkdtempSync(join(tempRoot, 'batch tools-'))
  const files = ['tool3.12.cmd', 'tool3.12.bat']
  for (const file of files) {
    writeFileSync(join(tools, file), '@echo %~nx0 %1 %2\n@exit /b 0\n')
  }
  const session = await openClient({ PATH: `${tools};${process.env.PATH}`, PATHEXT: '.EXE;.CMD;.BAT' })
  try {
    for (const file of files) {
      const path = join(tools, file)
      for (const program of [file, path]) {
        const result = await session.call('exec', { cwd: repoRoot, program, args: ['two words', 'left&right'] })
        assert.equal(result.json.exit_code, 0, result.text)
        assert.equal(result.json.stdout.trimEnd(), `${file} "two words" "left&right"`)
      }
      for (const [arg, reason] of [
        ['quote"foo', /batch argument/],
        ['line\nbreak', /control characters/],
        ['中'.repeat(8191), /8191 UTF-16 code units/],
        // At the raw request cap the batch launcher still reports its own smaller limit.
        ['x'.repeat(32767 - path.length - 1), /8191 UTF-16 code units/],
      ]) {
        const rejected = await session.call('exec', { cwd: repoRoot, program: path, args: [arg] })
        assert.equal(rejected.raw.isError, true, rejected.text)
        assert.equal(rejected.json.error_code, 'SPAWN_FAILED', rejected.text)
        assert.match(rejected.json.hint, /Cannot safely launch this batch file/)
        assert.match(rejected.json.hint, reason)
        assert.ok(!rejected.json.hint.includes(arg))
      }
      const overCap = await session.call('exec', { cwd: repoRoot, program: path, args: ['x'.repeat(32768 - path.length - 1)] })
      assert.equal(overCap.raw.isError, true)
      assert.match(overCap.text, /32767 UTF-16 code units before quoting/)
    }
  } finally {
    await session.close()
  }
})

test('MSYS2 argv survives Bash commands and literal programs without changing native CRT quoting', async () => {
  // The cases below deliberately exercise 16 KiB of raw UTF-8 argv/output. Give this protocol
  // transport test a matching host ceiling so it measures MSYS quoting rather than wire clipping.
  const session = await openClient({ MSYS: 'glob', AGYRS_MAX_INLINE_BYTES: '65536' })
  try {
    const location = await session.call('exec', { cwd: repoRoot, command: 'cygpath -w /usr/bin' })
    assert.equal(location.json.exit_code, 0, location.text)
    const bin = location.json.stdout.trimEnd()
    const run = async (request, expected) => {
      const result = await session.call('exec', { cwd: repoRoot, ...request })
      assert.equal(result.json.exit_code, 0, result.text)
      assert.equal(result.json.stdout, expected)
    }
    for (const [name, script, stdin, expected] of [
      ['awk', 'BEGIN { print "left\\\\right" }', undefined, 'left\\right\n'],
      ['sed', 's/\\\\/ slash /g', 'left\\right\n', 'left slash right\n'],
    ]) {
      await run({ command: name + " '" + script + "'", stdin }, expected)
      await run({ program: join(bin, name + '.exe'), args: [script], stdin }, expected)
    }
    const program = join(bin, 'printf.exe')
    const values = ['', 'a \\\\ b', 'C:\\a b\\', 'a\\"b', '~', '@Cargo.toml', '*.rs', '中文💡']
    values.push("a'b")
    await run({ program, args: ['<%s>', ...values] }, values.map(v => '<' + v + '>').join(''))
    const options = { max_output_bytes: 20_000 }
    for (const value of ['x'.repeat(9003), '💡'.repeat(3999) + ' x']) {
      await run({ program, args: ['%s', value], options }, value)
    }
    for (const value of ['x'.repeat(8186) + ' ', '💡'.repeat(4000) + ' ']) {
      const result = await session.call('exec', { cwd: repoRoot, program, args: ['%s', value] })
      assert.equal(result.json.error_code, 'SPAWN_FAILED', result.text)
      assert.match(result.json.hint, /MSYS2.*8000.*UTF-16.*stdin/)
    }
    const script = 'process.stdout.write(JSON.stringify(process.argv.slice(1)))'
    await run({ program: process.execPath, args: ['-e', script, '--', ...values] }, JSON.stringify(values))
    const noGlob = await openClient({
      MSYS: 'glob NOGLOB:1',
      AGYRS_MAX_INLINE_BYTES: '65536',
    })
    try {
      const result = await noGlob.call('exec', { cwd: repoRoot, program, args: ['<%s>', ...values] })
      assert.equal(result.json.stdout, values.map(v => '<' + v + '>').join(''), result.text)
      const longValue = 'word '.repeat(1801)
      const longResult = await noGlob.call('exec', { cwd: repoRoot, program, args: ['%s', longValue], options })
      assert.equal(longResult.json.stdout, longValue, longResult.text)
      const shellCommand = String.raw`awk 'BEGIN { print "left\\right" }' | cat`
      const shellResult = await noGlob.call('exec', { cwd: repoRoot, command: shellCommand })
      assert.equal(shellResult.json.exit_code, 0, shellResult.text)
      assert.equal(shellResult.json.stdout, String.raw`left\right` + '\n', shellResult.text)
    } finally {
      await noGlob.close()
    }
  } finally {
    await session.close()
  }
})

test('Native argv traverses the CLI and MCP boundaries', async () => {
  const values = ['', 'with spaces', '中文💡', 'quote"foo', 'trailing slash \\', '&|<>%*']
  const args = ['-e', 'process.stdout.write(JSON.stringify(process.argv.slice(1)))', '--', ...values]
  const request = { cwd: repoRoot, program: process.execPath, args }
  for (const flags of [
    ['exec', JSON.stringify(request)],
    ['exec', '--cwd', repoRoot, '--program', process.execPath, ...args.flatMap(arg => ['--arg', arg])],
  ]) {
    const result = spawnSync(binPath, flags, {
      encoding: 'utf8', windowsHide: true, timeout: 15_000, env: buildIsolatedEnv(auditHome),
    })
    assert.equal(result.status, 0, result.stderr || result.stdout)
    assert.deepEqual(JSON.parse(JSON.parse(result.stdout).stdout), values)
  }
  const session = await openClient()
  try {
    const result = await session.call('exec', request)
    assert.deepEqual(JSON.parse(result.json.stdout), values)
    const version = await session.call('exec', { cwd: repoRoot, program: 'git', args: ['--version'] })
    assert.match(version.json.stdout, /^git version/)
    const shell = await session.call('exec', { cwd: repoRoot, program: 'cmd.exe', args: ['/d', '/c', 'ver'] })
    assert.equal(shell.json.error_code, 'HOST_APPROVAL_REQUIRED', shell.text)
  } finally {
    await session.close()
  }
})

test('17. MCP resources/list, empty resources/templates/list, and embedded skill resources/read', async () => {
  const session = await openClient({
    AGYRS_SHELL_COMPACT_DEFAULT: '1',
    AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '4096',
  })
  try {
    const listed = await session.client.request('resources/list', {})
    const skillMeta = listed.resources?.find(r => r.uri === 'skill://agyrs-edit-shell/SKILL.md')
    assert.ok(skillMeta, `expected skill://agyrs-edit-shell/SKILL.md in ${JSON.stringify(listed)}`)
    assert.match(skillMeta._meta?.sha256 || '', /^[0-9a-f]{64}$/)

    const templates = await session.client.request('resources/templates/list', {})
    assert.deepEqual(templates.resourceTemplates, [])

    const skillRead = await session.client.request('resources/read', {
      uri: 'skill://agyrs-edit-shell/SKILL.md',
    })
    assert.match(skillRead.contents?.[0]?.text || '', /# agyrs-edit-shell/)

    // Produce a retained log_id and verify session logs are served via log_read, not MCP resources.
    const longOut = await session.call('exec', {
      cwd: repoRoot,
      command: 'python -c "print(\'RES_HEADER_\' + \'Z\'*4500)"',
    })
    assert.ok(longOut.json.log_id, 'expected retained log_id')
    const listedAfter = await session.client.request('resources/list', {})
    assert.equal(listedAfter.resources?.length, 1, JSON.stringify(listedAfter))
    assert.equal(listedAfter.resources?.[0]?.uri, 'skill://agyrs-edit-shell/SKILL.md')

    // Retired log URIs and unknown/traversal URIs return -32002.
    await assert.rejects(
      () => session.client.request('resources/read', {
        uri: `agyrs-shell://logs/${longOut.json.log_id}?stream=stdout&offset=0&limit=64`,
      }),
      (err) => err?.code === -32002,
    )
    await assert.rejects(
      () => session.client.request('resources/read', { uri: 'agyrs-shell://logs/not-found' }),
      (err) => err?.code === -32002,
    )
    await assert.rejects(
      () => session.client.request('resources/read', { uri: 'file:///C:/Windows/win.ini' }),
      (err) => err?.code === -32002,
    )
  } finally {
    await session.close()
  }
})
