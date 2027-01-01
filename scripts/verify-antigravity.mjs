// Opt-in check of the installed Antigravity host against a real agyrs checkout.
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual, parseArgs } from 'node:util'
import { buildRegistrationEnv } from './child-env.mjs'
import { antigravityBudget, HOST_SPILL_FOOTER, measureBoundary } from './antigravity-boundary.mjs'

const server = 'agyrs_agyrs'
const script = fileURLToPath(import.meta.url)
const defaultPluginDir = join(homedir(), '.gemini', 'config', 'plugins', 'agyrs')
const defaultDefinitionsDir = join(homedir(), '.gemini', 'antigravity-cli', 'mcp', server)

// Keep the caller's output settings, IPC and session out of the host process.
export function antigravityEnv(serverEnv = {}, base = process.env) {
  return buildRegistrationEnv({ AGYRS_HOST_PROFILE: 'antigravity', AGYRS_MAX_INLINE_BYTES: null, ...serverEnv }, base)
}

const search = { type: 'text', pattern: 'normalize_event_path', file_type: 'rs', max_results: 100 }
const slices = [
  { path: 'crates/agyrs-app/src/main.rs', symbol: 'main' },
  { path: 'crates/agyrs-search/src/scan/matcher.rs', symbol: 'compile_matcher' },
]

function run(command, args, options) {
  const child = spawnSync(command, args, {
    encoding: 'utf8', windowsHide: true, maxBuffer: 8 * 1024 * 1024, timeout: 120_000, ...options,
  })
  if (child.error) throw child.error
  if (child.status !== 0) {
    throw new Error(`${command} exited with ${child.status ?? child.signal}: ${child.stderr.trim().slice(0, 400)}`)
  }
  return child.stdout
}

// Read structured host events, never the model's paraphrase of the tool reply.
// A resident host server also spills the unbudgeted output to private storage and appends one
// footer naming that file; the one-shot `--no-ipc` CLI never does, so compare the reply without it.
export function verifyHostEvents(events, workspace, expected, definitionsDir = defaultDefinitionsDir) {
  const last = events.at(-1)
  if (last?.event !== 'result' || last.result?.status !== 'SUCCESS' || last.result?.denied_actions?.length) {
    throw new Error('Host result missing, unsuccessful, or contains denied_actions')
  }
  const completed = new Set()
  for (const { step_update: step } of events) {
    if (step?.step_type !== 'tool') continue
    const info = step.tool_info ?? {}
    if (['ERROR', 'FAILED', 'CANCELLED', 'CANCELED'].includes(step.state) || info.error) {
      throw new Error(`Host tool failed: ${step.tool_name} (${step.state})`)
    }
    if (step.state !== 'DONE') continue
    const params = info.parameters ?? {}
    let name = step.tool_name
    let args = params
    if (name === 'read_file' && typeof params.Path === 'string' && isAbsolute(params.Path) &&
        Object.keys(expected).some(tool => relative(join(definitionsDir, tool + '.json'), params.Path) === '')) {
      continue // Only schema files for tools required by this scenario are allowed.
    }
    if (name === 'call_mcp_tool') {
      if (params.ServerName !== server) throw new Error(`Unexpected MCP server: ${params.ServerName}`)
      name = params.ToolName
      args = params.Arguments
    } else if (name?.startsWith('mcp_agyrs_agyrs_')) {
      name = name.slice('mcp_agyrs_agyrs_'.length)
    } else {
      throw new Error(`Unexpected host tool: ${name}`)
    }
    if (!Object.hasOwn(expected, name)) throw new Error(`Unexpected agyrs tool: ${name}`)
    if (completed.has(name)) throw new Error(`Duplicate call to ${name}`)
    const { cwd, ...inputs } = args ?? {}
    if (typeof cwd !== 'string' || !isAbsolute(cwd) || relative(workspace, cwd) !== '' ||
        !isDeepStrictEqual(inputs, expected[name].inputs)) {
      throw new Error(`Wrong workspace or arguments in ${name}`)
    }
    const reference = expected[name]
    if (reference.validate) reference.validate(info.output)
    else {
      const footer = info.output?.match(HOST_SPILL_FOOTER)?.[0]
      const body = footer ? info.output.slice(0, -footer.length) : info.output
      let output = reference.output
      if (footer && reference.outputWithBudget) {
        const remaining = reference.inputs.max_chars - Array.from(footer).length
        if (remaining < 64) throw new Error(`Invalid host spill budget for ${name}`)
        output = reference.outputWithBudget(remaining)
      }
      if (body !== output) {
        const actual = String(body).split('\n')
        const direct = output.split('\n')
        const diff = actual.findIndex((line, index) => line !== direct[index])
        const index = diff === -1 ? actual.length : diff
        const excerpt = line => line == null ? '<end>' : JSON.stringify(line.slice(0, 160))
        throw new Error(`Host output differs from the direct CLI for ${name} at line ${index + 1} (host ${excerpt(actual[index])}, CLI ${excerpt(direct[index])})`)
      }
    }
    completed.add(name)
  }
  for (const name of Object.keys(expected)) {
    if (!completed.has(name)) throw new Error(`Missing completed host call: ${name}`)
  }
}

export function workflowRequests(config) {
  const { values } = parseArgs({
    args: config.args ?? [], allowPositionals: true,
    options: {
      profile: { type: 'string', default: 'all' }, tools: { type: 'string' }, 'read-only': { type: 'boolean' },
      'eager-tools': { type: 'string' }, ipc: { type: 'boolean' }, workspace: { type: 'string' },
      'read-only-dir': { type: 'string' }, 'writable-dir': { type: 'string' },
    },
  })
  const allowed = values.tools?.split(',').map(name => name.trim())
  const skipped = []
  function skipReason(name) {
    if (config.tools?.[name]?.enabled === false) return 'disabled in mcp_config.json'
    if (allowed && !allowed.includes(name)) return 'excluded by --tools'
    if (values['read-only'] && (name === 'apply_edits' || name === 'exec_batch')) return '--read-only'
    const profiles = name === 'exec_batch' ? ['all', 'shell'] : ['all', 'code', 'code+verify']
    if (!profiles.includes(values.profile)) {
      return '--profile ' + values.profile
    }
  }
  const path = 'crates/agyrs-core/src/workspace/content_scope.rs'
  const symbol = 'RepoState::covers_request'
  const requests = {
    batch_search: {
      inputs: { queries: [{ type: 'text', pattern: 'covers_request', path, enclosing_role: 'def',
        definition_body: true, exclude_tests: true }] },
      cli: 'search',
    },
    read_slices: {
      inputs: { max_chars: 2400, session_id: 'agyrs-host-preview', slices: [
        { path: 'crates/agyrs-core/src/workspace/repo.rs', symbol: 'RepoHandle::sync_content' },
        { path, symbols: [symbol], kind: 'fn' },
      ] }, cli: 'read',
    },
    apply_edits: {
      inputs: { dry_run: true, session_id: 'agyrs-host-preview', edits: [{ path, symbol, target: 'self.content_loaded',
        replacement: '(self.content_loaded)' }] }, cli: 'apply',
    },
    exec_batch: {
      inputs: { commands: [
        { command: 'echo batch-first', options: { verify_compact: 'on_fail' } },
        { command: 'echo batch-second', options: { verify_compact: 'off' } },
      ] },
      validate(output) {
        const batch = JSON.parse(output)
        if (!batch.ok || batch.succeeded !== 2 || batch.results?.[0]?.stdout?.trim() !== 'batch-first' ||
            batch.results?.[1]?.stdout?.trim() !== 'batch-second') {
          throw new Error('Expected both per-command execution options and both successful stdout previews')
        }
      },
    },
  }
  for (const name of Object.keys(requests)) {
    const reason = skipReason(name)
    if (reason) {
      skipped.push(name + ' (' + reason + ')')
      delete requests[name]
    }
  }
  if (!Object.keys(requests).length) throw new Error('No enabled workflows. Skipped: ' + skipped.join(', '))
  // Respect the registration's schema limit. The direct CLI checks the actual
  // fixture and continuation before any host call, even with a smaller budget.
  const env = antigravityEnv(config.env, {})
  const limit = Object.entries(env).find(([key]) => key.toUpperCase() === 'AGYRS_MAX_INLINE_BYTES')?.[1]
  if (requests.read_slices && /^\+?\d+$/.test(String(limit).trim())) {
    const read = requests.read_slices.inputs
    read.max_chars = Math.min(read.max_chars, Math.max(1024, Number(limit)))
  }
  return { requests, skipped }
}

export function verifyWorkflowOutputs(requests, workspace) {
  let revision
  if (requests.batch_search) {
    revision = requests.batch_search.output.match(/\[rev:([0-9a-f]{12})\]/)?.[1]
    if (!revision || !requests.batch_search.output.includes('self.content_loaded')) {
      throw new Error('Definition search did not return the body and its revision')
    }
  }
  if (requests.read_slices) revision = verifyWorkflowRead(requests.read_slices, workspace, revision)
  if (requests.apply_edits) {
    const preview = requests.apply_edits.output
    const editRev = preview.match(/\[rev:([0-9a-f]{12})\]/)?.[1]
    if (!editRev || (revision && revision !== editRev) || !preview.includes('0 files modified')) {
      throw new Error('Symbol-scoped edit preview did not report its source revision')
    }
  }
}

function verifyWorkflowRead({ inputs, output: read }, workspace, searchRev) {
  const header = read.split('\n').find(line => line.startsWith(inputs.slices[1].path + ' '))
  const readRev = header?.match(/\[rev:([0-9a-f]{12}),/)?.[1]
  const pending = read.match(/\[resume request: (\{[^\n]+\})\]$/m)?.[1]
  const resume = pending && JSON.parse(pending)
  const first = resume?.slices?.[0]
  const boundary = read.match(/truncated at L(\d+)\//)
  if (!readRev || (searchRev && searchRev !== readRev) || !read.includes('self.content_loaded') ||
      typeof resume?.cwd !== 'string' || !isAbsolute(resume.cwd) || relative(realpathSync.native(resume.cwd), workspace) !== '' ||
      resume.session_id !== inputs.session_id ||
      resume.slices?.length !== 1 || first.path !== inputs.slices[0].path ||
      first.expected_rev !== read.match(/\[rev:([0-9a-f]{12})/)?.[1] ||
      !boundary || first.start_line !== Number(boundary[1]) + 1 ||
      !Number.isInteger(first.end_line) || first.end_line < first.start_line) {
    throw new Error(`Budgeted multi-symbol read must include the short body and continuation (max_chars=${inputs.max_chars}). Check the checkout and AGYRS_MAX_INLINE_BYTES.`)
  }
  return readRev
}

export function parseHostArgs(argv) {
  const { values, positionals } = parseArgs({
    args: argv, allowPositionals: true,
    options: {
      help: { type: 'boolean' }, oracle: { type: 'string' }, workflows: { type: 'boolean' },
      boundary: { type: 'boolean' }, bin: { type: 'string' }, agy: { type: 'string' },
      'plugin-dir': { type: 'string' }, 'definitions-dir': { type: 'string' },
    },
  })
  for (const [key, value] of Object.entries(values)) {
    if (typeof value === 'string' && (!value.trim() || value.startsWith('--'))) {
      throw new Error('--' + key + ' requires a path')
    }
  }
  if (positionals.length > 1) throw new Error('Expected one agyrs source workspace')
  if (values.workflows && values.oracle) throw new Error('--oracle applies to the baseline scenario')
  if (values.boundary && (values.workflows || values.oracle || positionals.length || values['definitions-dir'])) {
    throw new Error('--boundary uses a synthetic workspace and cannot run other scenarios')
  }
  if (values.bin && (!values.boundary || values['plugin-dir'])) {
    throw new Error('--bin is only for --boundary and replaces --plugin-dir')
  }
  return {
    ...values, workspace: positionals[0], agy: values.agy ? resolve(values.agy) : 'agy',
    pluginDir: resolve(values['plugin-dir'] ?? defaultPluginDir),
    definitionsDir: resolve(values['definitions-dir'] ?? defaultDefinitionsDir),
  }
}

export function parseOracle(text) {
  const oracle = JSON.parse(text)
  for (const key of ['search', 'read_merged']) {
    if (typeof oracle?.[key] !== 'string' || !/^[0-9a-f]{64}$/.test(oracle[key])) {
      throw new Error(`--oracle requires a lowercase SHA-256 digest for ${key}`)
    }
  }
  return oracle
}

async function main(argv) {
  const values = parseHostArgs(argv)
  if (values.help) {
    console.log(`Usage: node scripts/verify-antigravity.mjs [agyrs-workspace] [--oracle output-oracle.json | --workflows]
       [--plugin-dir DIR] [--definitions-dir DIR] [--agy PATH]
       node scripts/verify-antigravity.mjs --boundary [--bin PATH | --plugin-dir DIR] [--agy PATH]

--plugin-dir selects the installed mcp_config.json for comparison. --definitions-dir selects
the exact server schema directory for allowed lazy reads. Neither changes agy's registrations.
Supply a source checkout path when running from a ZIP. --oracle takes a user-provided JSON
object with lowercase SHA-256 digests for search and read_merged (see plugin/README.md).
--boundary runs the real CLI with synthetic files, a temporary profile, a read-only agyrs
registration and a loopback Gemini test peer. No sign-in or external model is required.`)
    return
  }
  const config = values.bin ? null :
    JSON.parse(readFileSync(join(values.pluginDir, 'mcp_config.json'), 'utf8')).mcpServers?.agyrs
  const command = values.bin ? resolve(values.bin) : config?.command
  if (typeof command !== 'string' || !command.trim()) throw new Error('Missing agyrs command in mcp_config.json')
  if (values.boundary) {
    if (!isAbsolute(command)) throw new Error('Use --bin PATH to select the agyrs executable for --boundary')
    const report = await measureBoundary(values.agy, command)
    console.log(JSON.stringify(report, null, 2))
    if (report.samples.some(sample => sample.expectedBytes <= antigravityBudget && !sample.exact)) {
      throw new Error('Antigravity clipped a sample within the 10200-byte budget')
    }
    return
  }
  const workspace = realpathSync.native(resolve(values.workspace ?? join(dirname(script), '..')))
  const golden = values.oracle ? parseOracle(readFileSync(values.oracle, 'utf8')) : null
  const { requests, skipped } = values.workflows ? workflowRequests(config) : {
    skipped: [],
    requests: {
      batch_search: { inputs: { queries: [search] }, cli: 'search', key: 'search' },
      read_slices: { inputs: { slices }, cli: 'read', key: 'read_merged' },
    },
  }
  if (skipped.length > 0) {
    console.log('Skipped workflows: ' + skipped.join(', '))
  }
  for (const req of Object.values(requests)) {
    if (req.validate) continue
    const direct = inputs => run(command, [req.cli, '--json-stdin', '--no-ipc'], {
      cwd: workspace, env: antigravityEnv(config.env), input: JSON.stringify({ cwd: workspace, ...inputs }),
    }).replace(/\r?\n$/, '')
    req.output = direct(req.inputs)
    if (req.cli === 'read' && req.inputs.max_chars != null) {
      req.outputWithBudget = max_chars => {
        const inputs = { ...req.inputs, max_chars }
        const output = direct(inputs)
        verifyWorkflowRead({ inputs, output }, workspace)
        return output
      }
    }
    if (golden && createHash('sha256').update(req.output).digest('hex') !== golden[req.key]) {
      throw new Error(`Direct ${req.cli} output differs from frozen oracle ${req.key}`)
    }
  }
  if (values.workflows) {
    verifyWorkflowOutputs(requests, workspace)
  } else if (!/^  \d+: /m.test(requests.batch_search.output) ||
      slices.some(s => !requests.read_slices.output.includes('== ' + s.path + ' [rev:'))) {
    throw new Error('The chosen workspace must contain the real agyrs search and symbol fixtures')
  }
  const calls = Object.entries(requests)
    .map(([name, req]) => server + '/' + name + ' ' + JSON.stringify({ cwd: workspace, ...req.inputs }))
  const prompt = 'Perform each listed local MCP call exactly once with the supplied arguments. Keep dry_run enabled if provided. ' +
    'Load required lazy schemas if needed. Report the completed tool names.\n' +
    calls.join('\n')
  const settings = { permissions: { allow: Object.keys(requests).map(name => 'mcp(' + server + '/' + name + ')') } }
  const start = performance.now()
  const stdout = run(values.agy, [
    '--print', prompt, '--settings', JSON.stringify(settings), '--output-format', 'stream-json', '--print-timeout', '100s',
  ], { cwd: workspace, env: antigravityEnv() })
  verifyHostEvents(stdout.split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line)), workspace, requests, values.definitionsDir)
  const skipNote = skipped.length > 0 ? '; skipped: ' + skipped.join(', ') : ''
  console.log('Verified ' + Object.keys(requests).join(', ') + ' through agy (' + Math.round(performance.now() - start) + ' ms)' + skipNote)
}

if (process.argv[1] && resolve(process.argv[1]) === script) {
  try {
    await main(process.argv.slice(2))
  } catch (error) {
    console.error(error.message)
    process.exitCode = 1
  }
}
