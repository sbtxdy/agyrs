// Measure agy's actual tool forwarding with synthetic files and a local Gemini-compatible peer.
// No account or external model is needed. Never run a fallback prompt in the user's profile.
import { execFile, execFileSync } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import { createReadStream, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { basename, dirname, join } from 'node:path'
import { isDeepStrictEqual, promisify } from 'node:util'

const tool = 'mcp_agyrs_agyrs_read_slices'
const settings = {
  modelProvider: 'gemini', toolPermission: 'request-review',
  permissions: {
    allow: ['mcp(agyrs_agyrs/read_slices)'],
    deny: ['command(*)', 'write_file(*)', 'read_url(*)', 'execute_url(*)'],
  },
}

function isolatedEnv(home) {
  const system = Object.entries(process.env).filter(([key]) =>
    /^(systemroot|path|pathext|comspec|windir|programfiles)$/i.test(key))
  return {
    ...Object.fromEntries(system), HOME: home, USERPROFILE: home,
    APPDATA: join(home, 'Roaming'), LOCALAPPDATA: join(home, 'Local'),
    TEMP: join(home, 'tmp'), TMP: join(home, 'tmp'), TMPDIR: join(home, 'tmp'),
    HTTP_PROXY: 'http://127.0.0.1:1', HTTPS_PROXY: 'http://127.0.0.1:1', NO_PROXY: '127.0.0.1,localhost',
  }
}

// Issue one deterministic function call per turn. Capture exactly what agy sends back
// for that call, independently of the CLI's event log and final conversational reply.
function localPeer(key, calls) {
  const outputs = []
  let next = 0
  let failure
  const server = createServer(async (req, res) => {
    if (req.method !== 'POST' || req.headers['x-goog-api-key'] !== key) {
      res.writeHead(403).end()
      return
    }
    try {
      if (!req.url.split('?')[0].endsWith(':streamGenerateContent') || next > calls.length) {
        throw new Error('Unexpected request to the local Gemini test peer')
      }
      const chunks = []
      let bytes = 0
      for await (const chunk of req) {
        bytes += chunk.length
        if (bytes > 4 * 1024 * 1024) throw new Error('Oversized host request')
        chunks.push(chunk)
      }
      const data = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      if (next > 0) {
        const replies = data.contents.at(-1).parts.filter(part => part.functionResponse)
        const reply = replies[0]?.functionResponse
        if (replies.length !== 1 || reply.name !== calls[next - 1].name ||
            reply.response?.error || typeof reply.response?.output !== 'string') {
          throw new Error('Missing or failed tool reply for probe ' + next)
        }
        outputs.push(reply.response.output)
      }
      const call = calls[next++]
      let part = { text: 'Done.' }
      if (call) {
        const schema = data.tools.flatMap(t => t.functionDeclarations ?? []).find(f => f.name === call.name)
        if (!schema) throw new Error('Missing tool in Antigravity request: ' + call.name)
        if (call.follow) call.args = call.follow(outputs.at(-1))
        const args = { ...call.args }
        if (schema.parametersJsonSchema?.required?.includes('toolSummary')) {
          args.toolSummary = 'Reading a synthetic fixture'
        }
        part = { functionCall: { name: call.name, args } }
      }
      const response = {
        candidates: [{ content: { role: 'model', parts: [part] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 1, candidatesTokenCount: 1, totalTokenCount: 2 },
      }
      res.writeHead(200, { 'Content-Type': 'text/event-stream' })
      res.end('data: ' + JSON.stringify(response) + '\n\n')
    } catch (error) {
      failure ??= error
      res.writeHead(400).end()
    }
  })
  return { server, outputs, check() { if (failure) throw failure } }
}

export async function captureAntigravity(agy, prepare) {
  const temp = realpathSync.native(tmpdir())
  const home = mkdtempSync(join(temp, 'agyrs-boundary-'))
  const cwd = join(home, 'workspace')
  try {
    for (const child of ['workspace', '.gemini/antigravity-cli', '.gemini/config', 'Local', 'Roaming', 'tmp']) {
      mkdirSync(join(home, child), { recursive: true })
    }
    writeFileSync(join(home, '.gemini/antigravity-cli/settings.json'), JSON.stringify(settings))
    const env = isolatedEnv(home)
    const calls = await prepare({ home, cwd, env })
    const options = { cwd, env, encoding: 'utf8', windowsHide: true, timeout: 10_000 }
    const version = execFileSync(agy, ['--version'], options).trim()
    const key = randomBytes(24).toString('hex')
    const peer = localPeer(key, calls)
    await new Promise((resolve, reject) => peer.server.once('error', reject).listen(0, '127.0.0.1', resolve))
    try {
      const { stdout } = await promisify(execFile)(agy, [
        '--print', 'Measure synthetic tool output.', '--disable-slash-commands',
        '--settings', JSON.stringify(settings), '--output-format', 'stream-json', '--print-timeout', '100s',
      ], {
        ...options, maxBuffer: 8 * 1024 * 1024, timeout: 120_000,
        env: { ...env, GEMINI_API_KEY: key, GOOGLE_GEMINI_BASE_URL: 'http://127.0.0.1:' + peer.server.address().port },
      })
      const events = stdout.split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line))
      const final = events.at(-1)
      if (final?.event !== 'result' || final.result?.status !== 'SUCCESS' || final.result.denied_actions?.length ||
          !calls.length || peer.outputs.length !== calls.length) {
        throw new Error('Incomplete Antigravity probe. Check support for GOOGLE_GEMINI_BASE_URL and stream-json.')
      }
      return { version, calls, events, outputs: peer.outputs }
    } finally {
      peer.server.close()
      peer.server.closeAllConnections()
      peer.check()
    }
  } finally {
    if (dirname(home) === temp && basename(home).startsWith('agyrs-boundary-')) {
      rmSync(home, { recursive: true, force: true, maxRetries: 5 })
    }
  }
}

const samples = [
  ...[7500, 8192, 9200, 9800, 10200, 10239, 10240, 10241, 10800].map(bytes => ({ bytes, pattern: 'x' })),
  ...[10200, 10240, 10241].map(bytes => ({ bytes, pattern: '测🙂"\\' })),
]

// The temporary registration grants only read_slices. Give that sender headroom for JSON
// escaping and metadata so an agyrs spill cannot masquerade as agy's truncation threshold.
export const antigravityBudget = 10200
const probeEnv = { AGYRS_HOST_PROFILE: 'antigravity', AGYRS_MAX_INLINE_BYTES: '16384' }

function registerReader(home, binary, env) {
  const registration = {
    command: binary, args: ['--profile', 'code', '--tools', 'read_slices', '--read-only'],
    env, tools: { read_slices: { eager: true } },
  }
  writeFileSync(join(home, '.gemini/config/mcp_config.json'), JSON.stringify({ mcpServers: { agyrs_agyrs: registration } }))
}

function prepareSamples(binary, { home, cwd, env }) {
  registerReader(home, binary, probeEnv)
  return samples.map(({ bytes, pattern }, index) => {
    const path = 'sample-' + index + '.txt'
    const args = { cwd, max_chars: 12000, slices: [{ path, start_line: 1, end_line: 1 }] }
    const direct = () => execFileSync(binary, ['read', '--json-stdin', '--no-ipc'], {
      cwd, input: JSON.stringify(args), env: { ...env, ...probeEnv }, encoding: 'utf8', windowsHide: true, timeout: 10_000,
    }).replace(/\r?\n$/, '')
    const file = join(cwd, path)
    writeFileSync(file, 'BEGINEND')
    const room = bytes - Buffer.byteLength(direct())
    const size = Buffer.byteLength(pattern)
    const body = 'BEGIN' + pattern.repeat(Math.floor(room / size)) + 'x'.repeat(room % size) + 'END'
    writeFileSync(file, body)
    const expected = direct()
    if (Buffer.byteLength(expected) !== bytes || !expected.endsWith(body)) {
      throw new Error('Direct CLI could not generate a complete ' + bytes + '-byte sample')
    }
    return { name: tool, args, expected, kind: pattern === 'x' ? 'ascii' : 'unicode+escapes' }
  })
}

function checkReplies({ events, calls, outputs }) {
  const steps = events.map(e => e.step_update).filter(s => s?.step_type === 'tool')
  const completed = steps.filter(s => s.state === 'DONE')
  if (!calls.length || completed.length !== calls.length || outputs.length !== calls.length ||
      steps.some(s => s.tool_name !== tool || s.state === 'ERROR' || s.tool_info?.error)) {
    throw new Error('Unexpected, missing or failed host tool in boundary probe')
  }
  calls.forEach((call, i) => {
    const info = completed[i].tool_info
    const output = outputs[i]
    if (!isDeepStrictEqual(info?.parameters, call.args) || typeof output !== 'string' || info.output !== output) {
      throw new Error('Arguments or model-facing text differ from the host event at probe ' + (i + 1))
    }
  })
}

export function boundaryResults(probe) {
  checkReplies(probe)
  return probe.calls.map(({ expected, kind }, i) => {
    const output = probe.outputs[i]
    const exact = expected === output
    if (!exact && !output.startsWith("The tool's output was truncated due to being too long.")) {
      throw new Error('Unrecognized modification to tool output at probe ' + (i + 1))
    }
    return { kind, expectedBytes: Buffer.byteLength(expected), receivedBytes: Buffer.byteLength(output), exact }
  })
}

// Only replay a continuation for the same synthetic file and version, and verify
// that its character offset describes the exact prefix the peer received.
function continuation({ args, expected, kind }, output) {
  const raw = output.match(/^\[resume request: (\{.*\})\]$/m)?.[1]
  const resume = raw && JSON.parse(raw)
  const rev = output.match(/\[rev:([0-9a-f]{12})/)?.[1]
  const chars = resume?.slices?.[0]?.start_char
  const source = Array.from(expected)
  const required = { cwd: args.cwd, slices: [{ ...args.slices[0], expected_rev: rev, start_char: chars }] }
  if (!rev || !Number.isInteger(chars) || chars <= 0 || chars >= source.length ||
      !isDeepStrictEqual(resume, required) || !output.startsWith(args.slices[0].path + ' ') ||
      output.match(/^1:(.*)$/m)?.[1] !== source.slice(0, chars).join('') ||
      Buffer.byteLength(output) > antigravityBudget) {
    throw new Error('Host did not preserve a recoverable, budgeted read for ' + kind)
  }
  return required
}

export function controlResults(probe) {
  checkReplies(probe)
  const results = []
  for (let i = 0; i < probe.calls.length; i += 2) {
    const first = probe.calls[i]
    const head = probe.outputs[i]
    const tail = probe.outputs[i + 1]
    const next = continuation(first, head)
    const { path, expected_rev: rev, start_char: chars } = next.slices[0]
    const source = Array.from(first.expected)
    if (!isDeepStrictEqual(next, probe.calls[i + 1]?.args) || !tail.startsWith(path + ' ') ||
        !tail.includes('[rev:' + rev) || tail.match(/^1:(.*)$/m)?.[1] !== source.slice(chars).join('') ||
        Buffer.byteLength(tail) > antigravityBudget) {
      throw new Error('Continuation did not recover the source for ' + first.kind)
    }
    results.push({ kind: first.kind, firstBytes: Buffer.byteLength(head), nextBytes: Buffer.byteLength(tail),
      firstChars: chars, totalChars: source.length, recovered: true })
  }
  return results
}

function prepareControls(binary, { home, cwd }) {
  registerReader(home, binary, { ...probeEnv, AGYRS_MAX_INLINE_BYTES: String(antigravityBudget) })
  return samples.filter(s => s.bytes === antigravityBudget).flatMap(({ pattern }, index) => {
    const path = 'control-' + index + '.txt'
    const expected = 'BEGIN' + pattern.repeat(Math.ceil(12000 / Buffer.byteLength(pattern))) + 'END'
    writeFileSync(join(cwd, path), expected)
    const args = { cwd, slices: [{ path, start_line: 1, end_line: 1 }] }
    const first = { name: tool, args, expected, kind: pattern === 'x' ? 'ascii' : 'unicode+escapes' }
    return [first, { name: tool, follow: output => continuation(first, output) }]
  })
}

async function sha256File(binary) {
  const digest = createHash('sha256')
  for await (const chunk of createReadStream(binary)) digest.update(chunk)
  return digest.digest('hex')
}

export async function measureBoundary(agy, binary) {
  binary = realpathSync.native(binary)
  const sha256 = await sha256File(binary)
  const probe = await captureAntigravity(agy, context => prepareSamples(binary, context))
  const control = await captureAntigravity(agy, context => prepareControls(binary, context))
  if (control.version !== probe.version || sha256 !== await sha256File(binary)) {
    throw new Error('agy or agyrs changed during the probe')
  }
  return {
    host: 'agy ' + probe.version, model: 'loopback Gemini test peer', binary, sha256,
    probeInlineBytes: Number(probeEnv.AGYRS_MAX_INLINE_BYTES), unit: 'UTF-8 tool text bytes',
    samples: boundaryResults(probe), controlInlineBytes: antigravityBudget, controls: controlResults(control),
  }
}
