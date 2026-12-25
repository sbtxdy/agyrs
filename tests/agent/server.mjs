import { appendFileSync, lstatSync, realpathSync } from 'node:fs'
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { createInterface } from 'node:readline'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { NativeStdioMcpClient, toolText } from '../shell-blackbox/client.mjs'

const [exe, workspace, stateDir, host, group] = process.argv.slice(2)
const names = ['analyze', 'batch_search', 'quick_outline', 'read_slices']
const capabilities = ['task_context', 'pack_context', 'dedup', 'semantic_refs']
if (![exe, workspace, stateDir].every(isAbsolute) || !['codex', 'agy'].includes(host) ||
    !['compare', 'full', ...capabilities.map(name => 'no-' + name)].includes(group)) {
  throw new Error('Expected absolute exe, workspace, state directory, host and benchmark group')
}
const cwd = realpathSync.native(workspace)
const disabled = group.startsWith('no-') ? group.slice(3) : null
const comparison = group === 'compare'
const enabled = capabilities.filter(name => name !== disabled)
const client = new NativeStdioMcpClient({ name: host === 'agy' ? 'Antigravity' : host, version: '1' },
  { timeoutMs: 60000 })
const evidence = row => appendFileSync(join(stateDir, 'evidence.jsonl'), JSON.stringify(row) + '\n')

async function catalog() {
  const { tools } = await client.listTools()
  const visible = names.map(name => tools.find(tool => tool.name === name))
  if (visible.some(tool => !tool?.annotations?.readOnlyHint)) throw new Error('Missing read-only tool')
  const [analyze, , , read] = visible
  const actions = analyze.inputSchema.properties.action
  if (!capabilities.every(name => name === 'dedup'
    ? read.inputSchema.properties.dedup?.type === 'boolean'
    : actions.enum.includes(name))) throw new Error('Incomplete benchmark capabilities')
  if (disabled) {
    actions.enum = actions.enum.filter(name => name !== disabled)
    if (disabled === 'dedup') delete read.inputSchema.properties.dedup
    for (const tool of visible) {
      for (const entry of [tool, ...Object.values(tool.inputSchema.properties)]) {
        if (!entry.description?.includes(disabled)) continue
        if (entry !== tool && entry.description.startsWith(disabled + ' ')) {
          delete entry.description
          continue
        }
        // Drop capability-specific sentences, retaining other members of shared
        // lists (e.g. path limits, slash-separated modes and fallback targets).
        const description = entry.description.split(/(?<=[.;])\s+/)
          .map(sentence => {
            if (entry === tool || !sentence.includes(disabled)) return sentence
            return sentence
              .replace(new RegExp(`\\b${disabled}(?: \\d+)?(?:, |/)`), '')
              .replace(new RegExp(`(?:, |/)${disabled}\\b(?: \\d+| fallback)?`), '')
          })
          .filter(sentence => !sentence.includes(disabled))
          .join(' ')
        if (!description) delete entry.description
        else entry.description = description
      }
    }
    analyze.description ??= 'Analyze code using the listed actions.'
    visible[1].description ??= 'Search files and symbols. Include aliases.'
    visible[2].description ??= 'AST outlines by view/kinds.'
  }
  return visible
}

// --workspace selects a default cwd. Read-only agyrs also accepts paths outside it.
function localPath(path) {
  function check(candidate) {
    const rel = relative(cwd, candidate)
    if (isAbsolute(rel) || rel === '..' || rel.startsWith('..' + sep)) {
      throw new Error('Use files inside the benchmark workspace')
    }
  }
  const target = resolve(cwd, path)
  // Let agyrs diagnose missing files, but resolve existing ancestors (including 8.3 short paths
  // and junctions) before enforcing the benchmark workspace boundary.
  let ancestor = target
  while (!lstatSync(ancestor, { throwIfNoEntry: false })) {
    const parent = dirname(ancestor)
    if (parent === ancestor) throw new Error('Benchmark workspace unavailable')
    ancestor = parent
  }
  const realAncestor = realpathSync.native(ancestor)
  check(realAncestor)
  return ancestor === target ? realAncestor : join(realAncestor, relative(ancestor, target))
}

// The Rust parsers also accept JSON-encoded arrays and single paths.
// Inspect these representations for scope without rewriting the original request.
function entries(value) {
  if (Array.isArray(value)) return value
  if (typeof value === 'string' && value.trimStart().startsWith('[')) {
    try {
      const decoded = JSON.parse(value)
      if (Array.isArray(decoded)) return decoded
    } catch {
      // A bracketed filename can also be a literal path.
    }
  }
  return [value]
}

let policyRev
function hitFor(tool, args, text, slices) {
  if (tool === 'analyze') {
    if (args.action === 'semantic_refs') {
      return /^\[semantic\]\s+\[lsp\b[^\n]*: [1-9]\d* reference/.test(text) ? args.action : undefined
    }
    if (['task_context', 'pack_context'].includes(args.action)) return args.action
  }
  if (tool !== 'read_slices' || slices.length !== 1) return
  const [slice] = slices
  if (slice?.start_line !== 2 || slice.end_line !== 13 || typeof slice.path !== 'string' ||
      relative(cwd, resolve(cwd, slice.path)) !== 'policy.py') return
  const header = /^policy\.py L2-L13 \[rev:([a-f0-9]+), \d+L\]( Unchanged)?\r?$/m.exec(text)
  if (!header) return
  if (header[2]) {
    if (args.dedup === true && policyRev === header[1]) return 'dedup'
  } else if (/^2:def delay\(attempt\):/m.test(text) && /^13:    return 120/m.test(text)) {
    policyRev = header[1]
  }
}

async function call(params) {
  const { name: tool, arguments: args = {} } = params
  const event = { kind: 'call', tool, ok: false }
  try {
    if (!names.includes(tool)) throw new Error('Tool unavailable')
    if (tool === 'analyze') {
      event.action = args.action
      // Compare the real missing-action diagnostics while blocking unknown and ablated actions.
      if (!actions.includes(args.action) && !(comparison && args.action == null)) {
        throw new Error('Action unavailable')
      }
    }
    if (disabled === 'dedup' && Object.hasOwn(args, 'dedup')) throw new Error('dedup unavailable')
    if (args.cwd !== undefined &&
        (typeof args.cwd !== 'string' || !isAbsolute(args.cwd) || relative(cwd, localPath(args.cwd)))) {
      throw new Error('Use the benchmark workspace as cwd')
    }
    const slices = entries(args.slices)
    const nested = [...entries(args.queries), ...slices]
    const paths = [args.path, args.file, args.def_file, ...entries(args.paths), ...nested.map(item => item?.path)]
    for (const path of paths) {
      if (typeof path !== 'string') continue
      localPath(path)
      if (path !== path.trim()) localPath(path.trim())
    }
    const result = await client.callTool({ name: tool, arguments: { ...args, cwd } })
    event.ok = !result.isError
    if (event.ok) event.hit = hitFor(tool, args, toolText(result), slices)
    return result
  } catch (error) {
    return { isError: true, content: [{ type: 'text', text: error.message }] }
  } finally {
    evidence(event)
  }
}

let actions
async function dispatch(method, params) {
  switch (method) {
    case 'initialize':
      return {
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: 'bench', version: '1' },
        instructions: comparison ? client.getInstructions() : undefined,
      }
    case 'ping': return {}
    case 'tools/list':
      evidence({ kind: 'list', tools: names, capabilities: enabled, instructions: comparison ? client.getInstructions() : undefined })
      return { tools }
    case 'tools/call': return call(params)
    default: throw new Error('Method not found')
  }
}

let tools
try {
  await client.connect({
    command: exe, args: ['mcp', '--workspace', cwd, '--read-only', '--tools', names.join(',')],
    cwd, env: buildIsolatedEnv(stateDir, {
      AGYRS_SESSION_IPC: '0', AGYRS_INDEX_DISK_CACHE: '0', AGYRS_WORKSPACE_BROKER: '0',
      AGYRS_LSP_TS_BIN: null,
    }),
  })
  tools = await catalog()
  actions = tools[0].inputSchema.properties.action.enum
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity })
  for await (const line of input) {
    if (!line.trim()) continue
    const reply = { jsonrpc: '2.0', id: null }
    try {
      const request = JSON.parse(line)
      if (request.id === undefined) continue
      reply.id = request.id
      reply.result = await dispatch(request.method, request.params ?? {})
    } catch (error) {
      reply.error = { code: error instanceof SyntaxError ? -32700 : -32601, message: error.message }
    }
    process.stdout.write(JSON.stringify(reply) + '\n')
  }
} finally {
  await client.close()
}
