import { appendFileSync, lstatSync, readFileSync, readdirSync, realpathSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { createInterface } from 'node:readline'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { NativeStdioMcpClient, toolText } from '../shell-blackbox/client.mjs'
import { groups, pluginGroups, repoGroups, surfaceServer, surfaces } from './surface.mjs'

const [exe, workspace, stateDir, host, group] = process.argv.slice(2)
const experiment = group === 'experiment' ? JSON.parse(readFileSync(join(stateDir, 'proxy.json'), 'utf8')) : null
if (experiment && experiment.protocol !== 'agyrs-component-experiment-v1') throw new Error('Unknown experiment configuration')
const arm = experiment ? 'candidate' : [...groups, ...repoGroups, ...pluginGroups].filter(name => name !== 'native').find(name => group === 'surface-' + name)
const plugin = pluginGroups.includes(arm)
const capabilities = ['task_context', 'pack_context', 'dedup', 'semantic_refs']
if (![exe, workspace, stateDir].every(isAbsolute) || !['generic', 'agy'].includes(host) || (arm && host !== 'agy') ||
    !arm && !['compare', 'full', ...capabilities.map(name => 'no-' + name)].includes(group)) {
  throw new Error('Expected absolute exe, workspace, state directory, host and benchmark group')
}
const surface = arm && surfaces(exe, [arm])[host][arm]
const names = surface?.names ?? ['analyze', 'batch_search', 'quick_outline', 'read_slices']
const cwd = realpathSync.native(workspace)
const disabled = group.startsWith('no-') ? group.slice(3) : null
const comparison = Boolean(surface) || group === 'compare'
const enabled = capabilities.filter(name => name !== disabled)
const client = new NativeStdioMcpClient({ name: host === 'agy' ? 'Antigravity' : host, version: '1' },
  { timeoutMs: 60000 })
const evidence = row => appendFileSync(join(stateDir, 'evidence.jsonl'), JSON.stringify(row) + '\n')

async function catalog() {
  const { tools } = await client.listTools()
  if (surface) {
    if (tools.length !== names.length || !names.every(name => tools.some(t => t.name === name))) {
      throw new Error('MCP surface mismatch')
    }
    if (plugin) {
      const eager = tools.filter(t => t._meta?.['anthropic/alwaysLoad']).map(t => t.name)
      if (eager.length) {
        throw new Error('Unexpected plugin preload metadata')
      }
    }
    return tools
  }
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

// This exception belongs only to experiment read_slices. Never use it for writes,
// cwd, capturePaths or other tools. A directory name alone grants no access.
const resultRoot = experiment && join(realpathSync.native(stateDir), 'plugin-data', 'results')
const generatedFiles = new Map()
function resultDirectory(path) {
  const stat = lstatSync(path, { bigint: true })
  if (!stat.isDirectory() || stat.isSymbolicLink() || relative(path, realpathSync.native(path))) {
    throw new Error('Generated results directory changed or is a link')
  }
  return [stat.dev.toString(), stat.ino.toString()]
}
function generatedBefore() {
  const before = new Set()
  resultDirectory(dirname(resultRoot))
  if (!lstatSync(resultRoot, { throwIfNoEntry: false })) return before
  resultDirectory(resultRoot)
  for (const entry of readdirSync(resultRoot)) {
    if (!new RegExp('^' + client.proc.pid + '-[a-f0-9]{16}$').test(entry)) continue
    const directory = join(resultRoot, entry)
    resultDirectory(directory)
    for (const file of readdirSync(directory)) before.add(join(directory, file))
  }
  return before
}
function generatedRecord(path) {
  const parts = relative(resultRoot, path).split(sep)
  if (parts.length !== 2 || !new RegExp('^' + client.proc.pid + '-[a-f0-9]{16}$').test(parts[0]) ||
      !/^read_slices-\d{4,}\.txt$/.test(parts[1])) throw new Error('Unregistered generated result')
  const directories = [dirname(resultRoot), resultRoot, dirname(path)].map(resultDirectory)
  const stamp = () => {
    const stat = lstatSync(path, { bigint: true })
    if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 4n * 1024n * 1024n ||
        relative(path, realpathSync.native(path))) throw new Error('Invalid generated result file')
    return { bytes: Number(stat.size), device: stat.dev.toString(), inode: stat.ino.toString(),
      mtimeNs: stat.mtimeNs.toString(), ctimeNs: stat.ctimeNs.toString() }
  }
  const identity = stamp()
  const bytes = readFileSync(path)
  if (JSON.stringify(identity) !== JSON.stringify(stamp()) ||
      JSON.stringify(directories) !== JSON.stringify([dirname(resultRoot), resultRoot, dirname(path)].map(resultDirectory))) {
    throw new Error('Generated result changed during verification')
  }
  const text = bytes.toString('utf8')
  return { path, producer: 'read_slices', enginePid: client.proc.pid, ...identity, directories,
    sha256: createHash('sha256').update(bytes).digest('hex'),
    lines: text ? text.split('\n').length - Number(text.endsWith('\n')) : 0 }
}
function registerGenerated(text, before) {
  // The real engine appends one footer. Source text containing a lookalike footer
  // cannot authorize a file that already existed before this read-only call.
  const footer = /\[full output spilled \((\d+) B, (\d+) lines\): ([^\r\n]+) — read_slices by line range\]\s*$/.exec(text)
  if (!footer || !isAbsolute(footer[3])) return []
  const path = resolve(footer[3])
  if (before.has(path) || generatedFiles.has(path)) return []
  const parts = relative(resultRoot, path).split(sep)
  if (parts.length !== 2 || !new RegExp('^' + client.proc.pid + '-[a-f0-9]{16}$').test(parts[0]) ||
      !/^read_slices-\d{4,}\.txt$/.test(parts[1])) return []
  const record = generatedRecord(path)
  if (record.bytes !== Number(footer[1]) || record.lines !== Number(footer[2])) {
    throw new Error('Generated result does not match its spill footer')
  }
  generatedFiles.set(path, record)
  return [record]
}
function generatedRead(path) {
  const target = resolve(cwd, path)
  const record = generatedFiles.get(target)
  if (!record) throw new Error('Use files inside the benchmark workspace or registered generated results')
  if (JSON.stringify(record) !== JSON.stringify(generatedRecord(target))) throw new Error('Generated result changed after registration')
  return record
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
  const capture = () => Object.fromEntries((experiment?.capturePaths ?? []).map(path => {
    const absolute = localPath(path)
    const stat = lstatSync(absolute, { throwIfNoEntry: false })
    return [path, stat?.isFile() && stat.size <= 4 * 1024 * 1024
      ? createHash('sha256').update(readFileSync(absolute)).digest('hex') : null]
  }))
  const event = { kind: 'call', tool, ok: false, ...(experiment && { parameters: args, stateBefore: capture() }) }
  if (tool === 'checkpoint') event.action = args.action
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
    if (surface) {
      for (const item of [...entries(args.commands), ...entries(args.items), args]) {
        if (item?.cwd != null && relative(cwd, localPath(item.cwd))) throw new Error('Unexpected cwd')
      }
      if (args.verify_cwd != null) localPath(args.verify_cwd)
    }
    const slices = entries(args.slices)
    const nested = [...entries(args.queries), ...entries(args.edits)]
    const paths = [args.path, args.file, args.def_file, ...entries(args.paths), ...nested.flatMap(item => [item?.path, item?.rename_to])]
    for (const path of paths) {
      if (typeof path !== 'string') continue
      localPath(path)
      if (path !== path.trim()) localPath(path.trim())
    }
    const reads = []
    for (const slice of slices) {
      if (typeof slice?.rename_to === 'string') {
        localPath(slice.rename_to)
        if (slice.rename_to !== slice.rename_to.trim()) localPath(slice.rename_to.trim())
      }
      if (typeof slice?.path !== 'string') continue
      for (const path of new Set([slice.path, slice.path.trim()])) {
        try { localPath(path) } catch (error) {
          if (!experiment || tool !== 'read_slices') throw error
          const record = generatedRead(path)
          if (!reads.some(read => read.path === record.path)) reads.push(record)
        }
      }
    }
    const before = experiment && tool === 'read_slices' ? generatedBefore() : null
    // Handles such as log_read and job_wait are session scoped. Only inject cwd if the tool declares it.
    const paramsSchema = tools.find(entry => entry.name === tool).inputSchema.properties
    const result = await client.callTool({ name: tool, arguments: Object.hasOwn(paramsSchema, 'cwd') ? { ...args, cwd } : args })
    // Validate again before releasing any output from private generated files.
    for (const read of reads) generatedRead(read.path)
    if (experiment) {
      if (reads.length) event.generatedReads = reads
      if (before && !result.isError) {
        const generated = registerGenerated(toolText(result), before)
        if (generated.length) event.generatedFiles = generated
      }
      event.output = toolText(result)
      event.outputBytes = Buffer.byteLength(event.output)
    }
    event.ok = !result.isError
    if (surface && result.isError && /\bHOST_APPROVAL_REQUIRED\b/.test(toolText(result))) {
      event.approvalBlocked = true
    }
    if (event.ok && !surface) event.hit = hitFor(tool, args, toolText(result), slices)
    return result
  } catch (error) {
    if (experiment) event.output = error.message
    return { isError: true, content: [{ type: 'text', text: error.message }] }
  } finally {
    if (experiment) event.stateAfter = capture()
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
      evidence({
        kind: 'list', tools: names,
        ...(plugin && { eager: surface.eager }),
        ...(surface ? { schemaBytes: Buffer.byteLength(JSON.stringify(tools)) } : { capabilities: enabled }),
        instructions: comparison ? client.getInstructions() : undefined,
      })
      return { tools }
    case 'tools/call': return call(params)
    default: throw new Error('Method not found')
  }
}

let tools
try {
  const launch = surface ? surfaceServer(exe, cwd, names) : {
    command: exe, args: ['mcp', '--workspace', cwd, '--read-only', '--tools', names.join(',')],
  }
  if (arm === 'previous') launch.args.push('--eager-tools', surface.eager.join(','))
  if (plugin) launch.args.push('--ipc')
  await client.connect({
    command: launch.command, args: launch.args,
    cwd, env: buildIsolatedEnv(stateDir, {
      AGYRS_SESSION_IPC: plugin ? '1' : '0', AGYRS_INDEX_DISK_CACHE: '0', AGYRS_WORKSPACE_BROKER: '0',
      ...(plugin && { AGYRS_SESSION_ID: process.env.AGYRS_SESSION_ID }),
      AGYRS_LSP_TS_BIN: null, ...launch.env,
    }),
  })
  tools = await catalog()
  if (plugin) {
    // Only check for this child in the trial's private directory. Discovery files contain IPC credentials.
    const pid = client.proc.pid
    const marker = join(stateDir, 'ipc', 'session-' + pid + '.json')
    const deadline = performance.now() + 5000
    while (!lstatSync(marker, { throwIfNoEntry: false }) && performance.now() < deadline) await delay(25)
    if (!lstatSync(marker).isFile()) throw new Error('Missing trial IPC registration')
    evidence({ kind: 'ipc', pid })
  }
  actions = tools.find(t => t.name === 'analyze')?.inputSchema.properties.action.enum ?? []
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
