import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import { isAbsolute, join } from 'node:path'
import { buildRegistrationEnv } from '../../scripts/child-env.mjs'

function validateArgs(args) {
  if (!Array.isArray(args) || args.some(arg => typeof arg !== 'string')) throw new Error('Expected a string array of global configuration arguments')
  const paired = new Set(['-c', '--config', '--enable', '--disable', '-p', '--profile'])
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--ignore-user-config') throw new Error('Codex 0.180.0 app-server does not support --ignore-user-config. Supply explicit process configuration overrides')
    if (args[i] === '--strict-config') continue
    if (!paired.has(args[i]) || typeof args[++i] !== 'string') throw new Error('Expected configuration flags only, without a subcommand, model or prompt')
  }
}

function metadata(result, field, method) {
  if (!Array.isArray(result?.data)) throw new Error(`${method} did not return a data array`)
  return result.data.flatMap(entry => {
    if (typeof entry.cwd !== 'string' || !Array.isArray(entry[field])) throw new Error(`${method} returned invalid workspace metadata`)
    return entry[field].map(item => {
      if (typeof item?.enabled !== 'boolean') throw new Error(`${method} metadata is missing a boolean enabled state`)
      return { ...item, cwd: entry.cwd }
    })
  })
}

function waitForExit(closed, ms) {
  return new Promise(resolve => {
    const timer = setTimeout(() => resolve(null), ms)
    closed.then(value => { clearTimeout(timer); resolve(value) })
  })
}

async function stop(child, closed, spawnProcess, platform) {
  child.stdin.end()
  let exit = await waitForExit(closed, 1000)
  if (exit) return { ...exit, forced: false }
  if (platform === 'win32' && child.pid) {
    // The npm launcher owns a native child, so terminate this process tree only.
    const killer = spawnProcess('taskkill', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore' })
    const killed = new Promise(resolve => {
      killer.once('error', error => resolve({ error }))
      killer.once('close', code => resolve({ code }))
    })
    const result = await waitForExit(killed, 2000)
    if (!result || result.error || result.code !== 0) throw new Error(`Could not terminate component probe process tree ${child.pid}`, { cause: result?.error })
  } else child.kill('SIGKILL')
  exit = await waitForExit(closed, 1000)
  if (!exit) throw new Error(`Component probe process ${child.pid} did not exit`)
  return { ...exit, forced: true }
}

// Read-only RPCs require no thread or turn. The caller supplies saved hook trust
// in args unchanged. No configuration write, plugin install or model RPC is sent.
export async function probeCodexComponents({ args = [], cwd, env, timeoutMs = 30_000 }, { spawnProcess = spawn, platform = process.platform } = {}) {
  validateArgs(args)
  if (typeof cwd !== 'string' || !isAbsolute(cwd)) throw new Error('Expected an absolute probe cwd')
  if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) throw new Error('Expected a positive timeoutMs')
  const codex = join(process.env.APPDATA, 'npm/node_modules/@openai/codex/bin/codex.js')
  const child = spawnProcess(process.execPath, [codex, ...args, 'app-server', '--stdio'], {
    cwd, env: env ?? buildRegistrationEnv({
      CODEX_WINDOWS_REGISTERED_CORE: null, CODEX_MCP_PARENT_BINDING: null,
      CODEX_MCP_PARENT_PID: null, CODEX_APP_TOOLS_PIPE_PATH: null,
    }), windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'],
  })
  let nextId = 1
  let terminalError
  let stopping = false
  let stderr = ''
  let stderrTruncated = false
  const pending = new Map()
  const requests = []
  const notifications = []
  const closed = new Promise(resolve => child.once('close', (code, signal) => resolve({ code, signal })))
  const fail = error => {
    terminalError ??= error
    for (const { reject } of pending.values()) reject(terminalError)
    pending.clear()
  }
  child.on('error', fail)
  child.stdin.on('error', fail)
  child.on('close', (code, signal) => {
    if (!stopping) fail(new Error(`Codex app-server closed with code ${code} and signal ${signal}`))
  })
  child.stderr.setEncoding('utf8')
  child.stderr.on('data', chunk => {
    stderrTruncated ||= stderr.length + chunk.length > 65_536
    stderr = (stderr + chunk).slice(-65_536)
  })
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity })
  lines.on('line', line => {
    if (!line.trim()) return
    let message
    try { message = JSON.parse(line) } catch (cause) { fail(new Error('Invalid JSON from Codex app-server', { cause })); return }
    if (!message || typeof message !== 'object' || Array.isArray(message)) { fail(new Error('Invalid JSON-RPC object from Codex app-server')); return }
    if (message.method) {
      if (message.id !== undefined) {
        child.stdin.write(JSON.stringify({ id: message.id, error: { code: -32601, message: 'Component probe accepts no server requests' } }) + '\n')
        fail(new Error(`Unexpected server request ${message.method}`))
      } else notifications.push(message.method)
      return
    }
    const request = pending.get(message.id)
    if (!request) return
    pending.delete(message.id)
    if (message.error) {
      const error = new Error(`${request.method} failed with RPC code ${message.error.code}. ${message.error.message}`)
      Object.assign(error, { method: request.method, code: message.error.code, data: message.error.data })
      request.reject(error)
    } else request.resolve(message.result)
  })
  const request = (method, params) => new Promise((resolve, reject) => {
    if (terminalError) { reject(terminalError); return }
    const id = nextId++
    requests.push({ method, params })
    pending.set(id, { method, resolve, reject })
    child.stdin.write(JSON.stringify({ id, method, params }) + '\n', error => { if (error) fail(error) })
  })
  const timer = setTimeout(() => fail(new Error(`Codex component probe timed out after ${timeoutMs} ms`)), timeoutMs)
  let result
  let failure
  let exit
  try {
    const serverInfo = await request('initialize', {
      clientInfo: { name: 'agyrs_component_probe', version: '1' }, capabilities: { experimentalApi: true },
    })
    child.stdin.write(JSON.stringify({ method: 'initialized' }) + '\n')
    const params = { cwds: [cwd], forceReload: true }
    const skillsResponse = await request('skills/list', params)
    const skills = metadata(skillsResponse, 'skills', 'skills/list')
    let hooksResponse = null
    let hooksError = null
    let hooks = []
    try {
      hooksResponse = await request('hooks/list', params)
      hooks = metadata(hooksResponse, 'hooks', 'hooks/list')
    } catch (error) {
      if (error.code !== -32601) throw error
      hooksError = { code: error.code, message: error.message }
    }
    result = { serverInfo, skills, skillsResponse, hooksSupported: hooksResponse !== null, hooks, hooksResponse, hooksError, requests, notifications }
  } catch (error) { failure = error } finally {
    clearTimeout(timer)
    stopping = true
    try { exit = await stop(child, closed, spawnProcess, platform) } catch (error) {
      if (failure) failure.cleanupError = error.message
      else failure = error
    }
    lines.close()
  }
  failure ??= terminalError
  if (!failure && exit.code !== 0) failure = new Error(`Codex app-server exited with code ${exit.code} and signal ${exit.signal}`)
  if (failure) {
    Object.assign(failure, { stderr, stderrTruncated, pid: child.pid, requests, exit })
    throw failure
  }
  return { ...result, stderr, stderrTruncated, pid: child.pid, exit }
}
