import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'

// Resolve the first reply before a repeat read can return Unchanged.
export function toolText(result) {
  return result.structuredContent?.text ?? result.content?.map(part => part.text ?? '').join('\n') ?? result.message ?? ''
}

export class NativeStdioMcpClient {
  constructor(clientInfo, opts = {}) {
    this.clientInfo = clientInfo
    this.capabilities = opts.capabilities || {}
    this.protocolVersion = opts.protocolVersion || '2024-11-05'
    this.timeoutMs = opts.timeoutMs || 0
    this.proc = null
    this.rl = null
    this.nextId = 1
    this.pending = new Map()
    this.requestHandlers = new Map()
    this.serverInfo = null
    this.instructions = undefined
    this.stderrChunks = []
    this.closed = false
    this.exitPromise = null
  }

  setRequestHandler(method, handler) {
    this.requestHandlers.set(method, handler)
  }

  getServerVersion() {
    return this.serverInfo
  }

  getInstructions() {
    return this.instructions
  }

  _writeFrame(msg) {
    if (!this.proc?.stdin || this.proc.stdin.destroyed) {
      throw new Error('MCP stdio transport is closed')
    }
    this.proc.stdin.write(JSON.stringify(msg) + '\n')
  }

  async _handleIncomingLine(line) {
    if (!line.trim()) return
    let msg
    try {
      msg = JSON.parse(line)
    } catch (err) {
      this._rejectAll(new Error(`Invalid JSON-RPC frame from server: ${line}\n${err.message}`))
      return
    }

    // Server-initiated bidirectional request (e.g. roots/list)
    if (typeof msg.method === 'string' && msg.id !== undefined) {
      const handler = this.requestHandlers.get(msg.method)
      if (!handler) {
        this._writeFrame({
          jsonrpc: '2.0',
          id: msg.id,
          error: { code: -32601, message: `Method not found: ${msg.method}` },
        })
        return
      }
      try {
        const result = await handler(msg.params || {})
        this._writeFrame({ jsonrpc: '2.0', id: msg.id, result })
      } catch (err) {
        this._writeFrame({
          jsonrpc: '2.0',
          id: msg.id,
          error: { code: -32603, message: err?.message || String(err) },
        })
      }
      return
    }

    // Response to a client request
    if (msg.id !== undefined && this.pending.has(msg.id)) {
      const entry = this.pending.get(msg.id)
      this.pending.delete(msg.id)
      entry.cleanup()
      if (msg.error) {
        const err = new Error(`MCP error ${msg.error.code}: ${msg.error.message}`)
        err.code = msg.error.code
        err.data = msg.error.data
        entry.reject(err)
      } else {
        entry.resolve(msg.result)
      }
    }
  }

  _rejectAll(err) {
    for (const entry of this.pending.values()) {
      entry.cleanup()
      entry.reject(err)
    }
    this.pending.clear()
  }

  async connect({ command, args = [], cwd, env }) {
    this.proc = spawn(command, args, {
      cwd,
      env,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    })
    this.proc.stderr.on('data', chunk => {
      if (this.stderrChunks.length < 64) this.stderrChunks.push(chunk.toString('utf8'))
    })
    this.exitPromise = new Promise(resolveExit => {
      this.proc.once('close', (code, signal) => {
        this.closed = true
        const tail = this.stderrChunks.join('').trim()
        const suffix = tail ? `\nstderr: ${tail}` : ''
        this._rejectAll(new Error(`MCP server exited (code=${code}, signal=${signal})${suffix}`))
        resolveExit()
      })
    })
    this.rl = createInterface({ input: this.proc.stdout, crlfDelay: Infinity })
    this.rl.on('line', line => {
      void this._handleIncomingLine(line)
    })

    const init = await this.request('initialize', {
      protocolVersion: this.protocolVersion,
      capabilities: this.capabilities,
      clientInfo: this.clientInfo,
    })
    this.serverInfo = init?.serverInfo ?? null
    this.serverCapabilities = init?.capabilities ?? {}
    this.instructions = init?.instructions
    await this.notification({ method: 'notifications/initialized' })
  }

  request(method, params = {}, reqOpts = {}) {
    const id = this.nextId++
    const signal = reqOpts?.signal
    const timeoutMs = reqOpts?.timeoutMs ?? this.timeoutMs
    return new Promise((resolveReq, rejectReq) => {
      if (signal?.aborted) {
        rejectReq(signal.reason || new Error('Request aborted'))
        return
      }
      let timer = null
      const onAbort = () => {
        if (!this.pending.has(id)) return
        this.pending.delete(id)
        cleanup()
        try {
          this._writeFrame({
            jsonrpc: '2.0',
            method: 'notifications/cancelled',
            params: { requestId: id, reason: 'Request aborted' },
          })
        } catch { /* transport already closed */ }
        rejectReq(signal.reason || new Error('Request aborted'))
      }
      const cleanup = () => {
        if (timer) clearTimeout(timer)
        if (signal) signal.removeEventListener('abort', onAbort)
      }
      if (timeoutMs > 0) {
        timer = setTimeout(() => {
          if (!this.pending.has(id)) return
          this.pending.delete(id)
          cleanup()
          rejectReq(new Error(`MCP request timed out: ${method} (id=${id})`))
        }, timeoutMs)
      }
      if (signal) signal.addEventListener('abort', onAbort, { once: true })
      this.pending.set(id, { resolve: resolveReq, reject: rejectReq, cleanup })
      try {
        this._writeFrame({ jsonrpc: '2.0', id, method, params })
      } catch (err) {
        this.pending.delete(id)
        cleanup()
        rejectReq(err)
      }
    })
  }

  async notification({ method, params }) {
    const frame = params !== undefined
      ? { jsonrpc: '2.0', method, params }
      : { jsonrpc: '2.0', method }
    this._writeFrame(frame)
  }

  notify(method, params) {
    return this.notification({ method, params })
  }

  listTools() {
    return this.request('tools/list', {})
  }

  listPrompts() {
    return this.request('prompts/list', {})
  }

  getPrompt(params) {
    return this.request('prompts/get', params)
  }

  callTool(params, _resultSchema, reqOpts = {}) {
    return this.request('tools/call', params, reqOpts)
  }

  async close() {
    if (!this.proc || this.closed) return
    this.closed = true
    try { this.proc.stdin.end() } catch { /* ignore */ }
    const timer = setTimeout(() => {
      try { this.proc.kill() } catch { /* ignore */ }
    }, 5000)
    try {
      await this.exitPromise
    } finally {
      clearTimeout(timer)
      try { this.rl?.close() } catch { /* ignore */ }
    }
  }
}
