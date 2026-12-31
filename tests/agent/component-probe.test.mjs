import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { resolve } from 'node:path'
import { PassThrough, Writable } from 'node:stream'
import test from 'node:test'
import { probeCodexComponents } from './component-probe.mjs'

const cwd = resolve('.')
const skill = { name: 'agyrs:agyrs-code-intel', path: resolve('skills/agyrs-code-intel/SKILL.md'), pluginId: 'agyrs@agyrs-local', enabled: false }
const hook = { key: 'agyrs@agyrs-local:hooks/hooks.json:session_start:0:0', enabled: true, trustStatus: 'trusted', currentHash: 'saved' }

function fakeServer(replies = {}, { exitOnEnd = true } = {}) {
  const calls = []
  const child = new EventEmitter()
  child.pid = 12345
  child.stdout = new PassThrough()
  child.stderr = new PassThrough()
  child.stdin = new Writable({
    write(chunk, encoding, done) {
      const message = JSON.parse(chunk.toString())
      calls.push(message)
      if (message.id !== undefined) queueMicrotask(() => {
        let result = { data: [{ cwd, skills: [skill], errors: [] }] }
        if (message.method === 'initialize') result = { userAgent: 'local-test', codexHome: 'unchanged' }
        if (message.method === 'hooks/list') result = { data: [{ cwd, hooks: [hook], errors: [], warnings: [] }] }
        const reply = Object.hasOwn(replies, message.method) ? replies[message.method] : { id: message.id, result }
        if (reply === null) return
        child.stdout.write(typeof reply === 'string' ? reply + '\n' : JSON.stringify({ id: message.id, ...reply }) + '\n')
      })
      done()
    },
    final(done) {
      child.stdout.end()
      child.stderr.end()
      if (exitOnEnd) queueMicrotask(() => child.emit('close', 0, null))
      done()
    },
  })
  child.kill = signal => { child.emit('close', null, signal); return true }
  const spawns = []
  return { child, calls, spawns, spawnProcess: (...args) => { spawns.push(args); return child } }
}

test('component probe returns effective skills and hook trust using read-only RPCs', async () => {
  const server = fakeServer()
  const args = ['--strict-config', '--enable', 'plugins', '-c', 'hooks.state={}', '-c', 'skills.config=[]']
  const before = [...args]
  const env = { PATH: 'unchanged', CODEX_HOME: 'unchanged' }
  const result = await probeCodexComponents({ args, cwd, env }, server)
  assert.deepEqual(result.skills, [{ ...skill, cwd }])
  assert.deepEqual(result.hooks, [{ ...hook, cwd }])
  assert.equal(result.hooksSupported, true)
  assert.deepEqual(result.exit, { code: 0, signal: null, forced: false })
  assert.deepEqual(args, before)
  assert.equal(server.spawns[0][2].env, env)
  assert.deepEqual(server.spawns[0][1].slice(1), [...args, 'app-server', '--stdio'])
  assert.deepEqual(server.calls.map(call => call.method), ['initialize', 'initialized', 'skills/list', 'hooks/list'])
  assert.deepEqual(server.calls[0].params.capabilities, { experimentalApi: true })
  assert.deepEqual(server.calls[2].params, { cwds: [cwd], forceReload: true })
  assert.deepEqual(result.requests.map(call => call.method), ['initialize', 'skills/list', 'hooks/list'])
})

test('an unavailable hook endpoint leaves supported skills metadata intact', async () => {
  const server = fakeServer({ 'hooks/list': { error: { code: -32601, message: 'Method not found' } } })
  const result = await probeCodexComponents({ cwd }, server)
  assert.deepEqual(result.skills, [{ ...skill, cwd }])
  assert.equal(result.hooksSupported, false)
  assert.deepEqual(result.hooks, [])
  assert.equal(result.hooksError.code, -32601)
})

test('RPC parameter errors preserve the method, code, stderr and cleanup outcome', async () => {
  const server = fakeServer({ 'skills/list': { error: { code: -32602, message: 'Invalid params', data: { expected: 'cwds' } } } })
  queueMicrotask(() => server.child.stderr.write('local diagnostic'))
  await assert.rejects(probeCodexComponents({ cwd }, server), error => {
    assert.equal(error.method, 'skills/list')
    assert.equal(error.code, -32602)
    assert.deepEqual(error.data, { expected: 'cwds' })
    assert.equal(error.stderr, 'local diagnostic')
    assert.equal(error.exit.code, 0)
    assert.equal(server.child.stdin.writableEnded, true)
    return true
  })
})

test('malformed protocol output fails and closes the owned process', async () => {
  for (const reply of ['invalid json', 'null']) {
    const server = fakeServer({ 'skills/list': reply })
    await assert.rejects(probeCodexComponents({ cwd }, server), /Invalid JSON/)
    assert.equal(server.child.stdin.writableEnded, true)
  }
})

test('an unexpected server request fails without performing an action', async () => {
  const server = fakeServer({ 'skills/list': { id: 'server-request', method: 'account/login/start', params: {} } })
  await assert.rejects(probeCodexComponents({ cwd }, server), /Unexpected server request account\/login\/start/)
  assert.ok(server.calls.some(call => call.id === 'server-request' && call.error?.code === -32601))
})

test('Windows cleanup terminates only the owned npm process tree after EOF fails', async () => {
  const server = fakeServer({}, { exitOnEnd: false })
  const kills = []
  const spawnProcess = (command, args, options) => {
    if (command !== 'taskkill') return server.spawnProcess(command, args, options)
    kills.push({ command, args, options })
    const killer = new EventEmitter()
    queueMicrotask(() => { server.child.emit('close', null, 'SIGKILL'); killer.emit('close', 0) })
    return killer
  }
  await assert.rejects(probeCodexComponents({ cwd }, { spawnProcess, platform: 'win32' }), error => {
    assert.equal(error.exit.forced, true)
    assert.equal(error.exit.signal, 'SIGKILL')
    return true
  })
  assert.deepEqual(kills, [{ command: 'taskkill', args: ['/PID', '12345', '/T', '/F'], options: { windowsHide: true, stdio: 'ignore' } }])
})

test('the probe rejects metadata without a real enabled state', async () => {
  const server = fakeServer({ 'skills/list': { result: { data: [{ cwd, skills: [{ name: 'unknown' }] }] } } })
  await assert.rejects(probeCodexComponents({ cwd }, server), /missing a boolean enabled state/)
})

test('a stalled read times out and closes stdin without starting a model', async () => {
  const server = fakeServer({ 'skills/list': null })
  await assert.rejects(probeCodexComponents({ cwd, timeoutMs: 20 }, server), /timed out after 20 ms/)
  assert.equal(server.child.stdin.writableEnded, true)
  assert.deepEqual(server.calls.map(call => call.method), ['initialize', 'initialized', 'skills/list'])
})

test('unsupported flags, subcommands and model arguments never launch a process', async () => {
  const server = fakeServer()
  for (const args of [['--ignore-user-config'], ['exec'], ['--model', 'unused'], ['--dangerously-bypass-hook-trust'], ['-c']]) {
    await assert.rejects(probeCodexComponents({ cwd, args }, server), /does not support|configuration flags only/)
  }
  assert.equal(server.spawns.length, 0)
})

test('invalid working directories and timeouts fail before launch', async () => {
  const server = fakeServer()
  await assert.rejects(probeCodexComponents({ cwd: '.' }, server), /absolute probe cwd/)
  await assert.rejects(probeCodexComponents({ cwd, timeoutMs: 0 }, server), /positive timeoutMs/)
  assert.equal(server.spawns.length, 0)
})
